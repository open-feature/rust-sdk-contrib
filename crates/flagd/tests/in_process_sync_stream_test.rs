//! In-process resolver behaviour when the `SyncFlags` stream fails, against a scripted sync server.

use futures_core::Stream;
use open_feature::EvaluationContext;
use open_feature::provider::{FeatureProvider, ProviderStatus};
use open_feature_flagd::flagd::sync::v1::{
    FetchAllFlagsRequest, FetchAllFlagsResponse, GetMetadataRequest, GetMetadataResponse,
    SyncFlagsRequest, SyncFlagsResponse,
    flag_sync_service_server::{FlagSyncService, FlagSyncServiceServer},
};
use open_feature_flagd::{FlagdOptions, FlagdProvider, ResolverType};
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use test_log::test;
use tokio::net::TcpListener;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status, transport::Server};

/// Larger than tonic's default 4 MiB limit for received messages.
const OVERSIZED: usize = 5 * 1024 * 1024;

/// How the server answers one `SyncFlags` request.
enum Reply {
    /// Reject the request.
    Reject(Status),
    /// Send the messages, then keep the stream open.
    Open(Vec<String>),
    /// Send the messages, then close the stream without an error.
    Close(Vec<String>),
    /// Send the messages, then fail the stream.
    Fail(Vec<String>, Status),
}

#[derive(Clone)]
struct ScriptedSyncServer {
    /// Replies for the first requests, in order.
    script: Arc<Mutex<VecDeque<Reply>>>,
    /// Arrival time of each request.
    requests: Arc<Mutex<Vec<Instant>>>,
}

