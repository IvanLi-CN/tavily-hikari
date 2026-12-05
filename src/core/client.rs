//! Bounded HTTP client for the control plane.

use hikari_protocol::{
    AffinityInvalidate, AffinityObserveEvent, AffinityResolveRequest, AffinityResolveResponse,
    ConfigSnapshot, DesiredState, Heartbeat, HeartbeatResponse, PROTOCOL_VERSION,
    QuotaLeaseRequest, QuotaLeaseResponse, RegisterRequest, UsageBatch,
};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, ETAG, HeaderValue, IF_NONE_MATCH};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};

const CONFIG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const USAGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const HEARTBEAT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const DEFAULT_LEASE_TIMEOUT_MS: u64 = 150;

#[derive(Debug, Clone)]
pub struct ControlClient {
    base: Url,
    token: Option<String>,
    instance_id: String,
    http: Client,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlError {
    NotConfigured,
    Transport(String),
    Decode(String),
    Http {
        status: u16,
        code: Option<String>,
        message: String,
        retryable: bool,
    },
}

impl ControlError {
    pub fn is_unavailable(&self) -> bool {
        match self {
            Self::NotConfigured | Self::Transport(_) => true,
            Self::Http { status, code, .. } => {
                *status == StatusCode::SERVICE_UNAVAILABLE.as_u16()
                    || code.as_deref() == Some("unavailable")
            }
            Self::Decode(_) => false,
        }
    }

    /// Transport failures are safe to retry: the control lease endpoint replays the
    /// previously committed decision for the same logical `request_id`.
    pub fn is_transport(&self) -> bool {
        matches!(self, Self::Transport(_))
    }

    pub fn is_stale(&self) -> bool {
        matches!(
            self,
            Self::Http {
                code: Some(code),
                ..
            } if code == "stale_revision"
        )
    }

    pub fn is_denied(&self) -> bool {
        matches!(
            self,
            Self::Http {
                status,
                code: Some(code),
                ..
            } if *status == StatusCode::TOO_MANY_REQUESTS.as_u16() || code == "quota_exhausted"
        )
    }
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured => write!(formatter, "control plane is not configured"),
            Self::Transport(message) | Self::Decode(message) => formatter.write_str(message),
            Self::Http {
                status,
                code,
                message,
                ..
            } => write!(
                formatter,
                "control returned {status}{}: {message}",
                code.as_deref()
                    .map(|code| format!(" ({code})"))
                    .unwrap_or_default()
            ),
        }
    }
}

impl std::error::Error for ControlError {}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RegisterReply {
    pub protocol_version: u32,
    pub instance_id: String,
    pub desired_state: DesiredState,
    pub config_revision: u64,
    pub affinity_epoch: u64,
    pub retry_after_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct UsageAck {
    pub protocol_version: u32,
    pub batch_id: String,
    #[serde(default)]
    pub batch_created: bool,
    #[serde(default)]
    pub accepted_events: usize,
    #[serde(default)]
    pub duplicate_events: usize,
}

/// `POST /internal/v1/affinity/observe` acknowledgement.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AffinityObserveAck {
    pub protocol_version: u32,
    pub event_id: String,
    #[serde(default)]
    pub binding_revision: i64,
    #[serde(default)]
    pub expires_at: Option<i64>,
}

/// `POST /internal/v1/affinity/invalidate` acknowledgement.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AffinityInvalidateAck {
    pub protocol_version: u32,
    pub revision: u64,
    #[serde(default)]
    pub applied: bool,
    #[serde(default)]
    pub invalidated: usize,
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum ConfigFetch {
    NotModified {
        etag: Option<String>,
    },
    Snapshot {
        snapshot: ConfigSnapshot,
        raw: Vec<u8>,
        etag: Option<String>,
    },
}

