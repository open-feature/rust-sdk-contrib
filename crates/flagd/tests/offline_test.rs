use std::fs::File;
use std::time::Duration;

use common::FLAGD_CONFIG;
use open_feature::provider::FeatureProvider;
use open_feature::{EvaluationContext, Value};
use open_feature_flagd::{FlagdOptions, FlagdProvider, ResolverType};
use std::io::Write;
use tempfile::NamedTempFile;
use test_log::test;

mod common;

#[test(tokio::test)]
async fn test_in_process_file_sync() {
    // Create temporary config file
    let mut temp_file = NamedTempFile::new().unwrap();
    write!(temp_file, "{}", FLAGD_CONFIG).unwrap();
    let file_path = temp_file.path().to_str().unwrap().to_string();

    let provider = FlagdProvider::new(FlagdOptions {
        source_configuration: Some(file_path.clone()),
        resolver_type: ResolverType::File,
        cache_settings: None,
        ..Default::default()
    })
    .await
    .unwrap();

    let context = EvaluationContext::default();

    // Test initial state
    let bool_result = provider
        .resolve_bool_value("bool-flag", &context)
        .await
        .unwrap();
    assert_eq!(bool_result.value, true);

    // Test file update
    let updated_config =
        FLAGD_CONFIG.replace("\"defaultVariant\": \"on\"", "\"defaultVariant\": \"off\"");
    let mut file = File::create(&file_path).unwrap();
    write!(file, "{}", updated_config).unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;

    let updated_result = provider
        .resolve_bool_value("bool-flag", &context)
        .await
        .unwrap();
    assert_eq!(updated_result.value, false);
}

#[test(tokio::test)]
async fn test_file_connector_error_handling() {
    // Test with non-existent file
    let provider = FlagdProvider::new(FlagdOptions {
        source_configuration: Some("/nonexistent/path".to_string()),
        resolver_type: ResolverType::File,
        ..Default::default()
    })
    .await;

    assert!(provider.is_err());

    // Test with invalid JSON
    let mut temp_file = NamedTempFile::new().unwrap();
    write!(temp_file, "invalid json").unwrap();

    let provider = FlagdProvider::new(FlagdOptions {
        source_configuration: Some(temp_file.path().to_str().unwrap().to_string()),
        resolver_type: ResolverType::File,
        ..Default::default()
    })
    .await;

    assert!(provider.is_err());
}

#[test(tokio::test)]
async fn test_file_connector_file_deletion() {
    let mut temp_file = NamedTempFile::new().unwrap();
    write!(temp_file, "{}", FLAGD_CONFIG).unwrap();
    let file_path = temp_file.path().to_str().unwrap().to_string();

    let provider = FlagdProvider::new(FlagdOptions {
        source_configuration: Some(file_path.clone()),
        resolver_type: ResolverType::File,
        cache_settings: None,
        ..Default::default()
    })
    .await
    .unwrap();

    // Verify initial flag state
    let context = EvaluationContext::default();
    let initial_result = provider
        .resolve_bool_value("bool-flag", &context)
        .await
        .unwrap();
    assert_eq!(initial_result.value, true);

    // Delete file and wait for error to be logged
    // Error is visible if tracing_subscriber::fmt::init() is called before the provider is created
    drop(temp_file);
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Verify provider still returns last known values
    let cached_result = provider
        .resolve_bool_value("bool-flag", &context)
        .await
        .unwrap();
    assert_eq!(cached_result.value, true);
}

#[test(tokio::test)]
async fn test_file_resolver_all_types() {
    let mut temp_file = NamedTempFile::new().unwrap();
    write!(temp_file, "{}", FLAGD_CONFIG).unwrap();
    let file_path = temp_file.path().to_str().unwrap().to_string();

    let provider = FlagdProvider::new(FlagdOptions {
        source_configuration: Some(file_path),
        resolver_type: ResolverType::File,
        ..Default::default()
    })
    .await
    .unwrap();

    let context = EvaluationContext::default().with_targeting_key("test-user");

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
    assert!(struct_result.value.fields.contains_key("key"));
    assert_eq!(
        struct_result.value.fields["key"],
        Value::String("value".to_string())
    );
}

