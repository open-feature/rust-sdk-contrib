//! Behaviour tests against a real `aws_sdk_ssm::Client` backed by `aws-smithy-mocks`.

use std::time::Duration;

use aws_sdk_ssm::Client;
use aws_sdk_ssm::error::ErrorMetadata;
use aws_sdk_ssm::operation::get_parameter::{GetParameterError, GetParameterOutput};
use aws_sdk_ssm::primitives::DateTime;
use aws_sdk_ssm::types::error::{ParameterNotFound, ParameterVersionNotFound};
use aws_sdk_ssm::types::{Parameter, ParameterType};
use aws_smithy_mocks::{Rule, RuleMode, mock, mock_client};
use open_feature::provider::FeatureProvider;
use open_feature::{
    EvaluationContext, EvaluationErrorCode, EvaluationReason, FlagMetadataValue, Value,
};
use open_feature_aws_ssm::{
    AwsSsmError, AwsSsmOptions, AwsSsmProvider, METADATA_ARN, METADATA_LAST_MODIFIED,
    METADATA_TYPE, METADATA_VERSION,
};

fn output(name: &str, value: &str) -> GetParameterOutput {
    GetParameterOutput::builder()
        .parameter(
            Parameter::builder()
                .name(name)
                .value(value)
                .r#type(ParameterType::String)
                .version(3)
                .arn(format!(
                    "arn:aws:ssm:eu-west-1:123456789012:parameter{name}"
                ))
                .last_modified_date(DateTime::from_secs(1_700_000_000))
                .build(),
        )
        .build()
}

/// A rule returning `value` for exactly the parameter `name`.
fn param(name: &'static str, value: &'static str) -> Rule {
    mock!(Client::get_parameter)
        .match_requests(move |req| req.name() == Some(name))
        .then_output(move || output(name, value))
}

fn not_found(name: &'static str) -> Rule {
    mock!(Client::get_parameter)
        .match_requests(move |req| req.name() == Some(name))
        .then_error(|| GetParameterError::ParameterNotFound(ParameterNotFound::builder().build()))
}

fn access_denied() -> GetParameterError {
    GetParameterError::generic(
        ErrorMetadata::builder()
            .code("AccessDeniedException")
            .message("not authorized to perform ssm:GetParameter")
            .build(),
    )
}

fn client(rules: &[&Rule]) -> Client {
    mock_client!(aws_sdk_ssm, RuleMode::MatchAny, rules)
}

/// Provider without the startup check, so tests only see their own calls.
async fn provider(rules: &[&Rule], options: AwsSsmOptions) -> AwsSsmProvider {
    AwsSsmProvider::new(client(rules), options.with_startup_check(false))
        .await
        .expect("provider should build")
}

fn ctx() -> EvaluationContext {
    EvaluationContext::default()
}

