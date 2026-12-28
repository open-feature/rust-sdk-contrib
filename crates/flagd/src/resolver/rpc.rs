//! # RPC Flag Resolver
//!
//! Evaluates feature flags using gRPC protocol with the flagd service.
//!
//! ## Features
//!
//! * High-performance gRPC-based flag evaluation
//! * Bi-directional streaming support
//! * Event-driven configuration updates
//! * Type-safe evaluation
//! * Structured error handling
//! * Comprehensive logging
//!
//! ## Supported Types
//!
//! * Boolean flags
//! * String flags
//! * Integer flags
//! * Float flags
//! * Structured flags
//!
//! ## Example
//!
//! ```rust,no_run
//! use open_feature_flagd::resolver::rpc::RpcResolver;
//! use open_feature_flagd::FlagdOptions;
//! use open_feature::provider::FeatureProvider;
//! use open_feature::EvaluationContext;
//!
//! #[tokio::main]
//! async fn main() {
//!     let options = FlagdOptions {
//!         host: "localhost".to_string(),
//!         port: 8013,
//!         deadline_ms: 500,
//!         ..Default::default()
//!     };
//!     let resolver = RpcResolver::new(&options).await.unwrap();
//!     let context = EvaluationContext::default();
//!
//!     let result = resolver.resolve_bool_value("my-flag", &context).await.unwrap();
//!     println!("Flag value: {}", result.value);
//! }
//! ```

use crate::cache::{CachedResolution, should_cache};
use crate::flagd::evaluation::v2::{
    EventStreamRequest, ResolveBooleanRequest, ResolveBooleanResponse, ResolveFloatRequest,
    ResolveFloatResponse, ResolveIntRequest, ResolveIntResponse, ResolveObjectRequest,
    ResolveObjectResponse, ResolveStringRequest, ResolveStringResponse,
    service_client::ServiceClient,
};
use crate::{CacheService, FlagdOptions, convert_context, convert_proto_struct_to_struct_value};
use async_trait::async_trait;
use hyper_util::rt::TokioIo;
use open_feature::provider::{FeatureProvider, ProviderMetadata, ResolutionDetails};
use open_feature::{
    EvaluationContext, EvaluationError, EvaluationErrorCode, EvaluationReason, FlagMetadata,
    FlagMetadataValue, StructValue, Value,
};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::sync::Mutex;
use tokio::time::sleep;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;
use tracing::{debug, error, instrument, warn};

use super::common::upstream::UpstreamConfig;

type ClientType = ServiceClient<Channel>;

/// How long to wait for an HTTP/2 keepalive ack, matching the in-process sync connector.
const KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// Extra time for flagd to end the stream itself before the client enforces the deadline.
const STREAM_DEADLINE_GRACE: Duration = Duration::from_secs(1);

/// Applies HTTP/2 keepalive so a silently dropped event stream connection is detected.
fn with_keep_alive(endpoint: Endpoint, keep_alive_time_ms: u64) -> Endpoint {
    if keep_alive_time_ms == 0 {
        return endpoint;
    }
    endpoint
        .http2_keep_alive_interval(Duration::from_millis(keep_alive_time_ms))
        .keep_alive_timeout(KEEP_ALIVE_TIMEOUT)
        .keep_alive_while_idle(true)
}

fn convert_proto_metadata(metadata: prost_types::Struct) -> FlagMetadata {
    let mut values = HashMap::new();
    for (k, v) in metadata.fields {
        let metadata_value = match v.kind.unwrap() {
            prost_types::value::Kind::BoolValue(b) => FlagMetadataValue::Bool(b),
            prost_types::value::Kind::NumberValue(n) => FlagMetadataValue::Float(n),
            prost_types::value::Kind::StringValue(s) => FlagMetadataValue::String(s),
            _ => FlagMetadataValue::String("unsupported".to_string()),
        };
        values.insert(k, metadata_value);
    }
    FlagMetadata { values }
}

/// Maps gRPC status codes to OpenFeature error codes
///
/// This ensures consistent error handling across different resolver types
/// and proper conformance with the OpenFeature specification.
fn map_grpc_status_to_error_code(status: &tonic::Status) -> EvaluationErrorCode {
    use tonic::Code;
    match status.code() {
        Code::NotFound => EvaluationErrorCode::FlagNotFound,
        Code::InvalidArgument => EvaluationErrorCode::InvalidContext,
        Code::Unauthenticated | Code::PermissionDenied => {
            EvaluationErrorCode::General("authentication/authorization error".to_string())
        }
        Code::FailedPrecondition => EvaluationErrorCode::TypeMismatch,
        Code::DeadlineExceeded | Code::Cancelled => {
            EvaluationErrorCode::General("request timeout or cancelled".to_string())
        }
        Code::Unavailable => EvaluationErrorCode::General("service unavailable".to_string()),
        _ => EvaluationErrorCode::General(format!("{:?}", status.code())),
    }
}

/// flagd.evaluation.v2 omits `value` (and `variant`) when flagd defers to the code default, for
/// example for a flag without a `defaultVariant`; see flagd's ADR "Support Explicit Code Default
/// Values in flagd Configuration". `FeatureProvider` never receives the code default, so this
/// reports FLAG_NOT_FOUND, as flagd.evaluation.v1 did, and the caller falls back to it.
fn code_default_error(flag_key: &str, reason: &str) -> EvaluationError {
    EvaluationError {
        code: EvaluationErrorCode::FlagNotFound,
        message: Some(format!(
            "flag {flag_key} returned no value (reason: {reason}), use the code default"
        )),
    }
}

struct RpcCacheState {
    active: bool,
    epoch: u64,
}

pub struct RpcResolver {
    client: ClientType,
    metadata: OnceLock<ProviderMetadata>,
    cache: Option<Arc<CacheService<CachedResolution>>>,
    cache_state: Arc<Mutex<RpcCacheState>>,
    event_stream_task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for RpcResolver {
    fn drop(&mut self) {
        if let Some(handle) = self.event_stream_task.take() {
            handle.abort();
        }
    }
}

impl RpcResolver {
    #[instrument(skip(options))]
    pub async fn new(
        options: &FlagdOptions,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        debug!("initializing RPC resolver connection to {}", options.host);

        let mut retry_delay = Duration::from_millis(options.retry_backoff_ms as u64);
        let mut attempts = 0;

        loop {
            let unary_timeout = Some(Duration::from_millis(u64::from(options.deadline_ms)));
            match RpcResolver::establish_connection(options, unary_timeout).await {
                Ok(client) => {
                    debug!("Successfully established RPC connection");
                    let cache = options
                        .cache_settings
                        .clone()
                        .map(CacheService::new)
                        .filter(CacheService::is_enabled)
                        .map(Arc::new);
                    let cache_state = Arc::new(Mutex::new(RpcCacheState {
                        active: false,
                        epoch: 0,
                    }));
                    let (event_stream_task, ready_rx) = if let Some(cache_ref) = &cache {
                        // Event stream opens its own channel inside the background task without
                        // the unary deadline_ms timeout so long-lived streams are not aborted
                        // every deadline_ms and construction stays bounded by wait_ms.
                        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
                        let handle = Self::spawn_event_stream(
                            options.clone(),
                            Arc::clone(cache_ref),
                            Arc::clone(&cache_state),
                            ready_tx,
                        );
                        (Some(handle), Some(ready_rx))
                    } else {
                        (None, None)
                    };

                    // Construct the resolver before awaiting readiness so dropping this future
                    // during the wait aborts the background event stream task via Drop.
                    let resolver = Self {
                        client,
                        metadata: OnceLock::new(),
                        cache,
                        cache_state,
                        event_stream_task,
                    };

                    if let Some(ready_rx) = ready_rx {
                        let wait_ms = u64::from(options.deadline_ms.max(100));
                        match tokio::time::timeout(Duration::from_millis(wait_ms), ready_rx).await {
                            Ok(Ok(())) => {}
                            Ok(Err(_)) => {
                                debug!(
                                    "RPC event stream readiness channel closed before provider_ready"
                                );
                            }
                            Err(_) => {
                                debug!(
                                    wait_ms,
                                    "timed out waiting for initial RPC event stream provider_ready; caching remains inactive until stream is ready"
                                );
                            }
                        }
                    }

                    return Ok(resolver);
                }
                Err(e) => {
                    attempts += 1;
                    if attempts >= options.retry_grace_period {
                        error!("Failed to establish connection after {} attempts", attempts);
                        return Err(e);
                    }

                    warn!(
                        "Connection attempt {} failed, retrying in {}ms: {}",
                        attempts,
                        retry_delay.as_millis(),
                        e
                    );

                    sleep(retry_delay).await;
                    retry_delay = Duration::from_millis((retry_delay.as_millis() * 2) as u64)
                        .min(Duration::from_millis(options.retry_backoff_max_ms as u64));
                }
            }
        }
    }

