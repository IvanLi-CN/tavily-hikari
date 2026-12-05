//! Core-owned internal endpoints (`/internal/v1/meta`, `/internal/v1/status`, `/internal/v1/drain`).
//!
//! Only the core role mounts these routes. They expose runtime metadata, the spool / lease /
//! config summary, and the control-owned drain fast path. Control's internal protocol routes
//! stay in `src/control`.

use std::sync::Arc;

use axum::http::{HeaderMap, StatusCode};
use hikari_protocol::{DesiredState, ErrorEnvelope, PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};

use super::client::MetaResponse;
use super::runtime::{CoreRuntime, CoreStatus};

pub const META_PATH: &str = "/internal/v1/meta";
pub const STATUS_PATH: &str = "/internal/v1/status";
pub const DRAIN_PATH: &str = "/internal/v1/drain";
pub const CONFIG_SCHEMA_MIN: u32 = 1;
pub const CONFIG_SCHEMA_MAX: u32 = 1;

/// Environment variable carrying the bearer token control uses on the drain fast path.
pub const DRAIN_TOKEN_ENV: &str = "CORE_CONTROL_TOKEN";

/// `POST /internal/v1/drain` body.
#[derive(Debug, Clone, Deserialize)]
pub struct DrainRequest {
    pub request_id: String,
    #[serde(default)]
    pub reason: Option<String>,
    /// RFC 3339 timestamp or Unix epoch seconds.
    #[serde(default)]
    pub deadline: Option<serde_json::Value>,
    /// Target lifecycle state; defaults to `draining`.
    #[serde(default)]
    pub state: Option<DesiredState>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DrainResponse {
    pub protocol_version: u32,
    pub instance_id: String,
    pub desired_state: DesiredState,
    pub drain_deadline: Option<i64>,
    pub inflight: u64,
    pub spool_unacked: u64,
    pub state: String,
    pub ready: bool,
    pub duplicate: bool,
}

#[derive(Debug)]
pub enum DrainError {
    InvalidPayload(String),
    Runtime(String),
}

impl DrainError {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::InvalidPayload(_) => StatusCode::BAD_REQUEST,
            Self::Runtime(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn envelope(&self) -> ErrorEnvelope {
        let (code, message) = match self {
            Self::InvalidPayload(message) => ("invalid_payload", message.clone()),
            Self::Runtime(message) => ("unavailable", message.clone()),
        };
        ErrorEnvelope {
            protocol_version: PROTOCOL_VERSION,
            code: code.to_string(),
            message,
            retryable: false,
            details: serde_json::Value::Null,
        }
    }
}

pub fn meta(runtime: &CoreRuntime) -> MetaResponse {
    MetaResponse {
        protocol_version: PROTOCOL_VERSION,
        config_schema_min: CONFIG_SCHEMA_MIN,
        config_schema_max: CONFIG_SCHEMA_MAX,
        features: ["mcp", "http_tavily", "stream_usage", "affinity"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        version: runtime.version().to_string(),
        build: runtime.build().clone(),
    }
}

pub fn status(runtime: &CoreRuntime) -> CoreStatus {
    runtime.status()
}

pub fn status_for(runtime: &Arc<CoreRuntime>) -> CoreStatus {
    runtime.status()
}

/// Authenticates the drain fast path against `CORE_CONTROL_TOKEN`.
///
/// A missing token configuration rejects every request, matching the control plane's
/// internal routes. The comparison is constant-time and lives in `control::auth`.
pub fn internal_authorized(headers: &HeaderMap) -> bool {
    #[cfg(test)]
    let token = Some("test-core-control-token".to_string());
    #[cfg(not(test))]
    let token = std::env::var(DRAIN_TOKEN_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    crate::control::is_authorized(token.as_deref(), headers)
}

pub fn drain_authorized(headers: &HeaderMap) -> bool {
    internal_authorized(headers)
}

/// Applies a drain request and reports the resulting lifecycle state.
///
/// The runtime persists `desired_state` before this returns, so a restart cannot make a
/// draining or retired instance ready again. Repeating the same `request_id` is idempotent.
pub fn drain(runtime: &CoreRuntime, request: DrainRequest) -> Result<DrainResponse, DrainError> {
    if request.request_id.trim().is_empty() {
        return Err(DrainError::InvalidPayload(
            "request_id must not be empty".to_string(),
        ));
    }
    let desired = request.state.unwrap_or(DesiredState::Draining);
    if desired == DesiredState::Active {
        return Err(DrainError::InvalidPayload(
            "drain must target draining or retired".to_string(),
        ));
    }
    let deadline = match request.deadline.as_ref() {
        Some(value) => Some(parse_deadline(value)?),
        None => None,
    };
    let duplicate = runtime
        .apply_drain(desired, deadline, &request.request_id)
        .map_err(|error| DrainError::Runtime(error.to_string()))?;
    let status = runtime.status();
    Ok(DrainResponse {
        protocol_version: PROTOCOL_VERSION,
        instance_id: status.instance_id,
        desired_state: status.desired_state,
        drain_deadline: status.drain_deadline,
        inflight: status.inflight,
        spool_unacked: status.spool.unacked_events,
        state: status.state,
        ready: status.ready,
        duplicate,
    })
}

fn parse_deadline(value: &serde_json::Value) -> Result<i64, DrainError> {
    match value {
        serde_json::Value::Number(number) => number
            .as_i64()
            .ok_or_else(|| DrainError::InvalidPayload("deadline must be integer seconds".into())),
        serde_json::Value::String(raw) => chrono::DateTime::parse_from_rfc3339(raw.trim())
            .map(|deadline| deadline.timestamp())
            .map_err(|error| DrainError::InvalidPayload(format!("invalid deadline: {error}"))),
        _ => Err(DrainError::InvalidPayload(
            "deadline must be RFC 3339 or epoch seconds".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::runtime::CoreRuntimeConfig;

    fn runtime() -> (tempfile::TempDir, Arc<CoreRuntime>) {
        let dir = tempfile::tempdir().expect("temp dir");
        let runtime = CoreRuntime::open(CoreRuntimeConfig::offline(
            dir.path().to_path_buf(),
            "instance-1",
        ))
        .expect("runtime");
        (dir, runtime)
    }

    fn request(request_id: &str) -> DrainRequest {
        DrainRequest {
            request_id: request_id.to_string(),
            reason: Some("rollout".to_string()),
            deadline: Some(serde_json::json!("2026-12-05T00:00:00Z")),
            state: None,
        }
    }

    #[test]
    fn meta_reports_schema_and_features_without_secrets() {
        let (_dir, runtime) = runtime();
        let meta = meta(&runtime);
        assert_eq!(meta.protocol_version, PROTOCOL_VERSION);
        assert_eq!(meta.config_schema_min, 1);
        assert_eq!(meta.config_schema_max, 1);
        let json = serde_json::to_string(&meta).expect("json");
        assert!(!json.contains("secret"));
    }

    #[test]
    fn status_reports_not_ready_without_snapshot() {
        let (_dir, runtime) = runtime();
        let status = status(&runtime);
        assert!(!status.ready);
        assert_eq!(status.state, "starting");
        assert_eq!(status.config_revision, 0);
    }

    #[test]
    fn internal_auth_requires_the_bearer_token() {
        let mut headers = HeaderMap::new();
        assert!(!internal_authorized(&headers));
        headers.insert(
            axum::http::header::AUTHORIZATION,
            axum::http::HeaderValue::from_static("Bearer test-core-control-token"),
        );
        assert!(internal_authorized(&headers));
        headers.insert(
            axum::http::header::AUTHORIZATION,
            axum::http::HeaderValue::from_static("Bearer wrong"),
        );
        assert!(!internal_authorized(&headers));
    }

    #[test]
    fn drain_persists_draining_and_is_idempotent() {
        let (_dir, runtime) = runtime();
        let response = drain(&runtime, request("req-1")).expect("drain");
        assert_eq!(response.desired_state, DesiredState::Draining);
        assert_eq!(response.drain_deadline, Some(1_796_428_800));
        assert!(!response.ready);
        assert!(!response.duplicate);

        let repeated = drain(&runtime, request("req-1")).expect("repeat");
        assert!(repeated.duplicate);
        assert_eq!(repeated.desired_state, DesiredState::Draining);
    }

    #[test]
    fn drain_rejects_active_and_invalid_deadlines() {
        let (_dir, runtime) = runtime();
        let mut active = request("req-2");
        active.state = Some(DesiredState::Active);
        assert!(matches!(
            drain(&runtime, active),
            Err(DrainError::InvalidPayload(_))
        ));

        let mut invalid = request("req-3");
        invalid.deadline = Some(serde_json::json!("tomorrow"));
        assert!(matches!(
            drain(&runtime, invalid),
            Err(DrainError::InvalidPayload(_))
        ));
        assert_eq!(runtime.desired_state(), DesiredState::Active);
    }

    #[test]
    fn drain_accepts_retired() {
        let (_dir, runtime) = runtime();
        let mut retired = request("req-4");
        retired.state = Some(DesiredState::Retired);
        let response = drain(&runtime, retired).expect("retire");
        assert_eq!(response.desired_state, DesiredState::Retired);
        assert!(!response.ready);
    }
}
