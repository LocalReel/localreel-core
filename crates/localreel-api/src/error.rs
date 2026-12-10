use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

use localreel_kernel::error::KernelError;

tokio::task_local! {
    /// Whether the current request may carry diagnostics in an error body.
    ///
    /// Set per request by [`crate::guard::detail_scope`]; absent means "no", so
    /// an error rendered outside a request (a test, a background task) never
    /// leaks detail by accident.
    static REVEAL_DETAIL: bool;
}

/// Run `future` with the request's detail visibility.
pub async fn with_reveal_detail<F>(reveal: bool, future: F) -> F::Output
where
    F: std::future::Future,
{
    REVEAL_DETAIL.scope(reveal, future).await
}

/// Whether the caller of the current response may see diagnostics.
pub fn reveal_detail() -> bool {
    REVEAL_DETAIL.try_with(|reveal| *reveal).unwrap_or(false)
}

/// `RUST_LOG` at debug/trace means somebody is troubleshooting on this machine.
pub fn debug_logging_enabled() -> bool {
    std::env::var("RUST_LOG")
        .map(|value| {
            let value = value.to_ascii_lowercase();
            value.contains("debug") || value.contains("trace")
        })
        .unwrap_or(false)
}

/// HTTP-facing error with a stable JSON envelope:
/// `{"error":{"code":"...","message":"...","detail":"..."}}`.
///
/// `message` is always safe to show; `detail` carries internal diagnostics (an
/// ffmpeg stderr tail, a local path) and is only serialized when the request is
/// allowed to see it — see [`reveal_detail`].
///
/// `message_key` is what makes the message translatable. `message` stays the
/// English sentence, because that is what logs, curl and the release notes read;
/// a client that knows the key renders its own language and never shows the
/// English one. Errors without a key are the ones whose prose *is* the
/// diagnostic (an ffmpeg stderr tail, a plugin's complaint) and are shown as is.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    detail: Option<String>,
    message_key: Option<&'static str>,
    params: Option<serde_json::Value>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            detail: None,
            message_key: None,
            params: None,
        }
    }

    /// The same error, with the client-side message key and its placeholders.
    ///
    /// The key is a contract in the shape `<namespace>.<name>`, for example
    /// `apiError.sourceMissing`. A client that knows the key shows its own
    /// words; one that does not falls back to `message`.
    pub fn with_message_key(mut self, key: &'static str) -> Self {
        self.message_key = Some(key);
        self
    }

    /// Placeholders for the message key, named as the dictionaries name them.
    pub fn with_message_params(mut self, params: serde_json::Value) -> Self {
        self.params = Some(params);
        self
    }

    /// Attach diagnostics that only administrators may receive.
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        if !detail.is_empty() {
            self.detail = Some(detail);
        }
        self
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict", message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", message)
    }

    pub fn payload_too_large(message: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", message)
    }
}

/// A stable code for the validation messages the console shows.
///
/// Every field check used to come back as `bad_request`, so the console could
/// only print the English sentence the kernel produced. The messages are ours;
/// mapping them here gives the client something it can translate without
/// touching the ninety-odd places that build the error.
fn invalid_input_code(message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    if lower.starts_with("username must be ") {
        "username_length"
    } else if lower.starts_with("username must start with") {
        "username_start"
    } else if lower.starts_with("username may contain") {
        "username_chars"
    } else if lower.starts_with("password must be at least") {
        "password_short"
    } else if lower.starts_with("password must be at most") {
        "password_long"
    } else {
        "bad_request"
    }
}

