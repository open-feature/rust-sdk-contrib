use common::{FLAGD_CONFIG, FLAGD_OFREP_PORT, FLAGD_PORT, FLAGD_SYNC_PORT, Flagd};
use open_feature::provider::FeatureProvider;
use open_feature::{EvaluationContext, EvaluationReason, Value};
use open_feature_flagd::{CacheSettings, CacheType, FlagdOptions, FlagdProvider, ResolverType};
use test_log::test;
use testcontainers::runners::AsyncRunner;
use tokio::time::Duration;

mod common;

const CACHE_POLICY_CONFIG: &str = r#"{
    "$schema": "https://flagd.dev/schema/v0/flags.json",
    "flags": {
        "targeted-string": {
            "state": "ENABLED",
            "variants": {
                "internal": "INTERNAL",
                "external": "EXTERNAL"
            },
            "defaultVariant": "external",
            "targeting": {
                "if": [
                    {
                        "==": [
                            {
                                "var": [
                                    "segment"
                                ]
                            },
                            "internal"
                        ]
                    },
                    "internal",
                    "external"
                ]
            }
        }
    }
}"#;

#[test(tokio::test)]
async fn test_cache_ttl_and_config_change() {
    let flagd = Flagd::new()
        .with_config(FLAGD_CONFIG)
        .start()
        .await
        .unwrap();
    let port = flagd.get_host_port_ipv4(FLAGD_PORT).await.unwrap();

    let provider = FlagdProvider::new(FlagdOptions {
        host: "localhost".to_string(),
        port,
        target_uri: None,
        resolver_type: ResolverType::Rpc,
        cache_settings: Some(CacheSettings {
            cache_type: CacheType::Lru,
            max_size: 100,
            ttl: None,
        }),
        ..Default::default()
    })
    .await
    .unwrap();

    let context = EvaluationContext::default();

    // Wait for a cache hit, so the disconnect below really tests invalidation
    let cached_result = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let result = provider
                .resolve_bool_value("bool-flag", &context)
                .await
                .unwrap();
            if result.reason == Some(EvaluationReason::Cached) {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("timed out waiting for the flag to be cached");
    assert_eq!(cached_result.value, true);

    drop(flagd);

    let modified_config =
        FLAGD_CONFIG.replace("\"defaultVariant\": \"on\"", "\"defaultVariant\": \"off\"");

    let new_flagd = Flagd::new()
        .with_config(modified_config)
        .start()
        .await
        .unwrap();
    let new_port = new_flagd.get_host_port_ipv4(FLAGD_PORT).await.unwrap();

    // Stream disconnect invalidates cached entries per flagd provider specification
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if provider
                .resolve_bool_value("bool-flag", &context)
                .await
                .is_err()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("timed out waiting for stream disconnect to invalidate cache");

    let provider = FlagdProvider::new(FlagdOptions {
        host: "localhost".to_string(),
        port: new_port,
        target_uri: None,
        resolver_type: ResolverType::Rpc,
        cache_settings: Some(CacheSettings {
            cache_type: CacheType::Lru,
            max_size: 100,
            ttl: Some(Duration::from_secs(3)),
        }),
        ..Default::default()
    })
    .await
    .unwrap();

    tokio::time::sleep(Duration::from_secs(4)).await;

    let new_result = provider
        .resolve_bool_value("bool-flag", &context)
        .await
        .unwrap();
    assert_eq!(new_result.value, false);
}

#[test(tokio::test)]
async fn test_rpc_provider_with_lru_cache() {
    let flagd = Flagd::new()
        .with_config(FLAGD_CONFIG)
        .start()
        .await
        .unwrap();
    let port = flagd.get_host_port_ipv4(FLAGD_PORT).await.unwrap();

    let provider = FlagdProvider::new(FlagdOptions {
        host: "localhost".to_string(),
        port,
        target_uri: None,
        resolver_type: ResolverType::Rpc,
        cache_settings: Some(CacheSettings {
            cache_type: CacheType::Lru,
            max_size: 100,
            ttl: Some(Duration::from_secs(3)),
        }),
        ..Default::default()
    })
    .await
    .unwrap();

    verify_cache_behavior(&provider).await;
}

#[test(tokio::test)]
async fn test_rpc_provider_with_inmemory_cache() {
    let flagd = Flagd::new()
        .with_config(FLAGD_CONFIG)
        .start()
        .await
        .unwrap();
    let port = flagd.get_host_port_ipv4(FLAGD_PORT).await.unwrap();

    let provider = FlagdProvider::new(FlagdOptions {
        host: "localhost".to_string(),
        port,
        resolver_type: ResolverType::Rpc,
        cache_settings: Some(CacheSettings {
            cache_type: CacheType::InMemory,
            max_size: 100,
            ttl: Some(Duration::from_secs(3)),
        }),
        ..Default::default()
    })
    .await
    .unwrap();

    verify_cache_behavior(&provider).await;
}

#[test(tokio::test)]
async fn test_rpc_cache_ignores_targeting_match_results() {
    let flagd = Flagd::new()
        .with_config(CACHE_POLICY_CONFIG)
        .start()
        .await
        .unwrap();
    let port = flagd.get_host_port_ipv4(FLAGD_PORT).await.unwrap();

    let provider = FlagdProvider::new(FlagdOptions {
        host: "localhost".to_string(),
        port,
        resolver_type: ResolverType::Rpc,
        cache_settings: Some(CacheSettings {
            cache_type: CacheType::Lru,
            max_size: 100,
            ttl: Some(Duration::from_secs(3)),
        }),
        ..Default::default()
    })
    .await
    .unwrap();

    let context = EvaluationContext::default().with_custom_field("segment", "internal");

    let first_result = provider
        .resolve_string_value("targeted-string", &context)
        .await
        .unwrap();
    assert_eq!(first_result.value, "INTERNAL");
    assert_targeting_match(first_result.reason.as_ref());

    let second_result = provider
        .resolve_string_value("targeted-string", &context)
        .await
        .unwrap();
    assert_eq!(second_result.value, "INTERNAL");
    assert_targeting_match(second_result.reason.as_ref());
}

#[test(tokio::test)]
async fn test_in_process_provider_with_lru_cache() {
    let flagd = Flagd::new()
        .with_config(FLAGD_CONFIG)
        .start()
        .await
        .unwrap();
    let port = flagd.get_host_port_ipv4(FLAGD_SYNC_PORT).await.unwrap();

    let provider = FlagdProvider::new(FlagdOptions {
        host: "localhost".to_string(),
        port,
        resolver_type: ResolverType::InProcess,
        cache_settings: Some(CacheSettings {
            cache_type: CacheType::Lru,
            max_size: 100,
            ttl: Some(Duration::from_secs(3)),
        }),
        ..Default::default()
    })
    .await
    .unwrap();

    verify_cache_behavior(&provider).await;
}

#[test(tokio::test)]
async fn test_in_process_provider_with_inmemory_cache() {
    // tracing_subscriber::fmt::init();
    let flagd = Flagd::new()
        .with_config(FLAGD_CONFIG)
        .start()
        .await
        .unwrap();
    let port = flagd.get_host_port_ipv4(FLAGD_SYNC_PORT).await.unwrap();

    let provider = FlagdProvider::new(FlagdOptions {
        host: "localhost".to_string(),
        port,
        resolver_type: ResolverType::InProcess,
        cache_settings: Some(CacheSettings {
            cache_type: CacheType::InMemory,
            max_size: 100,
            ttl: Some(Duration::from_secs(3)),
        }),
        ..Default::default()
    })
    .await
    .unwrap();

    verify_cache_behavior(&provider).await;
}

#[test(tokio::test)]
async fn test_rest_provider_with_lru_cache() {
    let flagd = Flagd::new()
        .with_config(FLAGD_CONFIG)
        .start()
        .await
        .unwrap();
    let port = flagd.get_host_port_ipv4(FLAGD_OFREP_PORT).await.unwrap();

    let provider = FlagdProvider::new(FlagdOptions {
        host: "localhost".to_string(),
        port,
        resolver_type: ResolverType::Rest,
        cache_settings: Some(CacheSettings {
            cache_type: CacheType::Lru,
            max_size: 100,
            ttl: Some(Duration::from_secs(3)),
        }),
        ..Default::default()
    })
    .await
    .unwrap();

    verify_cache_behavior(&provider).await;
}

#[test(tokio::test)]
async fn test_rest_provider_with_inmemory_cache() {
    let flagd = Flagd::new()
        .with_config(FLAGD_CONFIG)
        .start()
        .await
        .unwrap();
    let port = flagd.get_host_port_ipv4(FLAGD_OFREP_PORT).await.unwrap();

    let provider = FlagdProvider::new(FlagdOptions {
        host: "localhost".to_string(),
        port,
        resolver_type: ResolverType::Rest,
        cache_settings: Some(CacheSettings {
            cache_type: CacheType::InMemory,
            max_size: 100,
            ttl: Some(Duration::from_secs(3)),
        }),
        ..Default::default()
    })
    .await
    .unwrap();

    verify_cache_behavior(&provider).await;
}

async fn verify_cache_behavior(provider: &FlagdProvider) {
    let context = EvaluationContext::default();

    let bool_result = provider
        .resolve_bool_value("bool-flag", &context)
        .await
        .unwrap();
    assert_eq!(bool_result.value, true);

    let string_result = provider
        .resolve_string_value("string-flag", &context)
        .await
        .unwrap();
    assert_eq!(string_result.value, "hello");

    let int_result = provider
        .resolve_int_value("int-flag", &context)
        .await
        .unwrap();
    assert_eq!(int_result.value, 42);

    let float_result = provider
        .resolve_float_value("float-flag", &context)
        .await
        .unwrap();
    assert_eq!(float_result.value, 3.14);

    let struct_result = provider
        .resolve_struct_value("struct-flag", &context)
        .await
        .unwrap();
    assert_eq!(
        struct_result.value.fields["key"],
        Value::String("value".to_string())
    );

    let other_context = EvaluationContext::default().with_targeting_key("other-user");

    let cached_bool = provider
        .resolve_bool_value("bool-flag", &other_context)
        .await
        .unwrap();
    assert!(cached_bool.value);
    assert_eq!(cached_bool.reason, Some(EvaluationReason::Cached));
    assert_eq!(cached_bool.variant, bool_result.variant);
    assert_eq!(cached_bool.flag_metadata, bool_result.flag_metadata);

    let cached_string = provider
        .resolve_string_value("string-flag", &other_context)
        .await
        .unwrap();
    assert_eq!(cached_string.value, "hello");
    assert_eq!(cached_string.reason, Some(EvaluationReason::Cached));
    assert_eq!(cached_string.variant, string_result.variant);
    assert_eq!(cached_string.flag_metadata, string_result.flag_metadata);

    let cached_int = provider
        .resolve_int_value("int-flag", &other_context)
        .await
        .unwrap();
    assert_eq!(cached_int.value, 42);
    assert_eq!(cached_int.reason, Some(EvaluationReason::Cached));
    assert_eq!(cached_int.variant, int_result.variant);
    assert_eq!(cached_int.flag_metadata, int_result.flag_metadata);

    let cached_float = provider
        .resolve_float_value("float-flag", &other_context)
        .await
        .unwrap();
    assert!((cached_float.value - float_result.value).abs() < f64::EPSILON);
    assert_eq!(cached_float.reason, Some(EvaluationReason::Cached));
    assert_eq!(cached_float.variant, float_result.variant);
    assert_eq!(cached_float.flag_metadata, float_result.flag_metadata);

    let cached_struct = provider
        .resolve_struct_value("struct-flag", &other_context)
        .await
        .unwrap();
    assert_eq!(cached_struct.value, struct_result.value);
    assert_eq!(cached_struct.reason, Some(EvaluationReason::Cached));
    assert_eq!(cached_struct.variant, struct_result.variant);
    assert_eq!(cached_struct.flag_metadata, struct_result.flag_metadata);

    tokio::time::sleep(Duration::from_secs(4)).await;

    let expired_bool = provider
        .resolve_bool_value("bool-flag", &context)
        .await
        .unwrap();
    assert!(expired_bool.value);
    assert_ne!(expired_bool.reason, Some(EvaluationReason::Cached));
}

fn assert_targeting_match(reason: Option<&EvaluationReason>) {
    match reason {
        Some(EvaluationReason::TargetingMatch) => {}
        Some(EvaluationReason::Other(reason)) if reason.eq_ignore_ascii_case("TARGETING_MATCH") => {
        }
        other => panic!("expected TARGETING_MATCH reason, got {other:?}"),
    }
}
