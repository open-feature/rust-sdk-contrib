use std::io::Write;

use open_feature::provider::FeatureProvider;
use open_feature::{EvaluationContext, EvaluationErrorCode};
use open_feature_flagd::{FlagdOptions, FlagdProvider, ResolverType};
use tempfile::NamedTempFile;

// `defaultVariant` is optional and may be null per the flag definitions
// schema. A flag set that contains such a flag has to load, and the flags
// beside it have to keep resolving.
fn write_flag_set() -> NamedTempFile {
    let mut file = NamedTempFile::new().unwrap();
    write!(
        file,
        r#"{{
            "flags": {{
                "with-default": {{
                    "state": "ENABLED",
                    "variants": {{ "on": true, "off": false }},
                    "defaultVariant": "on"
                }},
                "omitted-default": {{
                    "state": "ENABLED",
                    "variants": {{ "small": 10, "big": 1000 }}
                }},
                "null-default": {{
                    "state": "ENABLED",
                    "variants": {{ "on": true, "off": false }},
                    "defaultVariant": null
                }}
            }}
        }}"#
    )
    .unwrap();
    file
}

async fn file_provider() -> (FlagdProvider, NamedTempFile) {
    let file = write_flag_set();
    let provider = FlagdProvider::new(FlagdOptions {
        resolver_type: ResolverType::File,
        source_configuration: Some(file.path().to_string_lossy().to_string()),
        ..Default::default()
    })
    .await
    .expect("a flag set with flags that declare no default variant must load");

    (provider, file)
}

#[test_log::test(tokio::test)]
async fn a_flag_without_a_default_variant_does_not_stop_the_flag_set_loading() {
    let (provider, _file) = file_provider().await;

    let resolved = provider
        .resolve_bool_value("with-default", &EvaluationContext::default())
        .await
        .unwrap();

    assert!(resolved.value);
}

#[test_log::test(tokio::test)]
async fn an_omitted_default_variant_defers_to_the_code_default() {
    let (provider, _file) = file_provider().await;

    let error = provider
        .resolve_int_value("omitted-default", &EvaluationContext::default())
        .await
        .expect_err("a flag with no default variant has no variant to resolve");

    assert_eq!(error.code, EvaluationErrorCode::FlagNotFound);
}

#[test_log::test(tokio::test)]
async fn a_null_default_variant_defers_to_the_code_default() {
    let (provider, _file) = file_provider().await;

    let error = provider
        .resolve_bool_value("null-default", &EvaluationContext::default())
        .await
        .expect_err("a flag with a null default variant has no variant to resolve");

    assert_eq!(error.code, EvaluationErrorCode::FlagNotFound);
}
