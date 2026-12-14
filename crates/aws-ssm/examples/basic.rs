//! Evaluates a handful of flags from SSM Parameter Store and prints the results.
//!
//! Works against real AWS or LocalStack. AWS configuration comes from the usual
//! environment variables, profiles or instance roles, and `AWS_ENDPOINT_URL` points
//! it at LocalStack.
//!
//! # Setup
//!
//! ```bash
//! # LocalStack only (skip these for real AWS):
//! docker run --rm -d -p 4566:4566 --name localstack localstack/localstack
//! export AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test AWS_REGION=us-east-1
//! export AWS_ENDPOINT_URL=http://localhost:4566
//!
//! aws ssm put-parameter --name /demo/flags/bool-flag   --type String       --value true
//! aws ssm put-parameter --name /demo/flags/int-flag    --type String       --value 42
//! aws ssm put-parameter --name /demo/flags/float-flag  --type String       --value 0.25
//! aws ssm put-parameter --name /demo/flags/json-flag   --type String       --value '{"limit":10,"tags":["a"]}'
//! aws ssm put-parameter --name /demo/flags/list-flag   --type StringList   --value a,b,c
//! aws ssm put-parameter --name /demo/flags/secret-flag --type SecureString --value s3cret
//! ```
//!
//! # Run
//!
//! ```bash
//! cargo run -p open-feature-aws-ssm --example basic
//! ```
//!
//! Optional environment variables:
//!
//! - `SSM_PREFIX`: parameter prefix (default `/demo/flags`)
//! - `SSM_DECRYPT`: set to `false` to see `SecureString` ciphertext (default `true`)
//! - `SSM_CACHE_TTL_SECS`: cache TTL in seconds; `0` disables the cache (default `30`)
//! - `SSM_PROBE`: parameter used by the startup check (default `__openfeature_probe__`)
//!
//! The example prints parameter values, including the decrypted `SecureString`, so only
//! use it with demo data.

use std::fmt::Debug;
use std::time::Duration;

use aws_config::BehaviorVersion;
use open_feature::{EvaluationDetails, EvaluationResult, OpenFeature, StructValue};
use open_feature_aws_ssm::{AwsSsmOptions, AwsSsmProvider};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let prefix = env_or("SSM_PREFIX", "/demo/flags");
    let decrypt = env_or("SSM_DECRYPT", "true") != "false";
    let ttl = Duration::from_secs(env_or("SSM_CACHE_TTL_SECS", "30").parse()?);

    let mut options = AwsSsmOptions::new()
        .with_prefix(&prefix)
        .with_decryption(decrypt)
        .with_cache_ttl(ttl);
    if let Ok(probe) = std::env::var("SSM_PROBE") {
        options = options.with_probe_parameter(probe);
    }

    let sdk_config = aws_config::load_defaults(BehaviorVersion::latest()).await;
    println!(
        "region={} endpoint={} prefix={prefix} decrypt={decrypt} cache_ttl={ttl:?}",
        sdk_config.region().map_or("<none>", |r| r.as_ref()),
        sdk_config.endpoint_url().unwrap_or("<default>"),
    );

    // Fails here on bad credentials, region or IAM setup.
    let provider = match AwsSsmProvider::from_conf(&sdk_config, options).await {
        Ok(provider) => provider,
        Err(error) => {
            eprintln!("provider failed to start: {error}");
            std::process::exit(1);
        }
    };
    println!("startup check passed\n");

    let mut api = OpenFeature::singleton_mut().await;
    api.set_provider(provider).await;
    let client = api.create_client();
    drop(api);

    for round in 1..=2 {
        println!("--- round {round} (second round should be CACHED when caching is on) ---");
        print(
            "bool-flag",
            client.get_bool_details("bool-flag", None, None).await,
        );
        print(
            "int-flag",
            client.get_int_details("int-flag", None, None).await,
        );
        print(
            "float-flag",
            client.get_float_details("float-flag", None, None).await,
        );
        print(
            "json-flag",
            client
                .get_struct_details::<StructValue>("json-flag", None, None)
                .await,
        );
        print(
            "list-flag",
            client.get_string_details("list-flag", None, None).await,
        );
        print(
            "secret-flag",
            client.get_string_details("secret-flag", None, None).await,
        );
        print(
            "missing-flag",
            client.get_bool_details("missing-flag", None, None).await,
        );
        // Type mismatch on purpose: a string value requested as a bool.
        print(
            "list-flag as bool",
            client.get_bool_details("list-flag", None, None).await,
        );
        println!();
    }

    Ok(())
}

fn print<T: Debug>(label: &str, result: EvaluationResult<EvaluationDetails<T>>) {
    match result {
        Ok(details) => {
            let mut metadata: Vec<_> = details.flag_metadata.values.iter().collect();
            metadata.sort_by_key(|(key, _)| key.as_str());
            println!(
                "{label:<18} value={:?} reason={:?}\n{:<18} metadata={metadata:?}",
                details.value, details.reason, ""
            );
        }
        Err(error) => println!(
            "{label:<18} error code={} message={}",
            error.code,
            error.message.as_deref().unwrap_or("")
        ),
    }
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_owned())
}
