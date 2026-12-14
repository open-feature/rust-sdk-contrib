//! AWS Systems Manager Parameter Store provider for OpenFeature.
//!
//! Resolves feature flags from [SSM Parameter Store]: each flag key is a parameter
//! name (optionally joined to a prefix), and the parameter's value is parsed into the
//! requested type.
//!
//! # Example
//!
//! ```rust,no_run
//! use std::time::Duration;
//! use open_feature::OpenFeature;
//! use open_feature_aws_ssm::{AwsSsmOptions, AwsSsmProvider};
//!
//! # async fn example(sdk_config: aws_types::SdkConfig) -> Result<(), Box<dyn std::error::Error>> {
//! // `sdk_config` usually comes from `aws_config::load_defaults(BehaviorVersion::latest())`.
//! let provider = AwsSsmProvider::from_conf(
//!     &sdk_config,
//!     AwsSsmOptions::new()
//!         .with_prefix("/myapp/prod/features")
//!         .with_decryption(true)
//!         .with_cache_ttl(Duration::from_secs(30)),
//! )
//! .await?; // fails on invalid credentials, region or IAM setup
//!
//! let mut api = OpenFeature::singleton_mut().await;
//! api.set_provider(provider).await;
//! let client = api.create_client();
//! drop(api);
//!
//! // Reads /myapp/prod/features/new-checkout, falling back to `false` on any error
//! let enabled = client
//!     .get_bool_value("new-checkout", None, None)
//!     .await
//!     .unwrap_or(false);
//! # Ok(())
//! # }
//! ```
//!
//! [SSM Parameter Store]: https://docs.aws.amazon.com/systems-manager/latest/userguide/systems-manager-parameter-store.html

mod cache;
mod error;
mod options;
mod provider;

pub use error::AwsSsmError;
pub use options::{AwsSsmOptions, DEFAULT_PROBE_PARAMETER};
pub use provider::{
    AwsSsmProvider, METADATA_ARN, METADATA_LAST_MODIFIED, METADATA_TYPE, METADATA_VERSION,
};

/// Re-export of the AWS SDK for SSM, so callers can build a client with matching versions.
pub use aws_sdk_ssm;
