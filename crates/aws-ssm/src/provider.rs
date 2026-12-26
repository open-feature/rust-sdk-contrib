use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use aws_sdk_ssm::Client;
use aws_sdk_ssm::error::{DisplayErrorContext, ProvideErrorMetadata, SdkError};
use aws_sdk_ssm::operation::get_parameter::GetParameterError;
use aws_sdk_ssm::primitives::DateTimeFormat;
use aws_sdk_ssm::types::Parameter;
use aws_types::SdkConfig;
use open_feature::provider::{FeatureProvider, ProviderMetadata, ResolutionDetails};
use open_feature::{
    EvaluationContext, EvaluationReason, EvaluationResult, FlagMetadata, StructValue, Value,
};
use tracing::debug;

use crate::cache::Cache;
use crate::error::AwsSsmError;
use crate::options::{AwsSsmOptions, DEFAULT_PROBE_PARAMETER};

const METADATA: &str = "AWS SSM Provider";

/// Flag metadata key holding the parameter version.
pub const METADATA_VERSION: &str = "ssm_version";
/// Flag metadata key holding the parameter type (`String`, `StringList` or `SecureString`).
pub const METADATA_TYPE: &str = "ssm_type";
/// Flag metadata key holding the last-modified time, in RFC 3339 format.
pub const METADATA_LAST_MODIFIED: &str = "ssm_last_modified";
/// Flag metadata key holding the parameter ARN.
pub const METADATA_ARN: &str = "ssm_arn";

/// A parameter value with its precomputed flag metadata.
#[derive(Debug)]
pub(crate) struct ParameterValue {
    pub(crate) value: String,
    pub(crate) metadata: FlagMetadata,
}

/// OpenFeature provider backed by AWS Systems Manager Parameter Store.
///
/// Each flag key is a parameter name, optionally joined to a prefix, and each
/// evaluation is a `GetParameter` call (or a cache hit when caching is enabled).
/// The evaluation context is ignored: values are static, so the reason is
/// [`EvaluationReason::Static`], or [`EvaluationReason::Cached`] for cache hits.
pub struct AwsSsmProvider {
    metadata: ProviderMetadata,
    client: Client,
    options: AwsSsmOptions,
    cache: Option<Cache>,
}

