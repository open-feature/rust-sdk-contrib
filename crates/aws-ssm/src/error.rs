use open_feature::{EvaluationError, EvaluationErrorCode};
use thiserror::Error;

/// Errors produced by the AWS SSM provider.
///
/// Parameter values are never included in error messages.
#[derive(Debug, Clone, PartialEq, Error)]
#[non_exhaustive]
pub enum AwsSsmError {
    /// The parameter (or the requested version / label) does not exist.
    #[error("parameter `{name}` not found")]
    NotFound { name: String },

    /// The parameter value could not be parsed into the requested type.
    #[error("parameter `{name}` could not be parsed as {expected}: {reason}")]
    Parse {
        name: String,
        expected: &'static str,
        reason: String,
    },

    /// The parameter is valid JSON but not a JSON object, so it cannot be a struct flag.
    #[error("parameter `{name}` is valid JSON but not a JSON object")]
    TypeMismatch { name: String },

    /// The request to SSM failed (credentials, IAM, KMS, throttling, network, etc.).
    #[error("AWS SSM request for parameter `{name}` failed: {message}")]
    Api {
        name: String,
        /// AWS error code (e.g. `AccessDeniedException`), if available.
        code: Option<String>,
        message: String,
    },

    /// The startup check run by [`AwsSsmProvider::new`](crate::AwsSsmProvider::new) failed.
    #[error("startup check failed: {source}")]
    StartupCheck {
        #[source]
        source: Box<AwsSsmError>,
    },
}

impl From<AwsSsmError> for EvaluationError {
    fn from(error: AwsSsmError) -> Self {
        let code = match &error {
            AwsSsmError::NotFound { .. } => EvaluationErrorCode::FlagNotFound,
            AwsSsmError::Parse { .. } => EvaluationErrorCode::ParseError,
            AwsSsmError::TypeMismatch { .. } => EvaluationErrorCode::TypeMismatch,
            AwsSsmError::Api { code, .. } => EvaluationErrorCode::General(
                code.clone()
                    .unwrap_or_else(|| "AWS SSM request failed".to_owned()),
            ),
            AwsSsmError::StartupCheck { .. } => EvaluationErrorCode::ProviderNotReady,
        };

        EvaluationError {
            code,
            message: Some(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_to_evaluation_error_codes() {
        let cases = [
            (
                AwsSsmError::NotFound { name: "a".into() },
                EvaluationErrorCode::FlagNotFound,
            ),
            (
                AwsSsmError::Parse {
                    name: "a".into(),
                    expected: "bool",
                    reason: "nope".into(),
                },
                EvaluationErrorCode::ParseError,
            ),
            (
                AwsSsmError::TypeMismatch { name: "a".into() },
                EvaluationErrorCode::TypeMismatch,
            ),
            (
                AwsSsmError::Api {
                    name: "a".into(),
                    code: Some("ThrottlingException".into()),
                    message: "slow down".into(),
                },
                EvaluationErrorCode::General("ThrottlingException".into()),
            ),
            (
                AwsSsmError::Api {
                    name: "a".into(),
                    code: None,
                    message: "dispatch failure".into(),
                },
                EvaluationErrorCode::General("AWS SSM request failed".into()),
            ),
            (
                AwsSsmError::StartupCheck {
                    source: Box::new(AwsSsmError::Api {
                        name: "probe".into(),
                        code: Some("AccessDeniedException".into()),
                        message: "denied".into(),
                    }),
                },
                EvaluationErrorCode::ProviderNotReady,
            ),
        ];

        for (error, expected) in cases {
            let message = error.to_string();
            let evaluation_error = EvaluationError::from(error);
            assert_eq!(evaluation_error.code, expected);
            assert_eq!(evaluation_error.message, Some(message));
        }
    }
}
