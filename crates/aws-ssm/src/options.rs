use std::time::Duration;

/// Name of the parameter used by the startup check when none is configured.
///
/// It is joined to the prefix, if one is set. The parameter does not need to exist:
/// a `ParameterNotFound` response proves that credentials, region, network and IAM
/// permissions are all working.
pub const DEFAULT_PROBE_PARAMETER: &str = "__openfeature_probe__";

/// Configuration for [`AwsSsmProvider`](crate::AwsSsmProvider).
///
/// # Example
///
/// ```rust
/// use std::time::Duration;
/// use open_feature_aws_ssm::AwsSsmOptions;
///
/// let options = AwsSsmOptions::new()
///     .with_prefix("/myapp/prod/features")
///     .with_decryption(true)
///     .with_cache_ttl(Duration::from_secs(30));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AwsSsmOptions {
    pub(crate) decryption: bool,
    pub(crate) prefix: Option<String>,
    pub(crate) cache_ttl: Option<Duration>,
    pub(crate) probe_parameter: Option<String>,
    pub(crate) startup_check: bool,
}

impl Default for AwsSsmOptions {
    fn default() -> Self {
        Self {
            decryption: false,
            prefix: None,
            cache_ttl: None,
            probe_parameter: None,
            startup_check: true,
        }
    }
}

impl AwsSsmOptions {
    /// Creates options with the defaults: no decryption, no prefix, no cache,
    /// startup check enabled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Decrypt `SecureString` parameters (sends `WithDecryption=true`).
    ///
    /// Requires `kms:Decrypt` on the parameter's KMS key. Without this,
    /// `SecureString` parameters resolve to their encrypted value.
    pub fn with_decryption(mut self, enabled: bool) -> Self {
        self.decryption = enabled;
        self
    }

    /// Prefix joined to every flag key with a single `/`.
    ///
    /// With prefix `/myapp/prod/features` (or `myapp/prod/features`), flag `new-checkout`
    /// resolves to `/myapp/prod/features/new-checkout`. A missing leading `/` is added
    /// automatically, and an empty prefix is ignored. Without a prefix, the flag key is
    /// used as the parameter name unchanged.
    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = Some(prefix.into());
        self
    }

    /// Cache resolved parameters, including "not found" results, for `ttl`.
    ///
    /// Other errors are never cached. When an entry has expired and the refresh fails,
    /// the error is returned rather than the stale value. A zero TTL disables the cache.
    pub fn with_cache_ttl(mut self, ttl: Duration) -> Self {
        self.cache_ttl = Some(ttl);
        self
    }

    /// Parameter name used by the startup check, relative to the prefix.
    ///
    /// Defaults to [`DEFAULT_PROBE_PARAMETER`]. Point it at a real `SecureString`
    /// with decryption enabled to also verify KMS access at startup.
    pub fn with_probe_parameter(mut self, name: impl Into<String>) -> Self {
        self.probe_parameter = Some(name.into());
        self
    }

    /// Run a startup check when the provider is created (enabled by default).
    pub fn with_startup_check(mut self, enabled: bool) -> Self {
        self.startup_check = enabled;
        self
    }
}