    async fn establish_connection(
        options: &FlagdOptions,
        timeout: Option<Duration>,
    ) -> Result<ClientType, Box<dyn std::error::Error + Send + Sync>> {
        if let Some(socket_path) = &options.socket_path {
            debug!("Attempting Unix socket connection to: {}", socket_path);
            let socket_path = socket_path.clone();
            let mut endpoint = with_keep_alive(
                Endpoint::try_from("http://[::]:50051")?,
                options.keep_alive_time_ms,
            );
            if let Some(t) = timeout {
                endpoint = endpoint.timeout(t);
            }
            let channel = endpoint
                .connect_with_connector(service_fn(move |_: Uri| {
                    let path = socket_path.clone();
                    async move {
                        let stream = UnixStream::connect(path).await?;
                        Ok::<_, std::io::Error>(TokioIo::new(stream))
                    }
                }))
                .await?;

            return Ok(ServiceClient::new(channel));
        }

        let target = options
            .target_uri
            .clone()
            .unwrap_or_else(|| format!("{}:{}", options.host, options.port));
        let upstream_config =
            UpstreamConfig::new(target, false, options.tls, options.cert_path.as_deref())?;
        let mut endpoint = with_keep_alive(
            upstream_config.endpoint().clone(),
            options.keep_alive_time_ms,
        );

        // Extend support for envoy names resolution
        if let Some(uri) = &options.target_uri
            && uri.starts_with("envoy://")
        {
            // Expected format: envoy://<host:port>/<desired_authority>
            let without_prefix = uri.trim_start_matches("envoy://");
            let segments: Vec<&str> = without_prefix.split('/').collect();
            if segments.len() >= 2 {
                let authority_str = segments[1];
                // Create a full URI from the authority for endpoint.origin()
                let authority_uri =
                    std::str::FromStr::from_str(&format!("http://{}", authority_str))?;
                endpoint = endpoint.origin(authority_uri);
            }
        }

        if let Some(t) = timeout {
            endpoint = endpoint.timeout(t);
        }
        let channel = endpoint.connect().await?;

        Ok(ServiceClient::new(channel))
    }