#[test(tokio::test)]
async fn test_file_resolver_requires_source_configuration() {
    // Test that File resolver without source_configuration returns proper error
    let result = FlagdProvider::new(FlagdOptions {
        resolver_type: ResolverType::File,
        source_configuration: None, // Missing required configuration
        ..Default::default()
    })
    .await;

    assert!(
        result.is_err(),
        "Expected error when source_configuration is missing"
    );

    let err = result.unwrap_err();
    let err_msg = format!("{}", err);
    assert!(
        err_msg.contains("source_configuration")
            || err_msg.contains("FLAGD_OFFLINE_FLAG_SOURCE_PATH"),
        "Error message should mention source_configuration or FLAGD_OFFLINE_FLAG_SOURCE_PATH, got: {}",
        err_msg
    );
}

#[test(tokio::test)]
async fn test_file_resolver_caching_static_preserves_details() {
    use open_feature::EvaluationReason;
    use open_feature_flagd::{CacheSettings, CacheType};

    let config = r#"{
        "$schema": "https://flagd.dev/schema/v0/flags.json",
        "metadata": {
            "scope": "file-test"
        },
        "flags": {
            "bool-flag": {
                "state": "ENABLED",
                "variants": { "on": true, "off": false },
                "defaultVariant": "on"
            },
            "string-flag": {
                "state": "ENABLED",
                "variants": { "greeting": "hello" },
                "defaultVariant": "greeting"
            },
            "int-flag": {
                "state": "ENABLED",
                "variants": { "answer": 42 },
                "defaultVariant": "answer"
            },
            "float-flag": {
                "state": "ENABLED",
                "variants": { "pi": 3.14 },
                "defaultVariant": "pi"
            },
            "struct-flag": {
                "state": "ENABLED",
                "variants": { "obj": { "key": "value" } },
                "defaultVariant": "obj"
            },
            "targeted-flag": {
                "state": "ENABLED",
                "variants": { "internal": "INTERNAL", "external": "EXTERNAL" },
                "defaultVariant": "external",
                "targeting": {
                    "if": [
                        { "==": [{ "var": "segment" }, "internal"] },
                        "internal",
                        null
                    ]
                }
            }
        }
    }"#;

    let mut temp_file = NamedTempFile::new().unwrap();
    write!(temp_file, "{}", config).unwrap();
    let file_path = temp_file.path().to_str().unwrap().to_string();

    let provider = FlagdProvider::new(FlagdOptions {
        source_configuration: Some(file_path),
        resolver_type: ResolverType::File,
        cache_settings: Some(CacheSettings {
            cache_type: CacheType::Lru,
            max_size: 100,
            ttl: Some(Duration::from_secs(60)),
        }),
        ..Default::default()
    })
    .await
    .unwrap();

    let ctx1 = EvaluationContext::default().with_targeting_key("user-1");
    let ctx2 = EvaluationContext::default().with_targeting_key("user-2");

    // First call populates cache; second call with DIFFERENT context must still hit cache
    // because STATIC flags are keyed only by flag_key.
    let s1 = provider
        .resolve_string_value("string-flag", &ctx1)
        .await
        .unwrap();
    assert_eq!(s1.value, "hello");
    assert_eq!(s1.reason, Some(EvaluationReason::Static));
    assert_eq!(s1.variant.as_deref(), Some("greeting"));
    assert_eq!(
        s1.flag_metadata
            .as_ref()
            .and_then(|m| m.values.get("scope")),
        Some(&open_feature::FlagMetadataValue::String(
            "file-test".to_string()
        ))
    );

    let s2 = provider
        .resolve_string_value("string-flag", &ctx2)
        .await
        .unwrap();
    assert_eq!(s2.value, "hello");
    assert_eq!(s2.reason, Some(EvaluationReason::Cached));
    assert_eq!(s2.variant.as_deref(), Some("greeting"));
    assert_eq!(s2.flag_metadata, s1.flag_metadata);

    let b1 = provider
        .resolve_bool_value("bool-flag", &ctx1)
        .await
        .unwrap();
    let b2 = provider
        .resolve_bool_value("bool-flag", &ctx2)
        .await
        .unwrap();
    assert!(b2.value);
    assert_eq!(b2.reason, Some(EvaluationReason::Cached));
    assert_eq!(b2.variant, b1.variant);
    assert_eq!(b2.flag_metadata, b1.flag_metadata);

    // Type mismatch on a cached key falls through to TypeMismatch without corrupting cache
    let mismatch = provider.resolve_string_value("bool-flag", &ctx1).await;
    assert!(mismatch.is_err());
    assert_eq!(
        mismatch.unwrap_err().code,
        open_feature::EvaluationErrorCode::TypeMismatch
    );
    let b3 = provider
        .resolve_bool_value("bool-flag", &ctx1)
        .await
        .unwrap();
    assert_eq!(b3.reason, Some(EvaluationReason::Cached));

    let i1 = provider.resolve_int_value("int-flag", &ctx1).await.unwrap();
    let i2 = provider.resolve_int_value("int-flag", &ctx2).await.unwrap();
    assert_eq!(i2.value, 42);
    assert_eq!(i2.reason, Some(EvaluationReason::Cached));
    assert_eq!(i2.variant, i1.variant);
    assert_eq!(i2.flag_metadata, i1.flag_metadata);

    let f1 = provider
        .resolve_float_value("float-flag", &ctx1)
        .await
        .unwrap();
    let f2 = provider
        .resolve_float_value("float-flag", &ctx2)
        .await
        .unwrap();
    assert!((f2.value - f1.value).abs() < f64::EPSILON);
    assert_eq!(f2.reason, Some(EvaluationReason::Cached));
    assert_eq!(f2.variant, f1.variant);
    assert_eq!(f2.flag_metadata, f1.flag_metadata);

    let obj1 = provider
        .resolve_struct_value("struct-flag", &ctx1)
        .await
        .unwrap();
    let obj2 = provider
        .resolve_struct_value("struct-flag", &ctx2)
        .await
        .unwrap();
    assert_eq!(obj2.value.fields["key"], Value::String("value".to_string()));
    assert_eq!(obj2.reason, Some(EvaluationReason::Cached));
    assert_eq!(obj2.variant, obj1.variant);
    assert_eq!(obj2.flag_metadata, obj1.flag_metadata);

    // Targeted flag (TARGETING_MATCH and DEFAULT) must never be cached
    let internal_ctx = EvaluationContext::default().with_custom_field("segment", "internal");
    let t1 = provider
        .resolve_string_value("targeted-flag", &internal_ctx)
        .await
        .unwrap();
    let t2 = provider
        .resolve_string_value("targeted-flag", &internal_ctx)
        .await
        .unwrap();
    assert_eq!(t1.value, "INTERNAL");
    assert_eq!(t1.reason, Some(EvaluationReason::TargetingMatch));
    assert_eq!(t2.value, "INTERNAL");
    assert_eq!(t2.reason, Some(EvaluationReason::TargetingMatch));

    let external_ctx = EvaluationContext::default().with_custom_field("segment", "external");
    let d1 = provider
        .resolve_string_value("targeted-flag", &external_ctx)
        .await
        .unwrap();
    let d2 = provider
        .resolve_string_value("targeted-flag", &external_ctx)
        .await
        .unwrap();
    assert_eq!(d1.value, "EXTERNAL");
    assert_eq!(d1.reason, Some(EvaluationReason::Default));
    assert_eq!(d2.value, "EXTERNAL");
    assert_eq!(d2.reason, Some(EvaluationReason::Default));
}