impl ControlClient {
    /// `base_url` is the control root, for example `http://control:8787`.
    pub fn new(
        base_url: &str,
        token: Option<String>,
        instance_id: &str,
    ) -> Result<Self, ControlError> {
        let base = Url::parse(base_url)
            .map_err(|error| ControlError::Decode(format!("invalid control URL: {error}")))?;
        let http = Client::builder()
            .connect_timeout(std::time::Duration::from_secs(2))
            .build()
            .map_err(|error| ControlError::Transport(format!("control client: {error}")))?;
        Ok(Self {
            base,
            token: token
                .map(|token| token.trim().to_string())
                .filter(|token| !token.is_empty()),
            instance_id: instance_id.to_string(),
            http,
        })
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub fn token_configured(&self) -> bool {
        self.token.is_some()
    }

    pub async fn register(&self, request: &RegisterRequest) -> Result<RegisterReply, ControlError> {
        let response = self
            .send(
                self.request(reqwest::Method::POST, "internal/v1/register"),
                HEARTBEAT_TIMEOUT,
            )
            .json(request)
            .send()
            .await
            .map_err(transport)?;
        self.json_response(response).await
    }

    pub async fn heartbeat(
        &self,
        heartbeat: &Heartbeat,
    ) -> Result<HeartbeatResponse, ControlError> {
        let response = self
            .send(
                self.request(reqwest::Method::POST, "internal/v1/heartbeat"),
                HEARTBEAT_TIMEOUT,
            )
            .json(heartbeat)
            .send()
            .await
            .map_err(transport)?;
        self.json_response(response).await
    }

    pub async fn get_config(&self, etag: Option<&str>) -> Result<ConfigFetch, ControlError> {
        let mut request = self
            .send(
                self.request(reqwest::Method::GET, "internal/v1/config"),
                CONFIG_TIMEOUT,
            )
            .header("x-hikari-protocol-version", PROTOCOL_VERSION.to_string());
        if let Some(etag) = etag {
            let value = HeaderValue::from_str(etag)
                .map_err(|_| ControlError::Decode("invalid config etag".to_string()))?;
            request = request.header(IF_NONE_MATCH, value);
        }
        let response = request.send().await.map_err(transport)?;
        let etag = header_text(response.headers().get(ETAG));
        if response.status() == StatusCode::NOT_MODIFIED {
            return Ok(ConfigFetch::NotModified { etag });
        }
        let response = check_status(response).await?;
        let raw = response
            .bytes()
            .await
            .map_err(|error| ControlError::Transport(format!("read config body: {error}")))?
            .to_vec();
        let snapshot: ConfigSnapshot = serde_json::from_slice(&raw)
            .map_err(|error| ControlError::Decode(format!("decode config snapshot: {error}")))?;
        Ok(ConfigFetch::Snapshot {
            snapshot,
            raw,
            etag,
        })
    }

    pub async fn lease(
        &self,
        request: &QuotaLeaseRequest,
        timeout_ms: u64,
    ) -> Result<QuotaLeaseResponse, ControlError> {
        let timeout = std::time::Duration::from_millis(timeout_ms.clamp(10, 5_000));
        let response = self
            .send(
                self.request(reqwest::Method::POST, "internal/v1/quota/lease"),
                timeout,
            )
            .json(request)
            .send()
            .await
            .map_err(transport)?;
        self.json_response(response).await
    }

    pub async fn usage_batch(&self, batch: &UsageBatch) -> Result<UsageAck, ControlError> {
        let response = self
            .send(
                self.request(reqwest::Method::POST, "internal/v1/usage/batch"),
                USAGE_TIMEOUT,
            )
            .json(batch)
            .send()
            .await
            .map_err(transport)?;
        self.json_response(response).await
    }

    /// Resolves a cross-instance affinity binding. The caller bounds the wait with the
    /// snapshot lease policy so a slow control degrades to the local cache instead of
    /// stalling a request.
    pub async fn resolve_affinity(
        &self,
        request: &AffinityResolveRequest,
        timeout: std::time::Duration,
    ) -> Result<AffinityResolveResponse, ControlError> {
        let response = self
            .send(
                self.request(reqwest::Method::POST, "internal/v1/affinity/resolve"),
                timeout,
            )
            .json(request)
            .send()
            .await
            .map_err(transport)?;
        self.json_response(response).await
    }

    pub async fn observe_affinity(
        &self,
        event: &AffinityObserveEvent,
    ) -> Result<AffinityObserveAck, ControlError> {
        let response = self
            .send(
                self.request(reqwest::Method::POST, "internal/v1/affinity/observe"),
                HEARTBEAT_TIMEOUT,
            )
            .json(event)
            .send()
            .await
            .map_err(transport)?;
        self.json_response(response).await
    }

    pub async fn invalidate_affinity(
        &self,
        request: &AffinityInvalidate,
    ) -> Result<AffinityInvalidateAck, ControlError> {
        let response = self
            .send(
                self.request(reqwest::Method::POST, "internal/v1/affinity/invalidate"),
                HEARTBEAT_TIMEOUT,
            )
            .json(request)
            .send()
            .await
            .map_err(transport)?;
        self.json_response(response).await
    }

    pub fn default_lease_timeout_ms(&self) -> u64 {
        DEFAULT_LEASE_TIMEOUT_MS
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let url = self.base.join(path).unwrap_or_else(|_| self.base.clone());
        let request = self
            .http
            .request(method, url)
            .header(CONTENT_TYPE, "application/json")
            .header("x-hikari-protocol-version", PROTOCOL_VERSION.to_string())
            .header("x-hikari-instance-id", &self.instance_id)
            .header("x-hikari-request-id", uuid::Uuid::new_v4().to_string());
        match self.token.as_deref() {
            Some(token) => request.header(AUTHORIZATION, format!("Bearer {token}")),
            None => request,
        }
    }

    fn send(
        &self,
        request: reqwest::RequestBuilder,
        timeout: std::time::Duration,
    ) -> reqwest::RequestBuilder {
        request.timeout(timeout)
    }

    async fn json_response<T: for<'de> Deserialize<'de>>(
        &self,
        response: reqwest::Response,
    ) -> Result<T, ControlError> {
        let response = check_status(response).await?;
        let body = response
            .bytes()
            .await
            .map_err(|error| ControlError::Transport(format!("read control body: {error}")))?;
        serde_json::from_slice(&body)
            .map_err(|error| ControlError::Decode(format!("decode control response: {error}")))
    }
}

async fn check_status(response: reqwest::Response) -> Result<reqwest::Response, ControlError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.bytes().await.unwrap_or_default();
    let envelope = serde_json::from_slice::<ErrorEnvelope>(&body).ok();
    Err(ControlError::Http {
        status: status.as_u16(),
        code: envelope.as_ref().map(|body| body.code.clone()),
        message: envelope
            .as_ref()
            .map(|body| body.message.clone())
            .unwrap_or_else(|| String::from_utf8_lossy(&body).into_owned()),
        retryable: envelope.map(|body| body.retryable).unwrap_or(false),
    })
}