    fn spawn_event_stream(
        options: FlagdOptions,
        cache: Arc<CacheService<CachedResolution>>,
        cache_state: Arc<Mutex<RpcCacheState>>,
        ready_tx: tokio::sync::oneshot::Sender<()>,
    ) -> tokio::task::JoinHandle<()> {
        let stream_deadline_ms = options.stream_deadline_ms;
        let initial_delay = Duration::from_millis(u64::from(options.retry_backoff_ms.max(1)));
        let max_delay = Duration::from_millis(u64::from(
            options
                .retry_backoff_max_ms
                .max(options.retry_backoff_ms.max(1)),
        ));

        tokio::spawn(async move {
            let mut client: Option<ClientType> = None;
            let mut retry_delay = initial_delay;
            let mut ready_tx = Some(ready_tx);

            loop {
                if client.is_none() {
                    match RpcResolver::establish_connection(&options, None).await {
                        Ok(c) => client = Some(c),
                        Err(err) => {
                            warn!(error = %err, "failed to open RPC event stream channel; purging cache");
                            {
                                let mut state = cache_state.lock().await;
                                state.epoch = state.epoch.wrapping_add(1);
                                state.active = false;
                                cache.purge().await;
                            }
                            if let Some(tx) = ready_tx.take() {
                                let _ = tx.send(());
                            }
                            sleep(retry_delay).await;
                            retry_delay = retry_delay.saturating_mul(2).min(max_delay);
                            continue;
                        }
                    }
                }

                // tonic only applies the request timeout until the response headers arrive, so the
                // deadline of the open stream has to be enforced here.
                let stream_deadline = (stream_deadline_ms > 0).then(|| {
                    tokio::time::Instant::now()
                        + Duration::from_millis(u64::from(stream_deadline_ms))
                        + STREAM_DEADLINE_GRACE
                });
                let mut req = tonic::Request::new(EventStreamRequest {});
                if stream_deadline_ms > 0 {
                    req.set_timeout(Duration::from_millis(u64::from(stream_deadline_ms)));
                }
                let active_client = client.as_mut().expect("event stream client initialized");
                match active_client.event_stream(req).await {
                    Ok(response) => {
                        let mut stream = response.into_inner();
                        loop {
                            let message = match stream_deadline {
                                Some(deadline) => {
                                    match tokio::time::timeout_at(deadline, stream.message()).await
                                    {
                                        Ok(message) => message,
                                        Err(_) => {
                                            // The connection may be dead, so open a new one.
                                            client = None;
                                            Err(tonic::Status::deadline_exceeded(
                                                "event stream exceeded stream_deadline_ms",
                                            ))
                                        }
                                    }
                                }
                                None => stream.message().await,
                            };
                            match message {
                                Ok(Some(event)) => match event.r#type.as_str() {
                                    "provider_ready" => {
                                        debug!("RPC event stream ready; enabling static cache");
                                        {
                                            let mut state = cache_state.lock().await;
                                            state.epoch = state.epoch.wrapping_add(1);
                                            cache.purge().await;
                                            state.active = true;
                                        }
                                        retry_delay = initial_delay;
                                        if let Some(tx) = ready_tx.take() {
                                            let _ = tx.send(());
                                        }
                                    }
                                    "configuration_change" => {
                                        Self::handle_configuration_change(
                                            &cache,
                                            &cache_state,
                                            event.data,
                                        )
                                        .await;
                                    }
                                    other => {
                                        debug!(event_type = other, "ignoring RPC stream event");
                                    }
                                },
                                Ok(None) => {
                                    debug!("RPC event stream closed; purging cache");
                                    {
                                        let mut state = cache_state.lock().await;
                                        state.epoch = state.epoch.wrapping_add(1);
                                        state.active = false;
                                        cache.purge().await;
                                    }
                                    if let Some(tx) = ready_tx.take() {
                                        let _ = tx.send(());
                                    }
                                    break;
                                }
                                Err(status) => {
                                    if status.code() == tonic::Code::DeadlineExceeded {
                                        debug!(error = %status, "RPC event stream reached its deadline; purging cache");
                                    } else {
                                        warn!(error = %status, "RPC event stream error; purging cache");
                                    }
                                    {
                                        let mut state = cache_state.lock().await;
                                        state.epoch = state.epoch.wrapping_add(1);
                                        state.active = false;
                                        cache.purge().await;
                                    }
                                    if let Some(tx) = ready_tx.take() {
                                        let _ = tx.send(());
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    Err(status) => {
                        warn!(error = %status, "failed to connect RPC event stream; purging cache");
                        // The connection may be dead, so open a new one.
                        client = None;
                        {
                            let mut state = cache_state.lock().await;
                            state.epoch = state.epoch.wrapping_add(1);
                            state.active = false;
                            cache.purge().await;
                        }
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(());
                        }
                    }
                }

                sleep(retry_delay).await;
                retry_delay = retry_delay.saturating_mul(2).min(max_delay);
            }
        })
    }

    async fn handle_configuration_change(
        cache: &CacheService<CachedResolution>,
        cache_state: &Mutex<RpcCacheState>,
        data: Option<prost_types::Struct>,
    ) {
        let mut state = cache_state.lock().await;
        state.epoch = state.epoch.wrapping_add(1);

        if let Some(ref s) = data {
            if let Some(prost_types::value::Kind::StructValue(flags)) =
                s.fields.get("flags").and_then(|v| v.kind.as_ref())
                && !flags.fields.is_empty()
            {
                for flag_key in flags.fields.keys() {
                    debug!(flag_key, "invalidating cached flag on configuration_change");
                    cache.remove(flag_key).await;
                }
                return;
            }
            if let Some(prost_types::value::Kind::StringValue(flag_key)) =
                s.fields.get("flagKey").and_then(|v| v.kind.as_ref())
                && !flag_key.is_empty()
            {
                debug!(flag_key, "invalidating cached flag on configuration_change");
                cache.remove(flag_key).await;
                return;
            }
        }

        debug!("configuration_change missing flags map; purging entire cache");
        cache.purge().await;
    }

    /// Look up a cached resolution if caching is active, or return the current cache epoch
    /// to validate against concurrent invalidations when caching the RPC result.
    async fn lookup_cache_or_epoch<T>(
        &self,
        flag_key: &str,
        value_converter: impl Fn(Value) -> Option<T>,
    ) -> Result<ResolutionDetails<T>, Option<u64>> {
        let Some(cache) = &self.cache else {
            return Err(None);
        };
        let state = self.cache_state.lock().await;
        if !state.active {
            return Err(None);
        }
        if let Some(cached) = cache.get_by_key(flag_key).await
            && let Some(result) = cached.into_resolution(value_converter)
        {
            return Ok(result);
        }
        Err(Some(state.epoch))
    }

    async fn cache_value<T>(
        &self,
        flag_key: &str,
        start_epoch: Option<u64>,
        value: Value,
        result: &ResolutionDetails<T>,
    ) {
        let (Some(cache), Some(expected_epoch)) = (&self.cache, start_epoch) else {
            return;
        };
        if !should_cache(result) {
            return;
        }
        let state = self.cache_state.lock().await;
        if state.active && state.epoch == expected_epoch {
            cache
                .add_by_key(flag_key, CachedResolution::from_resolution(value, result))
                .await;
        }
    }
}

#[async_trait]
impl FeatureProvider for RpcResolver {
    fn metadata(&self) -> &ProviderMetadata {
        self.metadata.get_or_init(|| ProviderMetadata::new("flagd"))
    }

    #[instrument(skip(self, context))]
    async fn resolve_bool_value(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
    ) -> Result<ResolutionDetails<bool>, EvaluationError> {
        debug!(flag_key, "resolving boolean flag");
        let start_epoch = match self
            .lookup_cache_or_epoch(flag_key, |v| match v {
                Value::Bool(b) => Some(b),
                _ => None,
            })
            .await
        {
            Ok(cached) => return Ok(cached),
            Err(epoch) => epoch,
        };
        let request = ResolveBooleanRequest {
            flag_key: flag_key.to_string(),
            context: convert_context(context),
        };

        match self.client.clone().resolve_boolean(request).await {
            Ok(response) => {
                let inner: ResolveBooleanResponse = response.into_inner();
                debug!(flag_key, value = ?inner.value, reason = %inner.reason, "boolean flag resolved");
                let result = ResolutionDetails {
                    value: inner
                        .value
                        .ok_or_else(|| code_default_error(flag_key, &inner.reason))?,
                    variant: inner.variant,
                    reason: Some(EvaluationReason::Other(inner.reason)),
                    flag_metadata: inner.metadata.map(convert_proto_metadata),
                };
                self.cache_value(flag_key, start_epoch, Value::Bool(result.value), &result)
                    .await;
                Ok(result)
            }
            Err(status) => {
                error!(flag_key, error = %status, "failed to resolve boolean flag");
                Err(EvaluationError {
                    code: map_grpc_status_to_error_code(&status),
                    message: Some(status.message().to_string()),
                })
            }
        }
    }

    #[instrument(skip(self, context))]
    async fn resolve_string_value(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
    ) -> Result<ResolutionDetails<String>, EvaluationError> {
        debug!(flag_key, "resolving string flag");
        let start_epoch = match self
            .lookup_cache_or_epoch(flag_key, |v| match v {
                Value::String(s) => Some(s),
                _ => None,
            })
            .await
        {
            Ok(cached) => return Ok(cached),
            Err(epoch) => epoch,
        };
        let request = ResolveStringRequest {
            flag_key: flag_key.to_string(),
            context: convert_context(context),
        };

        match self.client.clone().resolve_string(request).await {
            Ok(response) => {
                let inner: ResolveStringResponse = response.into_inner();
                debug!(flag_key, value = ?inner.value, reason = %inner.reason, "string flag resolved");
                let result = ResolutionDetails {
                    value: inner
                        .value
                        .ok_or_else(|| code_default_error(flag_key, &inner.reason))?,
                    variant: inner.variant,
                    reason: Some(EvaluationReason::Other(inner.reason)),
                    flag_metadata: inner.metadata.map(convert_proto_metadata),
                };
                self.cache_value(
                    flag_key,
                    start_epoch,
                    Value::String(result.value.clone()),
                    &result,
                )
                .await;
                Ok(result)
            }
            Err(status) => {
                error!(flag_key, error = %status, "failed to resolve string flag");
                Err(EvaluationError {
                    code: map_grpc_status_to_error_code(&status),
                    message: Some(status.message().to_string()),
                })
            }
        }
    }

    #[instrument(skip(self, context))]
    async fn resolve_float_value(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
    ) -> Result<ResolutionDetails<f64>, EvaluationError> {
        debug!(flag_key, "resolving float flag");
        let start_epoch = match self
            .lookup_cache_or_epoch(flag_key, |v| match v {
                Value::Float(f) => Some(f),
                _ => None,
            })
            .await
        {
            Ok(cached) => return Ok(cached),
            Err(epoch) => epoch,
        };
        let request = ResolveFloatRequest {
            flag_key: flag_key.to_string(),
            context: convert_context(context),
        };

        match self.client.clone().resolve_float(request).await {
            Ok(response) => {
                let inner: ResolveFloatResponse = response.into_inner();
                debug!(flag_key, value = ?inner.value, reason = %inner.reason, "float flag resolved");
                let result = ResolutionDetails {
                    value: inner
                        .value
                        .ok_or_else(|| code_default_error(flag_key, &inner.reason))?,
                    variant: inner.variant,
                    reason: Some(EvaluationReason::Other(inner.reason)),
                    flag_metadata: inner.metadata.map(convert_proto_metadata),
                };
                self.cache_value(flag_key, start_epoch, Value::Float(result.value), &result)
                    .await;
                Ok(result)
            }
            Err(status) => {
                error!(flag_key, error = %status, "failed to resolve float flag");
                Err(EvaluationError {
                    code: map_grpc_status_to_error_code(&status),
                    message: Some(status.message().to_string()),
                })
            }
        }
    }

    #[instrument(skip(self, context))]
    async fn resolve_int_value(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
    ) -> Result<ResolutionDetails<i64>, EvaluationError> {
        debug!(flag_key, "resolving integer flag");
        let start_epoch = match self
            .lookup_cache_or_epoch(flag_key, |v| match v {
                Value::Int(i) => Some(i),
                _ => None,
            })
            .await
        {
            Ok(cached) => return Ok(cached),
            Err(epoch) => epoch,
        };
        let request = ResolveIntRequest {
            flag_key: flag_key.to_string(),
            context: convert_context(context),
        };

        match self.client.clone().resolve_int(request).await {
            Ok(response) => {
                let inner: ResolveIntResponse = response.into_inner();
                debug!(flag_key, value = ?inner.value, reason = %inner.reason, "integer flag resolved");
                let result = ResolutionDetails {
                    value: inner
                        .value
                        .ok_or_else(|| code_default_error(flag_key, &inner.reason))?,
                    variant: inner.variant,
                    reason: Some(EvaluationReason::Other(inner.reason)),
                    flag_metadata: inner.metadata.map(convert_proto_metadata),
                };
                self.cache_value(flag_key, start_epoch, Value::Int(result.value), &result)
                    .await;
                Ok(result)
            }
            Err(status) => {
                error!(flag_key, error = %status, "failed to resolve integer flag");
                Err(EvaluationError {
                    code: map_grpc_status_to_error_code(&status),
                    message: Some(status.message().to_string()),
                })
            }
        }
    }

    #[instrument(skip(self, context))]
    async fn resolve_struct_value(
        &self,
        flag_key: &str,
        context: &EvaluationContext,
    ) -> Result<ResolutionDetails<StructValue>, EvaluationError> {
        debug!(flag_key, "resolving struct flag");
        let start_epoch = match self
            .lookup_cache_or_epoch(flag_key, |v| match v {
                Value::Struct(s) => Some(s),
                _ => None,
            })
            .await
        {
            Ok(cached) => return Ok(cached),
            Err(epoch) => epoch,
        };
        let request = ResolveObjectRequest {
            flag_key: flag_key.to_string(),
            context: convert_context(context),
        };

        match self.client.clone().resolve_object(request).await {
            Ok(response) => {
                let inner: ResolveObjectResponse = response.into_inner();
                debug!(flag_key, reason = %inner.reason, "struct flag resolved");
                let result = ResolutionDetails {
                    value: inner
                        .value
                        .map(convert_proto_struct_to_struct_value)
                        .ok_or_else(|| code_default_error(flag_key, &inner.reason))?,
                    variant: inner.variant,
                    reason: Some(EvaluationReason::Other(inner.reason)),
                    flag_metadata: inner.metadata.map(convert_proto_metadata),
                };
                self.cache_value(
                    flag_key,
                    start_epoch,
                    Value::Struct(result.value.clone()),
                    &result,
                )
                .await;
                Ok(result)
            }
            Err(status) => {
                error!(flag_key, error = %status, "failed to resolve struct flag");
                Err(EvaluationError {
                    code: map_grpc_status_to_error_code(&status),
                    message: Some(status.message().to_string()),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flagd::evaluation::v2::{
        EventStreamResponse,
        service_server::{Service, ServiceServer},
    };
    use futures_core::Stream;
    use serial_test::serial;
    use std::{collections::BTreeMap, pin::Pin};
    use tempfile::TempDir;
    use test_log::test;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;
    use tokio::sync::oneshot;
    use tokio::{net::TcpListener, time::Instant};
    use tokio_stream::wrappers::{TcpListenerStream, UnixListenerStream};
    use tonic::{Request, Response, Status, transport::Server};

    pub struct MockFlagService;

    #[tonic::async_trait]
    impl Service for MockFlagService {
        async fn resolve_boolean(
            &self,
            request: Request<ResolveBooleanRequest>,
        ) -> Result<Response<ResolveBooleanResponse>, Status> {
            // flagd omits value and variant when the flag resolves to the code default
            if request.get_ref().flag_key == "code-default-flag" {
                return Ok(Response::new(ResolveBooleanResponse {
                    value: None,
                    reason: "DEFAULT".to_string(),
                    variant: None,
                    metadata: None,
                }));
            }
            Ok(Response::new(ResolveBooleanResponse {
                value: Some(true),
                reason: "test".to_string(),
                variant: Some("test".to_string()),
                metadata: Some(create_test_metadata()),
            }))
        }

        async fn resolve_string(
            &self,
            _request: Request<ResolveStringRequest>,
        ) -> Result<Response<ResolveStringResponse>, Status> {
            Ok(Response::new(ResolveStringResponse {
                value: Some("test".to_string()),
                reason: "test".to_string(),
                variant: Some("test".to_string()),
                metadata: Some(create_test_metadata()),
            }))
        }

        async fn resolve_float(
            &self,
            _request: Request<ResolveFloatRequest>,
        ) -> Result<Response<ResolveFloatResponse>, Status> {
            Ok(Response::new(ResolveFloatResponse {
                value: Some(1.0),
                reason: "test".to_string(),
                variant: Some("test".to_string()),
                metadata: Some(create_test_metadata()),
            }))
        }

        async fn resolve_int(
            &self,
            _request: Request<ResolveIntRequest>,
        ) -> Result<Response<ResolveIntResponse>, Status> {
            Ok(Response::new(ResolveIntResponse {
                value: Some(42),
                reason: "test".to_string(),
                variant: Some("test".to_string()),
                metadata: Some(create_test_metadata()),
            }))
        }

        async fn resolve_object(
            &self,
            _request: Request<ResolveObjectRequest>,
        ) -> Result<Response<ResolveObjectResponse>, Status> {
            let mut fields = BTreeMap::new();
            fields.insert(
                "key".to_string(),
                prost_types::Value {
                    kind: Some(prost_types::value::Kind::StringValue("value".to_string())),
                },
            );

            Ok(Response::new(ResolveObjectResponse {
                value: Some(prost_types::Struct { fields }),
                reason: "test".to_string(),
                variant: Some("test".to_string()),
                metadata: Some(create_test_metadata()),
            }))
        }

        type EventStreamStream =
            Pin<Box<dyn Stream<Item = Result<EventStreamResponse, Status>> + Send + 'static>>;

        async fn event_stream(
            &self,
            _request: Request<EventStreamRequest>,
        ) -> Result<Response<Self::EventStreamStream>, Status> {
            let output = tokio_stream::empty();
            Ok(Response::new(Box::pin(output)))
        }
    }

    fn create_test_metadata() -> prost_types::Struct {
        let mut fields = BTreeMap::new();
        fields.insert(
            "bool_key".to_string(),
            prost_types::Value {
                kind: Some(prost_types::value::Kind::BoolValue(true)),
            },
        );
        fields.insert(
            "number_key".to_string(),
            prost_types::Value {
                kind: Some(prost_types::value::Kind::NumberValue(42.0)),
            },
        );
        fields.insert(
            "string_key".to_string(),
            prost_types::Value {
                kind: Some(prost_types::value::Kind::StringValue("test".to_string())),
            },
        );
        prost_types::Struct { fields }
    }

    struct TestServer {
        target: String,
        _shutdown: oneshot::Sender<()>,
    }

    impl TestServer {
        async fn new() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (tx, rx) = oneshot::channel();

            let server = tonic::transport::Server::builder()
                .add_service(ServiceServer::new(MockFlagService))
                .serve_with_incoming(TcpListenerStream::new(listener));

            tokio::spawn(async move {
                tokio::select! {
                    _ = server => {},
                    _ = rx => {},
                }
            });

            Self {
                target: format!("{}:{}", addr.ip(), addr.port()),
                _shutdown: tx,
            }
        }
    }

    #[test(tokio::test(flavor = "multi_thread", worker_threads = 1))]
    async fn test_dns_resolution() {
        let server = TestServer::new().await;
        // Add delay to ensure server is ready
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let options = FlagdOptions {
            host: server.target.clone(),
            port: 8013,
            target_uri: None,
            deadline_ms: 500,
            ..Default::default()
        };
        let resolver = RpcResolver::new(&options).await.unwrap();
        let context = EvaluationContext::default().with_targeting_key("test-user");

        let result = resolver
            .resolve_bool_value("test-flag", &context)
            .await
            .unwrap();
        assert_eq!(result.value, true);
    }

    #[test(tokio::test(flavor = "multi_thread", worker_threads = 1))]
    async fn test_envoy_resolution() {
        let server = TestServer::new().await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let options = FlagdOptions {
            host: server.target.clone(),
            port: 8013,
            target_uri: Some(format!("envoy://{}/flagd-service", server.target)),
            deadline_ms: 500,
            ..Default::default()
        };

        let resolver = RpcResolver::new(&options).await.unwrap();
        let context = EvaluationContext::default().with_targeting_key("test-user");

        let result = resolver
            .resolve_bool_value("test-flag", &context)
            .await
            .unwrap();
        assert_eq!(result.value, true);
    }

    #[test(tokio::test(flavor = "multi_thread", worker_threads = 1))]
    async fn test_value_resolution() {
        let server = TestServer::new().await;
        let options = FlagdOptions {
            host: server.target.clone(),
            port: 8013,
            target_uri: None,
            deadline_ms: 500,
            ..Default::default()
        };
        let resolver = RpcResolver::new(&options).await.unwrap();
        let context = EvaluationContext::default().with_targeting_key("test-user");

        // Test all value types
        assert_eq!(
            resolver
                .resolve_bool_value("test-flag", &context)
                .await
                .unwrap()
                .value,
            true
        );
        assert_eq!(
            resolver
                .resolve_string_value("test-flag", &context)
                .await
                .unwrap()
                .value,
            "test"
        );
        assert_eq!(
            resolver
                .resolve_float_value("test-flag", &context)
                .await
                .unwrap()
                .value,
            1.0
        );
        assert_eq!(
            resolver
                .resolve_int_value("test-flag", &context)
                .await
                .unwrap()
                .value,
            42
        );

        let struct_result = resolver
            .resolve_struct_value("test-flag", &context)
            .await
            .unwrap();
        assert!(!struct_result.value.fields.is_empty());
    }

    #[test(tokio::test(flavor = "multi_thread", worker_threads = 1))]
    async fn test_code_default_resolution() {
        let server = TestServer::new().await;
        let options = FlagdOptions {
            host: server.target.clone(),
            port: 8013,
            target_uri: None,
            deadline_ms: 500,
            ..Default::default()
        };
        let resolver = RpcResolver::new(&options).await.unwrap();
        let context = EvaluationContext::default();

        let err = resolver
            .resolve_bool_value("code-default-flag", &context)
            .await
            .unwrap_err();
        assert!(matches!(err.code, EvaluationErrorCode::FlagNotFound));
        assert!(err.message.unwrap().contains("reason: DEFAULT"));
    }

    #[test(tokio::test(flavor = "multi_thread", worker_threads = 1))]
    async fn test_metadata() {
        let metadata = create_test_metadata();
        let flag_metadata = convert_proto_metadata(metadata);

        assert!(matches!(
            flag_metadata.values.get("bool_key"),
            Some(FlagMetadataValue::Bool(true))
        ));
        assert!(matches!(
            flag_metadata.values.get("number_key"),
            Some(FlagMetadataValue::Float(42.0))
        ));
        assert!(matches!(
            flag_metadata.values.get("string_key"),
            Some(FlagMetadataValue::String(s)) if s == "test"
        ));
    }

    #[test(tokio::test(flavor = "multi_thread", worker_threads = 1))]
    async fn test_standard_connection() {
        let server = TestServer::new().await;
        let parts: Vec<&str> = server.target.split(':').collect();
        let options = FlagdOptions {
            host: parts[0].to_string(),
            port: parts[1].parse().unwrap(),
            target_uri: None,
            deadline_ms: 500,
            ..Default::default()
        };

        let resolver = RpcResolver::new(&options).await.unwrap();
        let context = EvaluationContext::default().with_targeting_key("test-user");

        let result = resolver
            .resolve_bool_value("test-flag", &context)
            .await
            .unwrap();
        assert_eq!(result.value, true);
    }

    #[test(tokio::test(flavor = "multi_thread", worker_threads = 1))]
    async fn test_envoy_connection() {
        let server = TestServer::new().await;
        let parts: Vec<&str> = server.target.split(':').collect();
        let options = FlagdOptions {
            host: parts[0].to_string(),
            port: parts[1].parse().unwrap(),
            target_uri: Some(format!("envoy://{}/flagd-service", server.target)),
            deadline_ms: 500,
            ..Default::default()
        };

        let resolver = RpcResolver::new(&options).await.unwrap();
        let context = EvaluationContext::default().with_targeting_key("test-user");

        let result = resolver
            .resolve_bool_value("test-flag", &context)
            .await
            .unwrap();
        assert_eq!(result.value, true);
    }

    #[test(tokio::test(flavor = "multi_thread", worker_threads = 1))]
    #[serial]
    async fn test_retry_mechanism() {
        // Bind to a port but don't accept connections - this causes immediate connection failures
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Drop the listener immediately to ensure the port rejects connections
        drop(listener);

        let options = FlagdOptions {
            host: addr.ip().to_string(),
            port: addr.port(),
            retry_backoff_ms: 100,
            retry_backoff_max_ms: 400,
            retry_grace_period: 3,
            deadline_ms: 100, // Short timeout for fast failures
            ..Default::default()
        };

        let start = Instant::now();
        let result = RpcResolver::new(&options).await;
        let duration = start.elapsed();

        assert!(result.is_err());
        // Should take at least 300ms (100ms + 200ms delays)
        assert!(duration.as_millis() >= 300);
        // Allow some buffer for system overhead and processing time
        assert!(duration.as_millis() < 600);
    }

    #[test(tokio::test)]
    async fn test_successful_retry() {
        let server = TestServer::new().await;
        let options = FlagdOptions {
            host: server.target.clone(),
            port: 8013,
            retry_backoff_ms: 100,
            retry_backoff_max_ms: 400,
            retry_grace_period: 3,
            ..Default::default()
        };

        let resolver = RpcResolver::new(&options).await.unwrap();
        let context = EvaluationContext::default();

        let result = resolver
            .resolve_bool_value("test-flag", &context)
            .await
            .unwrap();
        assert_eq!(result.value, true);
    }

    #[test(tokio::test)]
    async fn test_rpc_unix_socket_connection() {
        let tmp_dir = TempDir::new().unwrap();
        let socket_path = tmp_dir.path().join("test.sock");
        let socket_path_str = socket_path.to_str().unwrap().to_string();

        // Start mock gRPC server with proper shutdown handling
        let server_handle = tokio::spawn(async move {
            let uds = UnixListener::bind(&socket_path).unwrap();
            Server::builder()
                .add_service(ServiceServer::new(MockFlagService))
                .serve_with_incoming(UnixListenerStream::new(uds))
                .await
                .unwrap();
        });

        // Give server time to start
        tokio::time::sleep(Duration::from_millis(100)).await;

        let options = FlagdOptions {
            socket_path: Some(socket_path_str),
            retry_backoff_ms: 100,
            retry_backoff_max_ms: 400,
            retry_grace_period: 3,
            ..Default::default()
        };

        let resolver = RpcResolver::new(&options).await;
        assert!(resolver.is_ok());

        // Clean shutdown
        server_handle.abort();
    }

    #[test]
    fn test_grpc_error_code_mapping() {
        use tonic::Code;

        // Test NOT_FOUND -> FlagNotFound
        let status = tonic::Status::new(Code::NotFound, "Flag not found");
        let error_code = map_grpc_status_to_error_code(&status);
        assert!(matches!(error_code, EvaluationErrorCode::FlagNotFound));

        // Test INVALID_ARGUMENT -> InvalidContext
        let status = tonic::Status::new(Code::InvalidArgument, "Invalid context");
        let error_code = map_grpc_status_to_error_code(&status);
        assert!(matches!(error_code, EvaluationErrorCode::InvalidContext));

        // Test UNAUTHENTICATED -> General
        let status = tonic::Status::new(Code::Unauthenticated, "Not authenticated");
        let error_code = map_grpc_status_to_error_code(&status);
        assert!(matches!(error_code, EvaluationErrorCode::General(_)));

        // Test PERMISSION_DENIED -> General
        let status = tonic::Status::new(Code::PermissionDenied, "Access denied");
        let error_code = map_grpc_status_to_error_code(&status);
        assert!(matches!(error_code, EvaluationErrorCode::General(_)));

        // Test FAILED_PRECONDITION -> TypeMismatch
        let status = tonic::Status::new(Code::FailedPrecondition, "Type mismatch");
        let error_code = map_grpc_status_to_error_code(&status);
        assert!(matches!(error_code, EvaluationErrorCode::TypeMismatch));

        // Test DEADLINE_EXCEEDED -> General
        let status = tonic::Status::new(Code::DeadlineExceeded, "Timeout");
        let error_code = map_grpc_status_to_error_code(&status);
        assert!(matches!(error_code, EvaluationErrorCode::General(_)));

        // Test UNAVAILABLE -> General
        let status = tonic::Status::new(Code::Unavailable, "Service unavailable");
        let error_code = map_grpc_status_to_error_code(&status);
        assert!(matches!(error_code, EvaluationErrorCode::General(_)));
    }

    type EventStreamSender = Arc<
        tokio::sync::Mutex<Option<tokio::sync::mpsc::Sender<Result<EventStreamResponse, Status>>>>,
    >;

    struct StreamingMockFlagService {
        bool_calls: Arc<std::sync::atomic::AtomicUsize>,
        string_calls: Arc<std::sync::atomic::AtomicUsize>,
        float_calls: Arc<std::sync::atomic::AtomicUsize>,
        int_calls: Arc<std::sync::atomic::AtomicUsize>,
        object_calls: Arc<std::sync::atomic::AtomicUsize>,
        event_tx: EventStreamSender,
        bool_value: Arc<std::sync::atomic::AtomicBool>,
        reason: Arc<tokio::sync::RwLock<String>>,
        send_ready: Arc<std::sync::atomic::AtomicBool>,
    }

    #[tonic::async_trait]
    impl Service for StreamingMockFlagService {
        async fn resolve_boolean(
            &self,
            _request: Request<ResolveBooleanRequest>,
        ) -> Result<Response<ResolveBooleanResponse>, Status> {
            self.bool_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let val = self.bool_value.load(std::sync::atomic::Ordering::SeqCst);
            let reason = self.reason.read().await.clone();
            Ok(Response::new(ResolveBooleanResponse {
                value: Some(val),
                reason,
                variant: Some(if val { "on" } else { "off" }.to_string()),
                metadata: Some(create_test_metadata()),
            }))
        }

        async fn resolve_string(
            &self,
            request: Request<ResolveStringRequest>,
        ) -> Result<Response<ResolveStringResponse>, Status> {
            self.string_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let reason = self.reason.read().await.clone();
            Ok(Response::new(ResolveStringResponse {
                value: Some(format!("val-{}", request.get_ref().flag_key)),
                reason,
                variant: Some("v1".to_string()),
                metadata: Some(create_test_metadata()),
            }))
        }

        async fn resolve_float(
            &self,
            _request: Request<ResolveFloatRequest>,
        ) -> Result<Response<ResolveFloatResponse>, Status> {
            self.float_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let reason = self.reason.read().await.clone();
            Ok(Response::new(ResolveFloatResponse {
                value: Some(2.5),
                reason,
                variant: Some("half".to_string()),
                metadata: Some(create_test_metadata()),
            }))
        }

        async fn resolve_int(
            &self,
            _request: Request<ResolveIntRequest>,
        ) -> Result<Response<ResolveIntResponse>, Status> {
            self.int_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let reason = self.reason.read().await.clone();
            Ok(Response::new(ResolveIntResponse {
                value: Some(42),
                reason,
                variant: Some("answer".to_string()),
                metadata: Some(create_test_metadata()),
            }))
        }

        async fn resolve_object(
            &self,
            _request: Request<ResolveObjectRequest>,
        ) -> Result<Response<ResolveObjectResponse>, Status> {
            self.object_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let reason = self.reason.read().await.clone();
            let mut fields = BTreeMap::new();
            fields.insert(
                "key".to_string(),
                prost_types::Value {
                    kind: Some(prost_types::value::Kind::StringValue("value".to_string())),
                },
            );
            Ok(Response::new(ResolveObjectResponse {
                value: Some(prost_types::Struct { fields }),
                reason,
                variant: Some("obj".to_string()),
                metadata: Some(create_test_metadata()),
            }))
        }

        type EventStreamStream =
            Pin<Box<dyn Stream<Item = Result<EventStreamResponse, Status>> + Send + 'static>>;

        async fn event_stream(
            &self,
            _request: Request<EventStreamRequest>,
        ) -> Result<Response<Self::EventStreamStream>, Status> {
            if !self.send_ready.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(Status::unavailable("event stream unavailable"));
            }
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            let _ = tx
                .send(Ok(EventStreamResponse {
                    r#type: "provider_ready".to_string(),
                    data: None,
                }))
                .await;
            *self.event_tx.lock().await = Some(tx);
            let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
            Ok(Response::new(Box::pin(stream)))
        }
    }

    struct StreamingTestHarness {
        target: String,
        bool_calls: Arc<std::sync::atomic::AtomicUsize>,
        string_calls: Arc<std::sync::atomic::AtomicUsize>,
        float_calls: Arc<std::sync::atomic::AtomicUsize>,
        int_calls: Arc<std::sync::atomic::AtomicUsize>,
        object_calls: Arc<std::sync::atomic::AtomicUsize>,
        reason: Arc<tokio::sync::RwLock<String>>,
        send_ready: Arc<std::sync::atomic::AtomicBool>,
        event_tx: EventStreamSender,
        _shutdown: oneshot::Sender<()>,
    }

    async fn start_streaming_server(
        initial_reason: &str,
        send_ready: bool,
    ) -> StreamingTestHarness {
        let bool_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let string_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let float_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let int_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let object_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let bool_value = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let reason = Arc::new(tokio::sync::RwLock::new(initial_reason.to_string()));
        let send_ready_flag = Arc::new(std::sync::atomic::AtomicBool::new(send_ready));
        let event_tx = Arc::new(tokio::sync::Mutex::new(None));

        let svc = StreamingMockFlagService {
            bool_calls: Arc::clone(&bool_calls),
            string_calls: Arc::clone(&string_calls),
            float_calls: Arc::clone(&float_calls),
            int_calls: Arc::clone(&int_calls),
            object_calls: Arc::clone(&object_calls),
            event_tx: Arc::clone(&event_tx),
            bool_value,
            reason: Arc::clone(&reason),
            send_ready: Arc::clone(&send_ready_flag),
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();

        let server = Server::builder()
            .add_service(ServiceServer::new(svc))
            .serve_with_incoming(TcpListenerStream::new(listener));

        tokio::spawn(async move {
            tokio::select! {
                _ = server => {},
                _ = shutdown_rx => {},
            }
        });

        StreamingTestHarness {
            target: format!("{}:{}", addr.ip(), addr.port()),
            bool_calls,
            string_calls,
            float_calls,
            int_calls,
            object_calls,
            reason,
            send_ready: send_ready_flag,
            event_tx,
            _shutdown: shutdown_tx,
        }
    }

    async fn wait_for_epoch_change(resolver: &RpcResolver, previous_epoch: u64) -> u64 {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let epoch = resolver.cache_state.lock().await.epoch;
                if epoch != previous_epoch {
                    return epoch;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for RPC cache epoch change")
    }

    #[test(tokio::test(flavor = "multi_thread", worker_threads = 2))]
    async fn test_rpc_caches_static_flags_and_preserves_details() {
        let h = start_streaming_server("STATIC", true).await;

        let options = FlagdOptions {
            host: h.target,
            port: 8013,
            deadline_ms: 500,
            cache_settings: Some(crate::CacheSettings {
                cache_type: crate::CacheType::Lru,
                max_size: 100,
                ttl: Some(Duration::from_secs(60)),
            }),
            ..Default::default()
        };
        let resolver = RpcResolver::new(&options).await.unwrap();

        let ctx1 = EvaluationContext::default().with_targeting_key("user-1");
        let ctx2 = EvaluationContext::default().with_targeting_key("user-2");

        // Bool
        let b1 = resolver
            .resolve_bool_value("bool-flag", &ctx1)
            .await
            .unwrap();
        assert!(b1.value);
        assert_eq!(b1.variant.as_deref(), Some("on"));
        assert_eq!(
            b1.flag_metadata
                .as_ref()
                .and_then(|m| m.values.get("string_key")),
            Some(&open_feature::FlagMetadataValue::String("test".to_string()))
        );

        let b2 = resolver
            .resolve_bool_value("bool-flag", &ctx2)
            .await
            .unwrap();
        assert!(b2.value);
        assert_eq!(b2.reason, Some(EvaluationReason::Cached));
        assert_eq!(b2.variant, b1.variant);
        assert_eq!(b2.flag_metadata, b1.flag_metadata);
        assert_eq!(h.bool_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // String
        let s1 = resolver
            .resolve_string_value("str-flag", &ctx1)
            .await
            .unwrap();
        assert_eq!(s1.variant.as_deref(), Some("v1"));
        assert!(s1.flag_metadata.is_some());
        let s2 = resolver
            .resolve_string_value("str-flag", &ctx2)
            .await
            .unwrap();
        assert_eq!(s2.value, "val-str-flag");
        assert_eq!(s2.reason, Some(EvaluationReason::Cached));
        assert_eq!(s2.variant, s1.variant);
        assert_eq!(s2.flag_metadata, s1.flag_metadata);
        assert_eq!(h.string_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Int
        let i1 = resolver.resolve_int_value("int-flag", &ctx1).await.unwrap();
        assert_eq!(i1.variant.as_deref(), Some("answer"));
        assert!(i1.flag_metadata.is_some());
        let i2 = resolver.resolve_int_value("int-flag", &ctx2).await.unwrap();
        assert_eq!(i2.value, 42);
        assert_eq!(i2.reason, Some(EvaluationReason::Cached));
        assert_eq!(i2.variant, i1.variant);
        assert_eq!(i2.flag_metadata, i1.flag_metadata);
        assert_eq!(h.int_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Float
        let f1 = resolver
            .resolve_float_value("float-flag", &ctx1)
            .await
            .unwrap();
        assert_eq!(f1.variant.as_deref(), Some("half"));
        assert!(f1.flag_metadata.is_some());
        let f2 = resolver
            .resolve_float_value("float-flag", &ctx2)
            .await
            .unwrap();
        assert_eq!(f2.value, 2.5);
        assert_eq!(f2.reason, Some(EvaluationReason::Cached));
        assert_eq!(f2.variant, f1.variant);
        assert_eq!(f2.flag_metadata, f1.flag_metadata);
        assert_eq!(h.float_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Struct
        let obj1 = resolver
            .resolve_struct_value("obj-flag", &ctx1)
            .await
            .unwrap();
        assert_eq!(obj1.variant.as_deref(), Some("obj"));
        assert!(obj1.flag_metadata.is_some());
        let obj2 = resolver
            .resolve_struct_value("obj-flag", &ctx2)
            .await
            .unwrap();
        assert_eq!(obj2.value, obj1.value);
        assert_eq!(obj2.reason, Some(EvaluationReason::Cached));
        assert_eq!(obj2.variant, obj1.variant);
        assert_eq!(obj2.flag_metadata, obj1.flag_metadata);
        assert_eq!(h.object_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test(tokio::test(flavor = "multi_thread", worker_threads = 2))]
    async fn test_rpc_does_not_cache_non_static_flags() {
        let h = start_streaming_server("TARGETING_MATCH", true).await;

        let options = FlagdOptions {
            host: h.target,
            port: 8013,
            deadline_ms: 500,
            cache_settings: Some(crate::CacheSettings {
                cache_type: crate::CacheType::Lru,
                max_size: 100,
                ttl: Some(Duration::from_secs(60)),
            }),
            ..Default::default()
        };
        let resolver = RpcResolver::new(&options).await.unwrap();
        let ctx = EvaluationContext::default().with_targeting_key("user-1");

        let r1 = resolver
            .resolve_bool_value("targeted-flag", &ctx)
            .await
            .unwrap();
        let r2 = resolver
            .resolve_bool_value("targeted-flag", &ctx)
            .await
            .unwrap();
        assert_ne!(r1.reason, Some(EvaluationReason::Cached));
        assert_ne!(r2.reason, Some(EvaluationReason::Cached));
        assert_eq!(h.bool_calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        *h.reason.write().await = "DEFAULT".to_string();
        let r3 = resolver
            .resolve_bool_value("default-flag", &ctx)
            .await
            .unwrap();
        let r4 = resolver
            .resolve_bool_value("default-flag", &ctx)
            .await
            .unwrap();
        assert_ne!(r3.reason, Some(EvaluationReason::Cached));
        assert_ne!(r4.reason, Some(EvaluationReason::Cached));
        assert_eq!(h.bool_calls.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    #[test(tokio::test(flavor = "multi_thread", worker_threads = 2))]
    async fn test_rpc_does_not_cache_when_event_stream_unavailable() {
        let h = start_streaming_server("STATIC", false).await;

        let options = FlagdOptions {
            host: h.target,
            port: 8013,
            deadline_ms: 200,
            retry_backoff_ms: 5000,
            retry_backoff_max_ms: 5000,
            cache_settings: Some(crate::CacheSettings {
                cache_type: crate::CacheType::Lru,
                max_size: 100,
                ttl: Some(Duration::from_secs(60)),
            }),
            ..Default::default()
        };
        let resolver = RpcResolver::new(&options).await.unwrap();
        let ctx = EvaluationContext::default();

        let r1 = resolver
            .resolve_bool_value("bool-flag", &ctx)
            .await
            .unwrap();
        let r2 = resolver
            .resolve_bool_value("bool-flag", &ctx)
            .await
            .unwrap();
        assert_ne!(r1.reason, Some(EvaluationReason::Cached));
        assert_ne!(r2.reason, Some(EvaluationReason::Cached));
        assert_eq!(h.bool_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test(tokio::test(flavor = "multi_thread", worker_threads = 2))]
    async fn test_rpc_invalidates_cache_on_configuration_change_and_stream_disconnect() {
        let h = start_streaming_server("STATIC", true).await;

        let options = FlagdOptions {
            host: h.target,
            port: 8013,
            deadline_ms: 500,
            retry_backoff_ms: 5000,
            retry_backoff_max_ms: 5000,
            cache_settings: Some(crate::CacheSettings {
                cache_type: crate::CacheType::Lru,
                max_size: 100,
                ttl: Some(Duration::from_secs(60)),
            }),
            ..Default::default()
        };
        let resolver = RpcResolver::new(&options).await.unwrap();
        let ctx = EvaluationContext::default();

        // Populate cache for flag-a and flag-b
        let _ = resolver.resolve_string_value("flag-a", &ctx).await.unwrap();
        let _ = resolver.resolve_string_value("flag-b", &ctx).await.unwrap();
        assert_eq!(h.string_calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        // Both hit cache
        let a_cached = resolver.resolve_string_value("flag-a", &ctx).await.unwrap();
        let b_cached = resolver.resolve_string_value("flag-b", &ctx).await.unwrap();
        assert_eq!(a_cached.reason, Some(EvaluationReason::Cached));
        assert_eq!(b_cached.reason, Some(EvaluationReason::Cached));
        assert_eq!(h.string_calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        // Send configuration_change for flag-a only
        let epoch_before = resolver.cache_state.lock().await.epoch;
        let mut changed_flags = BTreeMap::new();
        changed_flags.insert(
            "flag-a".to_string(),
            prost_types::Value {
                kind: Some(prost_types::value::Kind::StructValue(prost_types::Struct {
                    fields: BTreeMap::new(),
                })),
            },
        );
        let mut event_fields = BTreeMap::new();
        event_fields.insert(
            "flags".to_string(),
            prost_types::Value {
                kind: Some(prost_types::value::Kind::StructValue(prost_types::Struct {
                    fields: changed_flags,
                })),
            },
        );
        {
            let guard = h.event_tx.lock().await;
            guard
                .as_ref()
                .unwrap()
                .send(Ok(EventStreamResponse {
                    r#type: "configuration_change".to_string(),
                    data: Some(prost_types::Struct {
                        fields: event_fields,
                    }),
                }))
                .await
                .unwrap();
        }
        let epoch_after_targeted = wait_for_epoch_change(&resolver, epoch_before).await;

        // flag-a must re-fetch, flag-b stays cached
        let a_refetched = resolver.resolve_string_value("flag-a", &ctx).await.unwrap();
        let b_still_cached = resolver.resolve_string_value("flag-b", &ctx).await.unwrap();
        assert_ne!(a_refetched.reason, Some(EvaluationReason::Cached));
        assert_eq!(b_still_cached.reason, Some(EvaluationReason::Cached));
        assert_eq!(h.string_calls.load(std::sync::atomic::Ordering::SeqCst), 3);

        // Send configuration_change with empty/missing flags -> full purge
        {
            let guard = h.event_tx.lock().await;
            guard
                .as_ref()
                .unwrap()
                .send(Ok(EventStreamResponse {
                    r#type: "configuration_change".to_string(),
                    data: None,
                }))
                .await
                .unwrap();
        }
        let epoch_after_purge = wait_for_epoch_change(&resolver, epoch_after_targeted).await;

        let b_after_purge = resolver.resolve_string_value("flag-b", &ctx).await.unwrap();
        assert_ne!(b_after_purge.reason, Some(EvaluationReason::Cached));
        assert_eq!(h.string_calls.load(std::sync::atomic::Ordering::SeqCst), 4);

        // Drop event stream sender -> cache is purged and caching stays disabled while disconnected
        h.send_ready
            .store(false, std::sync::atomic::Ordering::SeqCst);
        h.event_tx.lock().await.take();
        let _ = wait_for_epoch_change(&resolver, epoch_after_purge).await;

        let b_after_disconnect_1 = resolver.resolve_string_value("flag-b", &ctx).await.unwrap();
        let b_after_disconnect_2 = resolver.resolve_string_value("flag-b", &ctx).await.unwrap();
        assert_ne!(b_after_disconnect_1.reason, Some(EvaluationReason::Cached));
        assert_ne!(b_after_disconnect_2.reason, Some(EvaluationReason::Cached));
        assert_eq!(h.string_calls.load(std::sync::atomic::Ordering::SeqCst), 6);
    }

    #[test(tokio::test(flavor = "multi_thread", worker_threads = 2))]
    async fn test_rpc_enforces_stream_deadline_on_open_stream() {
        // The mock never ends the stream, like a connection that was dropped silently.
        let h = start_streaming_server("STATIC", true).await;

        let options = FlagdOptions {
            host: h.target,
            port: 8013,
            deadline_ms: 500,
            stream_deadline_ms: 200,
            retry_backoff_ms: 10,
            cache_settings: Some(crate::CacheSettings {
                cache_type: crate::CacheType::Lru,
                max_size: 100,
                ttl: None,
            }),
            ..Default::default()
        };
        let resolver = RpcResolver::new(&options).await.unwrap();
        let ctx = EvaluationContext::default();

        let _ = resolver.resolve_string_value("flag-a", &ctx).await.unwrap();
        let cached = resolver.resolve_string_value("flag-a", &ctx).await.unwrap();
        assert_eq!(cached.reason, Some(EvaluationReason::Cached));

        // The deadline purges the cache, then the new stream activates caching again.
        let epoch_open = resolver.cache_state.lock().await.epoch;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                {
                    let state = resolver.cache_state.lock().await;
                    if state.active && state.epoch != epoch_open {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for the event stream to reconnect");

        let refetched = resolver.resolve_string_value("flag-a", &ctx).await.unwrap();
        assert_ne!(refetched.reason, Some(EvaluationReason::Cached));
        assert_eq!(h.string_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test(tokio::test(flavor = "multi_thread", worker_threads = 2))]
    async fn test_rpc_event_stream_sends_keep_alive_pings() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let h = start_streaming_server("STATIC", true).await;

        // Proxy that counts the bytes the client sends on the event stream connection, which is
        // the second one the resolver opens.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let sent = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&sent);
        let upstream = h.target.clone();
        tokio::spawn(async move {
            let mut connections = 0;
            while let Ok((client, _)) = listener.accept().await {
                connections += 1;
                let is_event_stream = connections == 2;
                let server = tokio::net::TcpStream::connect(&upstream).await.unwrap();
                let (mut client_read, mut client_write) = client.into_split();
                let (mut server_read, mut server_write) = server.into_split();
                let counter = Arc::clone(&counter);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    while let Ok(n) = client_read.read(&mut buf).await {
                        if n == 0 || server_write.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                        if is_event_stream {
                            counter.fetch_add(n, Ordering::SeqCst);
                        }
                    }
                });
                tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut server_read, &mut client_write).await;
                });
            }
        });

        let options = FlagdOptions {
            host: addr.ip().to_string(),
            port: addr.port(),
            deadline_ms: 500,
            keep_alive_time_ms: 100,
            cache_settings: Some(crate::CacheSettings::default()),
            ..Default::default()
        };
        let resolver = RpcResolver::new(&options).await.unwrap();
        assert!(resolver.cache_state.lock().await.active);

        // The stream is idle now, so only keepalive pings add traffic.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let idle_start = sent.load(Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(5), async {
            while sent.load(Ordering::SeqCst) == idle_start {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("no keepalive ping on the idle event stream connection");
    }

    #[test(tokio::test)]
    async fn test_handle_configuration_change_edge_cases() {
        let cache = CacheService::<CachedResolution>::new(crate::CacheSettings {
            cache_type: crate::CacheType::InMemory,
            max_size: 10,
            ttl: None,
        });
        let state = Mutex::new(RpcCacheState {
            active: true,
            epoch: 0,
        });
        let sample = CachedResolution::from_resolution(
            Value::Bool(true),
            &ResolutionDetails {
                value: true,
                variant: Some("on".to_string()),
                reason: Some(EvaluationReason::Static),
                flag_metadata: None,
            },
        );

        // Empty flags map triggers full purge
        cache.add_by_key("a", sample.clone()).await;
        cache.add_by_key("b", sample.clone()).await;
        let mut fields = BTreeMap::new();
        fields.insert(
            "flags".to_string(),
            prost_types::Value {
                kind: Some(prost_types::value::Kind::StructValue(prost_types::Struct {
                    fields: BTreeMap::new(),
                })),
            },
        );
        RpcResolver::handle_configuration_change(
            &cache,
            &state,
            Some(prost_types::Struct { fields }),
        )
        .await;
        assert!(cache.get_by_key("a").await.is_none());
        assert!(cache.get_by_key("b").await.is_none());

        // Flat flagKey removes only that key
        cache.add_by_key("a", sample.clone()).await;
        cache.add_by_key("b", sample).await;
        let mut flat = BTreeMap::new();
        flat.insert(
            "flagKey".to_string(),
            prost_types::Value {
                kind: Some(prost_types::value::Kind::StringValue("a".to_string())),
            },
        );
        RpcResolver::handle_configuration_change(
            &cache,
            &state,
            Some(prost_types::Struct { fields: flat }),
        )
        .await;
        assert!(cache.get_by_key("a").await.is_none());
        assert!(cache.get_by_key("b").await.is_some());
    }
}