impl From<KernelError> for ApiError {
    fn from(error: KernelError) -> Self {
        let status = match &error {
            KernelError::NotFound(_) => StatusCode::NOT_FOUND,
            KernelError::Conflict(_) => StatusCode::CONFLICT,
            KernelError::InvalidInput(_) => StatusCode::BAD_REQUEST,
            KernelError::PermissionDenied(_) => StatusCode::FORBIDDEN,
            KernelError::Config(_) => StatusCode::INTERNAL_SERVER_ERROR,
            KernelError::StorageUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            KernelError::Database(_)
            | KernelError::Io(_)
            | KernelError::Storage(_)
            | KernelError::Job(_)
            | KernelError::Media(_)
            | KernelError::MediaDetail { .. }
            | KernelError::LockPoisoned(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let code = match &error {
            KernelError::InvalidInput(message) => invalid_input_code(message),
            _ => match status {
                StatusCode::NOT_FOUND => "not_found",
                StatusCode::CONFLICT => "conflict",
                StatusCode::BAD_REQUEST => "bad_request",
                StatusCode::FORBIDDEN => "forbidden",
                StatusCode::SERVICE_UNAVAILABLE => "unavailable",
                _ => "internal",
            },
        };
        Self {
            status,
            code,
            message: error.public_message(),
            detail: error.diagnostic_detail().map(str::to_string),
            // Account validation is the one place the server already knows which
            // field a message is about, so those few codes carry a translation.
            message_key: match code {
                "username_length" => Some("api.error.username_length"),
                "username_start" => Some("api.error.username_start"),
                "username_chars" => Some("api.error.username_chars"),
                "password_short" => Some("api.error.password_short"),
                "password_long" => Some("api.error.password_long"),
                _ => {
                    let message = error.public_message();
                    invalid_input_key(&message)
                }
            },
            params: None,
        }
    }
}

/// Keys for the kernel's own validation sentences.
///
/// These arrive as `InvalidInput` with prose and a shared code, and they are the
/// ones a person meets while adding a folder to the library.
fn invalid_input_key(message: &str) -> Option<&'static str> {
    let lower = message.to_ascii_lowercase();
    // `public_message` prefixes validation failures, so the sentence a person
    // reads starts after the colon rather than at the beginning of the string.
    let lower = lower
        .strip_prefix("invalid input: ")
        .unwrap_or(lower.as_str());
    if lower.starts_with("source does not exist") || lower.starts_with("new source does not exist")
    {
        Some("api.error.source_missing")
    } else if lower.starts_with("source is not a directory")
        || lower.starts_with("new source is not a directory")
    {
        Some("api.error.source_not_directory")
    } else if lower.starts_with("no storage provider registered") {
        Some("api.error.source_kind_unknown")
    } else {
        None
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut error = json!({
            "code": self.code,
            "message": self.message,
        });
        if let Some(key) = self.message_key {
            error["message_key"] = json!(key);
            if let Some(params) = self.params {
                error["params"] = params;
            }
        }
        if let Some(detail) = self.detail.as_deref().filter(|_| reveal_detail()) {
            error["detail"] = json!(detail);
        }
        (self.status, Json(json!({ "error": error }))).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn body_of(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// The client cannot translate a sentence it only has in English, so an
    /// error that knows its own name has to say it.
    #[tokio::test]
    async fn a_keyed_error_carries_the_message_key_for_the_client() {
        let keyed = ApiError::conflict("the owner account is already configured")
            .with_message_key("api.error.setup_done");
        let body = body_of(keyed.into_response()).await;
        assert_eq!(body["error"]["message_key"], "api.error.setup_done");
        // The English sentence stays: logs, curl and the release notes read it.
        assert_eq!(
            body["error"]["message"],
            "the owner account is already configured"
        );

        // An error without a key says nothing rather than an empty string.
        let plain = body_of(ApiError::bad_request("something specific").into_response()).await;
        assert!(plain["error"].get("message_key").is_none());
    }

    fn failing() -> ApiError {
        ApiError::from(KernelError::media_detail(
            "ffmpeg could not transcode this file",
            "input=C:/library/secret.mkv; stderr: Invalid data found",
        ))
    }

    #[tokio::test]
    async fn a_plain_request_gets_the_message_without_the_detail() {
        let response = failing().into_response();
        let body = body_of(response).await;
        assert_eq!(body["error"]["code"], "internal");
        assert_eq!(
            body["error"]["message"],
            "media operation failed: ffmpeg could not transcode this file"
        );
        assert!(
            body["error"].get("detail").is_none(),
            "an ordinary error body must not carry diagnostics"
        );
        assert!(!body.to_string().contains("secret.mkv"));
    }

    #[tokio::test]
    async fn an_authorised_request_gets_the_detail() {
        let response = with_reveal_detail(true, async { failing().into_response() }).await;
        let body = body_of(response).await;
        let detail = body["error"]["detail"].as_str().unwrap();
        assert!(detail.contains("secret.mkv"));
        assert!(detail.contains("Invalid data found"));
    }

    #[tokio::test]
    async fn a_request_scoped_to_false_hides_the_detail() {
        let response = with_reveal_detail(false, async { failing().into_response() }).await;
        let body = body_of(response).await;
        assert!(body["error"].get("detail").is_none());
    }

    #[test]
    fn the_internal_message_keeps_everything() {
        // Logs and the job history must stay as informative as before.
        let error = KernelError::media_detail("ffmpeg failed", "input=C:/x.mkv");
        assert_eq!(
            error.to_string(),
            "media operation failed: ffmpeg failed: input=C:/x.mkv"
        );
        assert_eq!(
            error.public_message(),
            "media operation failed: ffmpeg failed"
        );
        assert_eq!(error.diagnostic_detail(), Some("input=C:/x.mkv"));
    }

    #[test]
    fn detail_visibility_defaults_to_false() {
        assert!(!reveal_detail());
    }
}