impl fmt::Debug for AwsSsmProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AwsSsmProvider")
            .field("metadata", &self.metadata)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl AwsSsmProvider {
    /// Creates a provider from an existing SSM client.
    ///
    /// Use this when you need custom client configuration (such as a LocalStack endpoint,
    /// custom retries, or a specific HTTP client).
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use open_feature_aws_ssm::{AwsSsmOptions, AwsSsmProvider, aws_sdk_ssm};
    ///
    /// # async fn example(sdk_config: &aws_types::SdkConfig) -> Result<(), Box<dyn std::error::Error>> {
    /// let config = aws_sdk_ssm::config::Builder::from(sdk_config)
    ///     .endpoint_url("http://localhost:4566")
    ///     .build();
    /// let client = aws_sdk_ssm::Client::from_conf(config);
    ///
    /// let provider = AwsSsmProvider::new(client, AwsSsmOptions::new()).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Unless disabled with [`AwsSsmOptions::with_startup_check`], runs one
    /// `GetParameter` call against the probe parameter and returns
    /// [`AwsSsmError::StartupCheck`] if it fails for any reason other than the
    /// parameter not existing.
    pub async fn new(client: Client, options: AwsSsmOptions) -> Result<Self, AwsSsmError> {
        let cache = options
            .cache_ttl
            .filter(|ttl| !ttl.is_zero())
            .map(Cache::new);

        let provider = Self {
            metadata: ProviderMetadata::new(METADATA),
            client,
            options,
            cache,
        };

        if provider.options.startup_check {
            provider.startup_check().await?;
        }

        Ok(provider)
    }

    /// Creates a provider from shared AWS configuration, usually loaded with
    /// `aws_config::load_defaults`. See [`AwsSsmProvider::new`].
    pub async fn from_conf(
        config: &SdkConfig,
        options: AwsSsmOptions,
    ) -> Result<Self, AwsSsmError> {
        Self::new(Client::new(config), options).await
    }

    async fn startup_check(&self) -> Result<(), AwsSsmError> {
        let probe = self
            .options
            .probe_parameter
            .as_deref()
            .unwrap_or(DEFAULT_PROBE_PARAMETER);
        let name = self.parameter_name(probe);

        // `Ok(None)` (not found) is success: IAM is evaluated before existence.
        self.fetch(&name)
            .await
            .map(|_| ())
            .map_err(|source| AwsSsmError::StartupCheck {
                source: Box::new(source),
            })
    }

    fn parameter_name<'a>(&self, flag_key: &'a str) -> Cow<'a, str> {
        match self.options.prefix.as_deref() {
            Some(prefix) if !prefix.is_empty() => {
                let trimmed = prefix.trim_matches('/');
                let key = flag_key.trim_start_matches('/');
                if trimmed.is_empty() {
                    Cow::Owned(format!("/{key}"))
                } else {
                    Cow::Owned(format!("/{trimmed}/{key}"))
                }
            }
            _ => Cow::Borrowed(flag_key),
        }
    }

    /// Calls SSM. `Ok(None)` means the parameter does not exist.
    async fn fetch(&self, name: &str) -> Result<Option<ParameterValue>, AwsSsmError> {
        debug!(parameter = name, "fetching parameter from AWS SSM");
        let result = self
            .client
            .get_parameter()
            .name(name)
            .with_decryption(self.options.decryption)
            .send()
            .await;

        match result {
            Ok(output) => match output.parameter {
                Some(parameter) => to_parameter_value(name, parameter).map(Some),
                None => Ok(None),
            },
            Err(error) => classify_error(name, error),
        }
    }

    /// Resolves a flag key to its parameter, consulting the cache if enabled.
    async fn lookup(
        &self,
        flag_key: &str,
    ) -> Result<(String, Arc<ParameterValue>, EvaluationReason), AwsSsmError> {
        let name = self.parameter_name(flag_key).into_owned();

        if let Some(cached) = self.cache.as_ref().and_then(|cache| cache.get(&name)) {
            return match cached {
                Some(value) => Ok((name, value, EvaluationReason::Cached)),
                None => Err(AwsSsmError::NotFound { name }),
            };
        }

        let fetched = self.fetch(&name).await?.map(Arc::new);
        if let Some(cache) = &self.cache {
            cache.insert(name.clone(), fetched.clone());
        }

        match fetched {
            Some(value) => Ok((name, value, EvaluationReason::Static)),
            None => Err(AwsSsmError::NotFound { name }),
        }
    }

    async fn resolve<T>(
        &self,
        flag_key: &str,
        parse: impl FnOnce(&str, &str) -> Result<T, AwsSsmError>,
    ) -> EvaluationResult<ResolutionDetails<T>> {
        let (name, parameter, reason) = self.lookup(flag_key).await?;
        let value = parse(&name, &parameter.value)?;
        Ok(ResolutionDetails::builder()
            .value(value)
            .reason(reason)
            .flag_metadata(parameter.metadata.clone())
            .build())
    }
}

fn to_parameter_value(name: &str, parameter: Parameter) -> Result<ParameterValue, AwsSsmError> {
    let mut metadata = FlagMetadata::default().with_value(METADATA_VERSION, parameter.version);
    if let Some(kind) = &parameter.r#type {
        metadata.add_value(METADATA_TYPE, kind.as_str());
    }
    if let Some(modified) = parameter
        .last_modified_date
        .and_then(|date| date.fmt(DateTimeFormat::DateTime).ok())
    {
        metadata.add_value(METADATA_LAST_MODIFIED, modified);
    }
    if let Some(arn) = parameter.arn {
        metadata.add_value(METADATA_ARN, arn);
    }

    let value = parameter.value.ok_or_else(|| AwsSsmError::Parse {
        name: name.to_owned(),
        expected: "a value",
        reason: "SSM returned a parameter without a value".to_owned(),
    })?;

    Ok(ParameterValue { value, metadata })
}

fn classify_error<R>(
    name: &str,
    error: SdkError<GetParameterError, R>,
) -> Result<Option<ParameterValue>, AwsSsmError>
where
    R: fmt::Debug,
{
    if let Some(service_error) = error.as_service_error()
        && (service_error.is_parameter_not_found()
            || service_error.is_parameter_version_not_found())
    {
        return Ok(None);
    }

    Err(AwsSsmError::Api {
        name: name.to_owned(),
        code: error.code().map(str::to_owned),
        message: DisplayErrorContext(&error).to_string(),
    })
}