#[derive(Debug, Deserialize)]
struct ErrorEnvelope {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    retryable: bool,
}

fn transport(error: reqwest::Error) -> ControlError {
    ControlError::Transport(format!("control request failed: {error}"))
}

fn header_text(value: Option<&HeaderValue>) -> Option<String> {
    value
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// Serializable response returned by core `GET /internal/v1/meta`.
#[derive(Debug, Clone, Serialize)]
pub struct MetaResponse {
    pub protocol_version: u32,
    pub config_schema_min: u32,
    pub config_schema_max: u32,
    pub features: Vec<String>,
    pub version: String,
    pub build: hikari_protocol::BuildInfo,
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use hikari_protocol::{HeartbeatPayload, HeartbeatType, LeasePolicy, SpoolSummary};

    fn snapshot(now: i64) -> ConfigSnapshot {
        ConfigSnapshot {
            protocol_version: PROTOCOL_VERSION,
            config_schema_version: 1,
            revision: 9,
            issued_at: super::super::cache::rfc3339(now),
            refresh_after: super::super::cache::rfc3339(now + 900),
            expires_at: super::super::cache::rfc3339(now + 1800),
            signature: None,
            features: vec![],
            lease_policy: LeasePolicy {
                grant_block_credits: 1,
                grant_block_raw_requests: 1,
                grant_block_business_calls: 1,
                lease_ttl_secs: 60,
                control_timeout_ms: 150,
            },
            tokens: vec![],
            accounts: vec![],
            keys: vec![],
            settings: serde_json::json!({}),
            routing: serde_json::json!({}),
            upstream: serde_json::json!({}),
            forward_proxy: None,
            retention: serde_json::json!({}),
            affinity_epoch: 2,
            config_hash: "sha256:test".to_string(),
        }
    }

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("mock control");
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn config_fetch_preserves_raw_bytes_and_etag() {
        let body = serde_json::to_vec(&snapshot(1_800_000_000)).expect("json");
        let expected = body.clone();
        let app = Router::new().route(
            "/internal/v1/config",
            get(move |headers: axum::http::HeaderMap| {
                let body = body.clone();
                async move {
                    if headers
                        .get(IF_NONE_MATCH)
                        .and_then(|value| value.to_str().ok())
                        == Some("\"9\"")
                    {
                        return (StatusCode::NOT_MODIFIED, [(ETAG, "\"9\"")], Vec::new())
                            .into_response();
                    }
                    (StatusCode::OK, [(ETAG, "\"9\"")], body).into_response()
                }
            }),
        );
        use axum::response::IntoResponse;
        let base = serve(app).await;
        let client = ControlClient::new(&base, Some("secret".to_string()), "i-1").expect("client");
        match client.get_config(Some("\"9\"")).await.expect("fetch") {
            ConfigFetch::NotModified { etag } => assert_eq!(etag.as_deref(), Some("\"9\"")),
            other => panic!("unexpected {other:?}"),
        }
        match client.get_config(None).await.expect("fetch") {
            ConfigFetch::Snapshot { raw, etag, .. } => {
                assert_eq!(raw, expected);
                assert_eq!(etag.as_deref(), Some("\"9\""));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn heartbeat_and_usage_batch_decode_success() {
        let app = Router::new()
            .route(
                "/internal/v1/heartbeat",
                post(|| async {
                    Json(serde_json::json!({
                        "protocol_version": 1,
                        "desired_state": "active",
                        "config_revision": 9,
                        "affinity_epoch": 2,
                        "retry_after_secs": 5
                    }))
                }),
            )
            .route(
                "/internal/v1/usage/batch",
                post(|| async {
                    (
                        StatusCode::ACCEPTED,
                        Json(serde_json::json!({
                            "protocol_version": 1,
                            "batch_id": "b-1",
                            "accepted_events": 1,
                            "duplicate_events": 0
                        })),
                    )
                }),
            );
        let base = serve(app).await;
        let client = ControlClient::new(&base, Some("secret".to_string()), "i-1").expect("client");
        let heartbeat = Heartbeat {
            protocol_version: PROTOCOL_VERSION,
            message_id: "m-1".to_string(),
            sent_at: "2026-12-03T00:00:00Z".to_string(),
            message_type: HeartbeatType::Heartbeat,
            instance_id: "i-1".to_string(),
            payload: HeartbeatPayload {
                desired_state: DesiredState::Active,
                state: "ready".to_string(),
                version: "0.1".to_string(),
                config_revision: 9,
                config_source: "control".to_string(),
                config_expires_at: None,
                config_refresh_at: None,
                inflight: 0,
                spool: SpoolSummary {
                    attached: true,
                    bytes: 0,
                    unacked_events: 0,
                    oldest_unacked_at: None,
                    last_ack_seq: 0,
                    dropped_total: 0,
                },
                leases: hikari_protocol::LeaseSummary {
                    open: 0,
                    expiring_soon: 0,
                    denied_total: 0,
                },
                last_error: None,
            },
        };
        let reply = client.heartbeat(&heartbeat).await.expect("heartbeat");
        assert_eq!(reply.config_revision, 9);

        let batch = UsageBatch {
            protocol_version: PROTOCOL_VERSION,
            message_id: "m-2".to_string(),
            sent_at: "2026-12-03T00:00:00Z".to_string(),
            message_type: hikari_protocol::UsageBatchType::UsageBatch,
            instance_id: "i-1".to_string(),
            payload: hikari_protocol::UsageBatchPayload {
                batch_id: "b-1".to_string(),
                core_version: "0.1".to_string(),
                events: vec![],
            },
        };
        let ack = client.usage_batch(&batch).await.expect("usage ack");
        assert_eq!(ack.accepted_events, 1);
    }

    #[tokio::test]
    async fn affinity_endpoints_carry_the_bearer_token_and_decode_acks() {
        use hikari_protocol::{AffinityBinding, AffinityInvalidate, AffinityKind};
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct Seen(Arc<Mutex<Vec<String>>>);

        async fn record(seen: &Seen, headers: &axum::http::HeaderMap) {
            let value = headers
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            seen.0.lock().expect("seen lock").push(value);
        }

        async fn resolve(
            axum::extract::State(seen): axum::extract::State<Seen>,
            headers: axum::http::HeaderMap,
        ) -> Json<serde_json::Value> {
            record(&seen, &headers).await;
            Json(serde_json::json!({
                "protocol_version": 1,
                "request_id": "r-1",
                "found": true,
                "key_id": "key-1",
                "binding_revision": 3,
                "expires_at": 1_769_904_600_i64
            }))
        }

        async fn observe(
            axum::extract::State(seen): axum::extract::State<Seen>,
            headers: axum::http::HeaderMap,
            Json(event): Json<AffinityObserveEvent>,
        ) -> (StatusCode, Json<serde_json::Value>) {
            record(&seen, &headers).await;
            (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({
                    "protocol_version": 1,
                    "event_id": event.event_id,
                    "binding_revision": 4,
                    "expires_at": null
                })),
            )
        }

        async fn invalidate(
            axum::extract::State(seen): axum::extract::State<Seen>,
            headers: axum::http::HeaderMap,
        ) -> Json<serde_json::Value> {
            record(&seen, &headers).await;
            Json(serde_json::json!({
                "protocol_version": 1,
                "revision": 7,
                "applied": true,
                "invalidated": 2
            }))
        }

        let seen = Seen(Arc::new(Mutex::new(Vec::new())));
        let app = Router::new()
            .route("/internal/v1/affinity/resolve", post(resolve))
            .route("/internal/v1/affinity/observe", post(observe))
            .route("/internal/v1/affinity/invalidate", post(invalidate))
            .with_state(seen.clone());
        let base = serve(app).await;
        let client = ControlClient::new(&base, Some("secret".to_string()), "i-1").expect("client");

        let resolved = client
            .resolve_affinity(
                &AffinityResolveRequest {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: "r-1".to_string(),
                    instance_id: "i-1".to_string(),
                    snapshot_revision: 9,
                    token_id: "tok1".to_string(),
                    account_id: None,
                    binding: AffinityBinding {
                        kind: AffinityKind::McpSession,
                        subject_hash: "s-1".to_string(),
                    },
                },
                std::time::Duration::from_millis(500),
            )
            .await
            .expect("resolve");
        assert!(resolved.found);
        assert_eq!(resolved.key_id.as_deref(), Some("key-1"));

        let ack = client
            .observe_affinity(&AffinityObserveEvent {
                event_id: "e-1".to_string(),
                binding_kind: "mcp_session".to_string(),
                subject_hash: "s-1".to_string(),
                key_id: "key-1".to_string(),
                observed_at: "2026-12-03T00:00:00Z".to_string(),
                owner_token_id: None,
                owner_account_id: None,
                source_request_id: None,
            })
            .await
            .expect("observe");
        assert_eq!(ack.event_id, "e-1");
        assert_eq!(ack.binding_revision, 4);

        let invalidated = client
            .invalidate_affinity(&AffinityInvalidate {
                protocol_version: PROTOCOL_VERSION,
                revision: 7,
                bindings: vec![AffinityBinding {
                    kind: AffinityKind::McpSession,
                    subject_hash: "s-1".to_string(),
                }],
            })
            .await
            .expect("invalidate");
        assert!(invalidated.applied);
        assert_eq!(invalidated.invalidated, 2);

        let seen = seen.0.lock().expect("seen lock").clone();
        assert_eq!(seen.len(), 3);
        assert!(
            seen.iter().all(|value| value == "Bearer secret"),
            "every affinity call carries the bearer token: {seen:?}"
        );
    }
}