#[test(tokio::test)]
async fn test_file_resolver_invalidates_cache_on_file_update() {
    use open_feature::EvaluationReason;
    use open_feature_flagd::{CacheSettings, CacheType};

    let mut temp_file = NamedTempFile::new().unwrap();
    write!(temp_file, "{}", FLAGD_CONFIG).unwrap();
    let file_path = temp_file.path().to_str().unwrap().to_string();

    let provider = FlagdProvider::new(FlagdOptions {
        source_configuration: Some(file_path.clone()),
        resolver_type: ResolverType::File,
        cache_settings: Some(CacheSettings {
            cache_type: CacheType::Lru,
            max_size: 100,
            ttl: Some(Duration::from_secs(60)),
        }),
        ..Default::default()
    })
    .await
    .unwrap();

    let context = EvaluationContext::default();
    let first = provider
        .resolve_bool_value("bool-flag", &context)
        .await
        .unwrap();
    assert!(first.value);
    assert_eq!(first.reason, Some(EvaluationReason::Static));

    let cached = provider
        .resolve_bool_value("bool-flag", &context)
        .await
        .unwrap();
    assert!(cached.value);
    assert_eq!(cached.reason, Some(EvaluationReason::Cached));

    let updated_config =
        FLAGD_CONFIG.replace(r#""defaultVariant": "on""#, r#""defaultVariant": "off""#);
    let mut file = File::create(&file_path).unwrap();
    write!(file, "{}", updated_config).unwrap();

    let updated = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let res = provider
                .resolve_bool_value("bool-flag", &context)
                .await
                .unwrap();
            if !res.value && res.reason == Some(EvaluationReason::Static) {
                return res;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("timed out waiting for file update to invalidate cache");
    assert!(!updated.value);
    assert_eq!(updated.reason, Some(EvaluationReason::Static));
}