#[tokio::test]
async fn resolves_every_type() {
    let rules = [
        param("bool", "true"),
        param("int", "-42"),
        param("float", "3.5"),
        param("string", "hello"),
        param("struct", r#"{"enabled": true, "limit": 10, "tags": ["a"]}"#),
    ];
    let p = provider(&rules.iter().collect::<Vec<_>>(), AwsSsmOptions::new()).await;

    assert!(p.resolve_bool_value("bool", &ctx()).await.unwrap().value);
    assert_eq!(p.resolve_int_value("int", &ctx()).await.unwrap().value, -42);
    assert_eq!(
        p.resolve_float_value("float", &ctx()).await.unwrap().value,
        3.5
    );
    assert_eq!(
        p.resolve_string_value("string", &ctx())
            .await
            .unwrap()
            .value,
        "hello"
    );

    let s = p
        .resolve_struct_value("struct", &ctx())
        .await
        .unwrap()
        .value;
    assert_eq!(s.fields.get("enabled"), Some(&Value::Bool(true)));
    assert_eq!(s.fields.get("limit"), Some(&Value::Int(10)));
    assert_eq!(
        s.fields.get("tags"),
        Some(&Value::Array(vec![Value::String("a".into())]))
    );
}

#[tokio::test]
async fn reports_static_reason_and_ssm_metadata() {
    let rule = param("/flags/a", "on");
    let p = provider(&[&rule], AwsSsmOptions::new()).await;

    let details = p.resolve_string_value("/flags/a", &ctx()).await.unwrap();
    assert_eq!(details.reason, Some(EvaluationReason::Static));

    let metadata = details.flag_metadata.unwrap().values;
    assert_eq!(
        metadata.get(METADATA_VERSION),
        Some(&FlagMetadataValue::Int(3))
    );
    assert_eq!(
        metadata.get(METADATA_TYPE),
        Some(&FlagMetadataValue::String("String".into()))
    );
    assert_eq!(
        metadata.get(METADATA_LAST_MODIFIED),
        Some(&FlagMetadataValue::String("2023-11-14T22:13:20Z".into()))
    );
    assert_eq!(
        metadata.get(METADATA_ARN),
        Some(&FlagMetadataValue::String(
            "arn:aws:ssm:eu-west-1:123456789012:parameter/flags/a".into()
        ))
    );
}

#[tokio::test]
async fn joins_prefix_and_flag_key() {
    let rule = param("/app/prod/new-checkout", "true");
    let rules = [&rule];

    for prefix in ["/app/prod", "/app/prod/", "app/prod", "app/prod/"] {
        let p = provider(&rules, AwsSsmOptions::new().with_prefix(prefix)).await;
        for key in ["new-checkout", "/new-checkout"] {
            assert!(
                p.resolve_bool_value(key, &ctx()).await.unwrap().value,
                "prefix {prefix:?} + key {key:?}"
            );
        }
    }

    let bare = param("my-flag", "true");
    let p = provider(&[&bare], AwsSsmOptions::new().with_prefix("")).await;
    assert!(p.resolve_bool_value("my-flag", &ctx()).await.unwrap().value);

    let root = param("/my-flag", "true");
    let p = provider(&[&root], AwsSsmOptions::new().with_prefix("/")).await;
    assert!(p.resolve_bool_value("my-flag", &ctx()).await.unwrap().value);
}

#[tokio::test]
async fn passes_version_selectors_through() {
    let rule = param("/app/flag:2", "old");
    let p = provider(&[&rule], AwsSsmOptions::new().with_prefix("/app")).await;
    assert_eq!(
        p.resolve_string_value("flag:2", &ctx())
            .await
            .unwrap()
            .value,
        "old"
    );
}

#[tokio::test]
async fn sends_with_decryption_option() {
    for enabled in [false, true] {
        let rule = mock!(Client::get_parameter)
            .match_requests(move |req| req.with_decryption() == Some(enabled))
            .then_output(|| output("secret", "plain"));
        let p = provider(&[&rule], AwsSsmOptions::new().with_decryption(enabled)).await;
        p.resolve_string_value("secret", &ctx()).await.unwrap();
        assert_eq!(rule.num_calls(), 1, "with_decryption({enabled})");
    }
}

#[tokio::test]
async fn missing_parameter_is_flag_not_found() {
    let missing = not_found("missing");
    let version = mock!(Client::get_parameter)
        .match_requests(|req| req.name() == Some("flag:9"))
        .then_error(|| {
            GetParameterError::ParameterVersionNotFound(ParameterVersionNotFound::builder().build())
        });
    let p = provider(&[&missing, &version], AwsSsmOptions::new()).await;

    for key in ["missing", "flag:9"] {
        let err = p.resolve_bool_value(key, &ctx()).await.unwrap_err();
        assert_eq!(err.code, EvaluationErrorCode::FlagNotFound, "{key}");
    }
}

#[tokio::test]
async fn unparseable_values_are_parse_errors() {
    let rules = [
        param("bool", "yes"),
        param("int", "1.5"),
        param("float", "abc"),
        param("json", "{"),
    ];
    let p = provider(&rules.iter().collect::<Vec<_>>(), AwsSsmOptions::new()).await;

    let errors = [
        p.resolve_bool_value("bool", &ctx()).await.unwrap_err(),
        p.resolve_int_value("int", &ctx()).await.unwrap_err(),
        p.resolve_float_value("float", &ctx()).await.unwrap_err(),
        p.resolve_struct_value("json", &ctx()).await.unwrap_err(),
    ];
    for err in errors {
        assert_eq!(err.code, EvaluationErrorCode::ParseError, "{err:?}");
    }
}

#[tokio::test]
async fn non_object_json_is_type_mismatch() {
    let rule = param("list", "[1, 2, 3]");
    let p = provider(&[&rule], AwsSsmOptions::new()).await;
    let err = p.resolve_struct_value("list", &ctx()).await.unwrap_err();
    assert_eq!(err.code, EvaluationErrorCode::TypeMismatch);
}

#[tokio::test]
async fn aws_errors_are_general_with_code() {
    let rule = mock!(Client::get_parameter).then_error(access_denied);
    let p = provider(&[&rule], AwsSsmOptions::new()).await;

    let err = p.resolve_bool_value("flag", &ctx()).await.unwrap_err();
    assert_eq!(
        err.code,
        EvaluationErrorCode::General("AccessDeniedException".into())
    );
    assert!(err.message.unwrap().contains("not authorized"));
}

#[tokio::test(start_paused = true)]
async fn cache_serves_hits_until_ttl_expires() {
    let rule = param("flag", "true");
    let p = provider(
        &[&rule],
        AwsSsmOptions::new().with_cache_ttl(Duration::from_secs(30)),
    )
    .await;

    let first = p.resolve_bool_value("flag", &ctx()).await.unwrap();
    assert_eq!(first.reason, Some(EvaluationReason::Static));

    let second = p.resolve_bool_value("flag", &ctx()).await.unwrap();
    assert_eq!(second.reason, Some(EvaluationReason::Cached));
    assert!(second.flag_metadata.is_some());
    assert_eq!(rule.num_calls(), 1);

    tokio::time::advance(Duration::from_secs(31)).await;
    let third = p.resolve_bool_value("flag", &ctx()).await.unwrap();
    assert_eq!(third.reason, Some(EvaluationReason::Static));
    assert_eq!(rule.num_calls(), 2);
}

#[tokio::test(start_paused = true)]
async fn cache_is_shared_across_types() {
    let rule = param("flag", "1");
    let p = provider(
        &[&rule],
        AwsSsmOptions::new().with_cache_ttl(Duration::from_secs(30)),
    )
    .await;

    assert_eq!(p.resolve_int_value("flag", &ctx()).await.unwrap().value, 1);
    assert_eq!(
        p.resolve_string_value("flag", &ctx()).await.unwrap().value,
        "1"
    );
    assert_eq!(rule.num_calls(), 1);
}

#[tokio::test(start_paused = true)]
async fn cache_stores_not_found() {
    let rule = not_found("missing");
    let p = provider(
        &[&rule],
        AwsSsmOptions::new().with_cache_ttl(Duration::from_secs(30)),
    )
    .await;

    for _ in 0..3 {
        let err = p.resolve_bool_value("missing", &ctx()).await.unwrap_err();
        assert_eq!(err.code, EvaluationErrorCode::FlagNotFound);
    }
    assert_eq!(rule.num_calls(), 1);
}

#[tokio::test(start_paused = true)]
async fn cache_does_not_store_errors() {
    let rule = mock!(Client::get_parameter).then_error(access_denied);
    let p = provider(
        &[&rule],
        AwsSsmOptions::new().with_cache_ttl(Duration::from_secs(30)),
    )
    .await;

    for _ in 0..2 {
        assert!(p.resolve_bool_value("flag", &ctx()).await.is_err());
    }
    assert_eq!(rule.num_calls(), 2);
}

#[tokio::test(start_paused = true)]
async fn expired_entry_with_failed_refresh_returns_error() {
    let rule = mock!(Client::get_parameter)
        .sequence()
        .output(|| output("flag", "true"))
        .error(access_denied)
        .build();
    let p = provider(
        &[&rule],
        AwsSsmOptions::new().with_cache_ttl(Duration::from_secs(30)),
    )
    .await;

    assert!(p.resolve_bool_value("flag", &ctx()).await.unwrap().value);
    tokio::time::advance(Duration::from_secs(31)).await;

    let err = p.resolve_bool_value("flag", &ctx()).await.unwrap_err();
    assert_eq!(
        err.code,
        EvaluationErrorCode::General("AccessDeniedException".into())
    );
}

#[tokio::test]
async fn zero_ttl_disables_cache() {
    let rule = param("flag", "true");
    let p = provider(
        &[&rule],
        AwsSsmOptions::new().with_cache_ttl(Duration::ZERO),
    )
    .await;

    for _ in 0..2 {
        let details = p.resolve_bool_value("flag", &ctx()).await.unwrap();
        assert_eq!(details.reason, Some(EvaluationReason::Static));
    }
    assert_eq!(rule.num_calls(), 2);
}

#[tokio::test]
async fn startup_check_accepts_missing_probe() {
    let rule = not_found("/app/__openfeature_probe__");
    let result =
        AwsSsmProvider::new(client(&[&rule]), AwsSsmOptions::new().with_prefix("/app")).await;
    assert!(result.is_ok());
    assert_eq!(rule.num_calls(), 1);
}

#[tokio::test]
async fn startup_check_accepts_existing_custom_probe() {
    let rule = param("/app/health", "ok");
    let options = AwsSsmOptions::new()
        .with_prefix("/app")
        .with_probe_parameter("health");
    assert!(AwsSsmProvider::new(client(&[&rule]), options).await.is_ok());
    assert_eq!(rule.num_calls(), 1);
}

#[tokio::test]
async fn startup_check_fails_on_access_denied() {
    let rule = mock!(Client::get_parameter).then_error(access_denied);
    let err = AwsSsmProvider::new(client(&[&rule]), AwsSsmOptions::new())
        .await
        .unwrap_err();

    match err {
        AwsSsmError::StartupCheck { source } => match *source {
            AwsSsmError::Api { name, code, .. } => {
                assert_eq!(name, "__openfeature_probe__");
                assert_eq!(code.as_deref(), Some("AccessDeniedException"));
            }
            other => panic!("unexpected source: {other:?}"),
        },
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn startup_check_can_be_disabled() {
    let rule = mock!(Client::get_parameter).then_error(access_denied);
    let result = AwsSsmProvider::new(
        client(&[&rule]),
        AwsSsmOptions::new().with_startup_check(false),
    )
    .await;
    assert!(result.is_ok());
    assert_eq!(rule.num_calls(), 0);
}

#[tokio::test]
async fn startup_check_does_not_populate_cache() {
    let rule = param("__openfeature_probe__", "x");
    let p = AwsSsmProvider::new(
        client(&[&rule]),
        AwsSsmOptions::new().with_cache_ttl(Duration::from_secs(30)),
    )
    .await
    .unwrap();

    let details = p
        .resolve_string_value("__openfeature_probe__", &ctx())
        .await
        .unwrap();
    assert_eq!(details.reason, Some(EvaluationReason::Static));
    assert_eq!(rule.num_calls(), 2);
}

#[tokio::test]
async fn metadata_name() {
    let p = provider(&[], AwsSsmOptions::new()).await;
    assert_eq!(p.metadata().name, "AWS SSM Provider");
}