impl ScriptedSyncServer {
    /// Starts the server. After the end of the script, it opens streams that stay silent.
    async fn start(script: impl IntoIterator<Item = Reply>) -> (Self, u16) {
        let server = Self {
            script: Arc::new(Mutex::new(script.into_iter().collect())),
            requests: Arc::default(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(
            Server::builder()
                .add_service(FlagSyncServiceServer::new(server.clone()))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        (server, port)
    }

    /// Time between consecutive requests.
    fn gaps(&self) -> Vec<Duration> {
        let requests = self.requests.lock().unwrap();
        requests.windows(2).map(|w| w[1] - w[0]).collect()
    }
}

#[tonic::async_trait]
impl FlagSyncService for ScriptedSyncServer {
    type SyncFlagsStream = Pin<Box<dyn Stream<Item = Result<SyncFlagsResponse, Status>> + Send>>;

    async fn sync_flags(
        &self,
        _request: Request<SyncFlagsRequest>,
    ) -> Result<Response<Self::SyncFlagsStream>, Status> {
        self.requests.lock().unwrap().push(Instant::now());
        let reply = self.script.lock().unwrap().pop_front();

        let messages = |configs: Vec<String>| {
            tokio_stream::iter(configs.into_iter().map(|flag_configuration| {
                Ok(SyncFlagsResponse {
                    flag_configuration,
                    ..Default::default()
                })
            }))
        };
        match reply {
            None => Ok(Response::new(Box::pin(tokio_stream::pending()))),
            Some(Reply::Reject(status)) => Err(status),
            Some(Reply::Open(configs)) => Ok(Response::new(Box::pin(
                messages(configs).chain(tokio_stream::pending()),
            ))),
            Some(Reply::Close(configs)) => Ok(Response::new(Box::pin(messages(configs)))),
            Some(Reply::Fail(configs, status)) => Ok(Response::new(Box::pin(
                messages(configs).chain(tokio_stream::once(Err(status))),
            ))),
        }
    }

    async fn fetch_all_flags(
        &self,
        _request: Request<FetchAllFlagsRequest>,
    ) -> Result<Response<FetchAllFlagsResponse>, Status> {
        Err(Status::unimplemented("not used by the provider"))
    }

    #[allow(deprecated)]
    async fn get_metadata(
        &self,
        _request: Request<GetMetadataRequest>,
    ) -> Result<Response<GetMetadataResponse>, Status> {
        Err(Status::unimplemented("not used by the provider"))
    }
}

fn config(default_variant: &str) -> String {
    format!(
        r#"{{"flags": {{"flag": {{"state": "ENABLED", "variants": {{"on": true, "off": false}}, "defaultVariant": "{default_variant}"}}}}}}"#
    )
}

fn options(port: u16) -> FlagdOptions {
    FlagdOptions {
        host: "127.0.0.1".to_string(),
        port,
        target_uri: None,
        socket_path: None,
        resolver_type: ResolverType::InProcess,
        cache_settings: None,
        retry_backoff_ms: 20,
        retry_backoff_max_ms: 1000,
        ..Default::default()
    }
}

async fn flag_value(provider: &FlagdProvider) -> bool {
    provider
        .resolve_bool_value("flag", &EvaluationContext::default())
        .await
        .unwrap()
        .value
}

async fn wait_until(what: &str, condition: impl AsyncFn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !condition().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

#[test(tokio::test)]
async fn stream_error_makes_the_provider_stale() {
    let (_server, port) = ScriptedSyncServer::start([Reply::Fail(
        vec![config("on")],
        Status::unavailable("flagd is restarting"),
    )])
    .await;
    let provider = FlagdProvider::new(options(port)).await.unwrap();

    wait_until("the provider is stale", async || {
        provider.status() == ProviderStatus::STALE
    })
    .await;
    assert!(flag_value(&provider).await, "keeps the last known flags");
}

#[test(tokio::test)]
async fn next_sync_after_errors_makes_the_provider_ready() {
    let (_server, port) = ScriptedSyncServer::start([
        Reply::Fail(vec![config("on")], Status::unavailable("restarting")),
        Reply::Reject(Status::unavailable("restarting")),
        Reply::Open(vec![config("off")]),
    ])
    .await;
    let provider = FlagdProvider::new(options(port)).await.unwrap();

    wait_until("the new flags are used", async || {
        !flag_value(&provider).await
    })
    .await;
    assert_eq!(provider.status(), ProviderStatus::Ready);
}

#[test(tokio::test)]
async fn clean_close_makes_the_provider_stale() {
    let (_server, port) = ScriptedSyncServer::start([Reply::Close(vec![config("on")])]).await;
    let provider = FlagdProvider::new(options(port)).await.unwrap();

    wait_until("the provider is stale", async || {
        provider.status() == ProviderStatus::STALE
    })
    .await;
    assert!(flag_value(&provider).await, "keeps the last known flags");
}

#[test(tokio::test)]
async fn oversized_message_makes_the_provider_stale() {
    let oversized = format!("{}{}", config("off"), " ".repeat(OVERSIZED));
    let (_server, port) =
        ScriptedSyncServer::start([Reply::Open(vec![config("on"), oversized])]).await;
    let provider = FlagdProvider::new(options(port)).await.unwrap();

    wait_until("the provider is stale", async || {
        provider.status() == ProviderStatus::STALE
    })
    .await;
    assert!(flag_value(&provider).await, "keeps the last known flags");
}

#[test(tokio::test)]
async fn initialization_survives_rejected_requests() {
    let (_server, port) = ScriptedSyncServer::start([
        Reply::Reject(Status::unavailable("starting")),
        Reply::Reject(Status::unavailable("starting")),
        Reply::Open(vec![config("on")]),
    ])
    .await;

    let provider = FlagdProvider::new(options(port)).await.unwrap();

    assert_eq!(provider.status(), ProviderStatus::Ready);
    assert!(flag_value(&provider).await);
}

#[test(tokio::test)]
async fn failed_initialization_reports_the_sync_error() {
    let reject = || Reply::Reject(Status::permission_denied("bad selector"));
    let (_server, port) = ScriptedSyncServer::start(std::iter::repeat_with(reject).take(100)).await;

    let error = FlagdProvider::new(options(port)).await.unwrap_err();

    assert!(error.to_string().contains("bad selector"), "{error}");
}

#[test(tokio::test)]
async fn failed_initialization_reports_the_connection_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let error = FlagdProvider::new(FlagdOptions {
        retry_backoff_ms: 1000,
        ..options(port)
    })
    .await
    .unwrap_err();

    assert!(error.to_string().contains("Failed to connect"), "{error}");
}

#[test(tokio::test)]
async fn backoff_grows_across_errors_and_resets_after_a_sync() {
    let unavailable = || Status::unavailable("flagd is down");
    let (server, port) = ScriptedSyncServer::start([
        // 20, 40, 80, 160 and 320 ms of backoff
        Reply::Reject(unavailable()),
        Reply::Reject(unavailable()),
        Reply::Reject(unavailable()),
        Reply::Reject(unavailable()),
        Reply::Reject(unavailable()),
        // back to 20 ms
        Reply::Fail(vec![config("on")], unavailable()),
        Reply::Open(vec![config("on")]),
    ])
    .await;

    let _provider = FlagdProvider::new(options(port)).await.unwrap();
    wait_until("the stream is open again", async || {
        server.gaps().len() == 6
    })
    .await;

    let gaps = server.gaps();
    assert!(gaps[4] >= Duration::from_millis(320), "{gaps:?}");
    assert!(gaps[5] < Duration::from_millis(320), "{gaps:?}");
}

#[test(tokio::test)]
async fn backoff_grows_across_clean_closes_without_a_sync() {
    // 20, 40, 80, 160 and 320 ms of backoff
    let closes = std::iter::repeat_with(|| Reply::Close(vec![])).take(5);
    let (server, port) =
        ScriptedSyncServer::start(closes.chain([Reply::Open(vec![config("on")])])).await;

    let provider = FlagdProvider::new(options(port)).await.unwrap();

    assert_eq!(provider.status(), ProviderStatus::Ready);
    let gaps = server.gaps();
    assert!(gaps[4] >= Duration::from_millis(320), "{gaps:?}");
}

#[test(tokio::test)]
async fn many_syncs_do_not_block_evaluation() {
    let mut configs = vec![config("on"); 1100];
    configs.push(config("off"));
    let (_server, port) = ScriptedSyncServer::start([Reply::Open(configs)]).await;
    let provider = FlagdProvider::new(options(port)).await.unwrap();

    wait_until("the last sync is applied", async || {
        !flag_value(&provider).await
    })
    .await;
}