fn parse_from_str<T>(expected: &'static str) -> impl FnOnce(&str, &str) -> Result<T, AwsSsmError>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    move |name, raw| {
        raw.parse::<T>().map_err(|error| AwsSsmError::Parse {
            name: name.to_owned(),
            expected,
            reason: error.to_string(),
        })
    }
}

fn parse_struct(name: &str, raw: &str) -> Result<StructValue, AwsSsmError> {
    let parse_error = |reason: String| AwsSsmError::Parse {
        name: name.to_owned(),
        expected: "a JSON object",
        reason,
    };

    let json: serde_json::Value =
        serde_json::from_str(raw).map_err(|error| parse_error(error.to_string()))?;
    if !json.is_object() {
        return Err(AwsSsmError::TypeMismatch {
            name: name.to_owned(),
        });
    }

    match Value::try_from(json) {
        Ok(Value::Struct(value)) => Ok(value),
        Ok(_) => unreachable!("checked json.is_object() above"),
        // e.g. JSON `null` or integers outside the i64 range, which OpenFeature cannot represent
        Err(error) => Err(parse_error(
            error
                .message
                .unwrap_or_else(|| "unsupported JSON value".to_owned()),
        )),
    }
}

#[async_trait]
impl FeatureProvider for AwsSsmProvider {
    fn metadata(&self) -> &ProviderMetadata {
        &self.metadata
    }

    /// Parses the value with [`bool::from_str`]: exactly `true` or `false`.
    async fn resolve_bool_value(
        &self,
        flag_key: &str,
        _evaluation_context: &EvaluationContext,
    ) -> EvaluationResult<ResolutionDetails<bool>> {
        self.resolve(flag_key, parse_from_str("bool")).await
    }

    async fn resolve_int_value(
        &self,
        flag_key: &str,
        _evaluation_context: &EvaluationContext,
    ) -> EvaluationResult<ResolutionDetails<i64>> {
        self.resolve(flag_key, parse_from_str("i64")).await
    }

    async fn resolve_float_value(
        &self,
        flag_key: &str,
        _evaluation_context: &EvaluationContext,
    ) -> EvaluationResult<ResolutionDetails<f64>> {
        self.resolve(flag_key, parse_from_str("f64")).await
    }

    /// Returns the value as stored. `StringList` parameters are comma-separated.
    async fn resolve_string_value(
        &self,
        flag_key: &str,
        _evaluation_context: &EvaluationContext,
    ) -> EvaluationResult<ResolutionDetails<String>> {
        self.resolve(flag_key, |_, raw| Ok(raw.to_owned())).await
    }

    /// Parses the value as a JSON object.
    async fn resolve_struct_value(
        &self,
        flag_key: &str,
        _evaluation_context: &EvaluationContext,
    ) -> EvaluationResult<ResolutionDetails<StructValue>> {
        self.resolve(flag_key, parse_struct).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_strict_bools() {
        assert_eq!(parse_from_str::<bool>("bool")("n", "true"), Ok(true));
        assert_eq!(parse_from_str::<bool>("bool")("n", "false"), Ok(false));
        for raw in ["True", "TRUE", "1", "t", " true", ""] {
            assert!(
                matches!(
                    parse_from_str::<bool>("bool")("n", raw),
                    Err(AwsSsmError::Parse { .. })
                ),
                "{raw:?} should not parse"
            );
        }
    }

    #[test]
    fn struct_parsing() {
        let value = parse_struct("n", r#"{"a": 1, "b": {"c": true}}"#).unwrap();
        assert_eq!(value.fields.get("a"), Some(&Value::Int(1)));

        assert!(matches!(
            parse_struct("n", "[1, 2]"),
            Err(AwsSsmError::TypeMismatch { .. })
        ));
        assert!(matches!(
            parse_struct("n", "not json"),
            Err(AwsSsmError::Parse { .. })
        ));
        assert!(matches!(
            parse_struct("n", r#"{"a": null}"#),
            Err(AwsSsmError::Parse { .. })
        ));
    }

    #[test]
    fn parse_errors_do_not_leak_values() {
        let secret = "super-secret-value";
        let error = parse_from_str::<i64>("i64")("n", secret).unwrap_err();
        assert!(!error.to_string().contains(secret));
        let error = parse_struct("n", secret).unwrap_err();
        assert!(!error.to_string().contains(secret));
    }
}
