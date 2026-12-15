//! Structured errors shared by every internal control endpoint.
//!
//! The body is always `hikari_protocol::ErrorEnvelope`; the HTTP status carries the
//! transport-level meaning so core can retry without parsing free-form text.

use axum::{
    Json,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use hikari_protocol::{ErrorEnvelope, LeaseScope, PROTOCOL_VERSION};
use serde_json::{Value, json};
use tracing::warn;

/// Error returned from a control handler.
#[derive(Debug)]
pub(crate) struct ControlError {
    status: StatusCode,
    envelope: ErrorEnvelope,
}

impl ControlError {
    fn new(status: StatusCode, code: &str, message: impl Into<String>, details: Value) -> Self {
        Self {
            status,
            envelope: ErrorEnvelope {
                protocol_version: PROTOCOL_VERSION,
                code: code.to_owned(),
                message: message.into(),
                retryable: false,
                details,
            },
        }
    }

    pub(crate) fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or invalid control bearer token",
            Value::Null,
        )
    }

    pub(crate) fn invalid_payload(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "invalid_payload",
            message,
            Value::Null,
        )
    }

    pub(crate) fn incompatible_version(found: u32) -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "incompatible_version",
            format!("unsupported protocol version {found}"),
            json!({ "supported": PROTOCOL_VERSION, "found": found }),
        )
    }

    /// A core release whose advertised protocol range excludes the version control speaks.
    pub(crate) fn incompatible_release(protocol_min: u32, protocol_max: u32) -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "incompatible_version",
            format!(
                "core release speaks protocol {protocol_min}..={protocol_max}, which does \
                 not include control protocol {PROTOCOL_VERSION}"
            ),
            json!({
                "supported": PROTOCOL_VERSION,
                "protocol_min": protocol_min,
                "protocol_max": protocol_max,
            }),
        )
    }

    pub(crate) fn stale_revision(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "stale_revision", message, Value::Null)
    }

    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message, Value::Null)
    }

    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict", message, Value::Null)
    }

    pub(crate) fn revision_conflict(revision: u64) -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "revision_conflict",
            format!("affinity revision {revision} was already applied with different bindings"),
            json!({ "revision": revision }),
        )
    }

    pub(crate) fn quota_exhausted(
        scope: LeaseScope,
        reason: &'static str,
        request_id: &str,
        snapshot_revision: u64,
        retry_after_secs: u64,
    ) -> Self {
        let mut error = Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            "quota_exhausted",
            format!("quota lease denied for {} scope", scope_label(scope)),
            json!({
                "denied_scope": scope_label(scope),
                "reason": reason,
                "request_id": request_id,
                "snapshot_revision": snapshot_revision,
                "retry_after_secs": retry_after_secs,
            }),
        );
        error.envelope.retryable = true;
        error
    }

    pub(crate) fn unavailable(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            message,
            Value::Null,
        )
    }

    pub(crate) fn database(context: &'static str, error: sqlx::Error) -> Self {
        warn!(
            component = "control",
            event = "control_database_error",
            context,
            err = %error,
            "control-plane database operation failed"
        );
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "control storage is temporarily unavailable",
            Value::Null,
        )
    }

    pub(crate) fn internal(context: &'static str, error: impl std::fmt::Display) -> Self {
        warn!(
            component = "control",
            event = "control_internal_error",
            context,
            err = %error,
            "control-plane operation failed"
        );
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unavailable",
            "control plane failed to complete the operation",
            Value::Null,
        )
    }

    #[cfg(test)]
    pub(crate) fn code(&self) -> &str {
        &self.envelope.code
    }

    pub(crate) fn message(&self) -> &str {
        &self.envelope.message
    }

    /// Whether this is a genuine "row absent" error rather than a storage failure.
    pub(crate) fn is_not_found(&self) -> bool {
        self.status == StatusCode::NOT_FOUND
    }

    #[cfg(test)]
    pub(crate) fn status(&self) -> StatusCode {
        self.status
    }
}

impl IntoResponse for ControlError {
    fn into_response(self) -> Response {
        let mut response = (self.status, Json(self.envelope)).into_response();
        if self.status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, "Bearer".parse().unwrap());
        }
        if self.status == StatusCode::TOO_MANY_REQUESTS {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, "60".parse().unwrap());
        }
        response
    }
}

fn scope_label(scope: LeaseScope) -> &'static str {
    match scope {
        LeaseScope::User => "user",
        LeaseScope::Token => "token",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unauthorized_sets_bearer_challenge() {
        let response = ControlError::unauthorized().into_response();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response
                .headers()
                .get(header::WWW_AUTHENTICATE)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer")
        );
    }

    #[test]
    fn quota_denial_is_retryable_and_structured() {
        let error =
            ControlError::quota_exhausted(LeaseScope::User, "insufficient_credits", "req-1", 7, 60);
        assert_eq!(error.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(error.code(), "quota_exhausted");
        assert!(error.envelope.retryable);
        assert_eq!(error.envelope.details["denied_scope"], "user");
        assert_eq!(error.envelope.details["snapshot_revision"], 7);
    }
}
