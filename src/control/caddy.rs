//! Caddy admin edge configuration for the weighted core data pool.
//!
//! Control owns the full Caddy config: it reads the bootstrap document, replaces the
//! `@id=core-data-plane` route with weighted reverse-proxy upstreams (or a static 503 when
//! the pool is empty), and atomically loads the result through the admin Unix socket.
//! Caddy never exposes an admin TCP port.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use super::transport::{Endpoint, request};

const LOAD_TIMEOUT: Duration = Duration::from_secs(10);
const ROUTE_ID: &str = "core-data-plane";
/// Weight granularity of the duplicate-dial scheme: 10 → 1 dial, 50 → 5, 100 → 10.
const WEIGHT_STEP: u32 = 10;
const UNAVAILABLE_BODY: &str = "core unavailable\n";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Upstream {
    pub dial: String,
    pub weight: u32,
}

#[derive(Debug)]
pub(crate) struct CaddyClient {
    endpoint: Endpoint,
    base_config: PathBuf,
    timeout: Duration,
    last_loaded: std::sync::Mutex<Option<Vec<u8>>>,
}

impl CaddyClient {
    pub(crate) fn new(socket: PathBuf, base_config: PathBuf) -> Self {
        Self {
            endpoint: Endpoint::Unix(socket),
            base_config,
            timeout: LOAD_TIMEOUT,
            last_loaded: std::sync::Mutex::new(None),
        }
    }

    pub(crate) fn base_config_path(&self) -> &Path {
        &self.base_config
    }

    /// Builds the full config with the given pool and atomically loads it.
    pub(crate) async fn apply(&self, upstreams: &[Upstream]) -> Result<(), String> {
        let config = self.render(upstreams)?;
        let body = serde_json::to_vec(&config)
            .map_err(|error| format!("serialize caddy config: {error}"))?;
        if self
            .last_loaded
            .lock()
            .map(|last| last.as_deref() == Some(body.as_slice()))
            .unwrap_or(false)
        {
            return Ok(());
        }
        let response = request(&self.endpoint, "POST", "/load", Some(&body), self.timeout).await?;
        if response.status != 200 {
            return Err(format!(
                "caddy load failed with status {}: {}",
                response.status,
                response.body_text()
            ));
        }
        if let Ok(mut last) = self.last_loaded.lock() {
            *last = Some(body);
        }
        Ok(())
    }

    /// Reads the base config and returns the rendered document without loading it.
    pub(crate) fn render(&self, upstreams: &[Upstream]) -> Result<Value, String> {
        let raw = std::fs::read_to_string(&self.base_config).map_err(|error| {
            format!(
                "read caddy base config {}: {error}",
                self.base_config.display()
            )
        })?;
        let base: Value = serde_json::from_str(&raw).map_err(|error| {
            format!(
                "parse caddy base config {}: {error}",
                self.base_config.display()
            )
        })?;
        render_config(&base, upstreams)
    }
}

/// Replaces the core data route in `base` with weighted upstreams or a static 503.
pub(crate) fn render_config(base: &Value, upstreams: &[Upstream]) -> Result<Value, String> {
    let mut config = base.clone();
    let route = find_route(&mut config, ROUTE_ID)
        .ok_or_else(|| format!("caddy base config has no route with @id={ROUTE_ID}"))?;

    let active: Vec<&Upstream> = upstreams
        .iter()
        .filter(|upstream| upstream.weight > 0 && !upstream.dial.trim().is_empty())
        .collect();
    let headers = route
        .get("handle")
        .and_then(Value::as_array)
        .and_then(|handlers| {
            handlers
                .iter()
                .find(|handler| handler.get("handler").and_then(Value::as_str) == Some("headers"))
                .cloned()
        })
        .unwrap_or_else(sanitizing_headers);
    if active.is_empty() {
        route["handle"] = json!([
            headers,
            {
                "handler": "static_response",
                "status_code": 503,
                "body": UNAVAILABLE_BODY,
            }
        ]);
        route["terminal"] = Value::Bool(true);
        return Ok(config);
    }

    let mut weighted = Vec::new();
    for upstream in active {
        let copies = upstream.weight.div_ceil(WEIGHT_STEP).clamp(1, 10);
        for _ in 0..copies {
            weighted.push(json!({ "dial": upstream.dial }));
        }
    }
    // Caddy's reverse_proxy has no top-level `lb_policy` field; the selection
    // policy lives under `load_balancing.selection_policy`. Round robin over the
    // duplicated dials below is what turns the configured weight into a share of
    // the pool.
    let reverse_proxy = json!({
        "handler": "reverse_proxy",
        "load_balancing": { "selection_policy": { "policy": "round_robin" } },
        "upstreams": weighted,
        "flush_interval": -1,
        "health_checks": {
            "active": {
                "uri": "/readyz",
                "interval": "5s",
                "timeout": "2s",
            }
        },
    });
    route["handle"] = json!([headers, reverse_proxy]);
    route["terminal"] = Value::Bool(true);
    Ok(config)
}

fn sanitizing_headers() -> Value {
    json!({
        "handler": "headers",
        "request": {
            "delete": ["CF-Connecting-IP", "True-Client-IP", "X-Real-IP", "Forwarded"]
        }
    })
}

fn find_route<'a>(config: &'a mut Value, id: &str) -> Option<&'a mut Value> {
    let servers = config
        .pointer_mut("/apps/http/servers")
        .and_then(Value::as_object_mut)?;
    for server in servers.values_mut() {
        let Some(routes) = server.get_mut("routes").and_then(Value::as_array_mut) else {
            continue;
        };
        if let Some(route) = routes
            .iter_mut()
            .find(|route| route.get("@id").and_then(Value::as_str) == Some(id))
        {
            return Some(route);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    fn base_config() -> Value {
        json!({
            "admin": { "listen": "unix//run/caddy/admin.sock" },
            "apps": { "http": { "servers": { "edge": { "listen": [":8080"], "routes": [
                {
                    "@id": "internal-not-found",
                    "match": [{ "path": ["/internal", "/internal/*"] }],
                    "handle": [{ "handler": "static_response", "status_code": 404 }],
                    "terminal": true
                },
                {
                    "@id": ROUTE_ID,
                    "match": [{ "path": ["/mcp", "/mcp/*"] }],
                    "handle": [
                        { "handler": "headers", "request": { "delete": ["X-Real-IP"] } },
                        { "handler": "reverse_proxy", "upstreams": [{ "dial": "core:8787" }], "flush_interval": -1 }
                    ],
                    "terminal": true
                },
                {
                    "@id": "control-plane-default",
                    "handle": [{ "handler": "reverse_proxy", "upstreams": [{ "dial": "control:8787" }] }],
                    "terminal": true
                }
            ] } } } }
        })
    }

    fn core_route(config: &Value) -> &Value {
        config
            .pointer("/apps/http/servers/edge/routes")
            .and_then(Value::as_array)
            .and_then(|routes| routes.iter().find(|route| route["@id"] == ROUTE_ID))
            .expect("core route")
    }

    #[test]
    fn weights_become_duplicate_dials_with_round_robin() {
        let upstreams = [
            Upstream {
                dial: "172.31.240.10:8787".to_string(),
                weight: 100,
            },
            Upstream {
                dial: "172.31.240.11:8787".to_string(),
                weight: 50,
            },
            Upstream {
                dial: "172.31.240.12:8787".to_string(),
                weight: 10,
            },
        ];
        let config = render_config(&base_config(), &upstreams).expect("render");
        let route = core_route(&config);
        let handlers = route["handle"].as_array().expect("handlers");
        assert_eq!(handlers[0]["handler"], "headers");
        let proxy = &handlers[1];
        assert_eq!(proxy["handler"], "reverse_proxy");
        assert_eq!(
            proxy["load_balancing"]["selection_policy"]["policy"],
            "round_robin"
        );
        // Caddy rejects unknown reverse_proxy fields at config load. Keep the
        // rendered handler inside the set Caddy actually accepts so a rename
        // here cannot silently break the data route.
        let mut keys: Vec<&str> = proxy
            .as_object()
            .expect("proxy object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "flush_interval",
                "handler",
                "health_checks",
                "load_balancing",
                "upstreams",
            ]
        );
        assert_eq!(proxy["flush_interval"], -1);
        let dials = proxy["upstreams"].as_array().expect("upstreams");
        assert_eq!(dials.len(), 16);
        assert_eq!(
            dials
                .iter()
                .filter(|dial| dial["dial"] == "172.31.240.10:8787")
                .count(),
            10
        );
        assert_eq!(
            dials
                .iter()
                .filter(|dial| dial["dial"] == "172.31.240.11:8787")
                .count(),
            5
        );
        assert_eq!(
            dials
                .iter()
                .filter(|dial| dial["dial"] == "172.31.240.12:8787")
                .count(),
            1
        );
        // Unrelated routes keep their own upstreams.
        assert_eq!(
            config.pointer("/apps/http/servers/edge/routes/2/handle/0/upstreams/0/dial"),
            Some(&json!("control:8787"))
        );
    }

    #[test]
    fn empty_pool_switches_the_route_to_a_static_503() {
        let upstreams = [Upstream {
            dial: "172.31.240.10:8787".to_string(),
            weight: 0,
        }];
        let config = render_config(&base_config(), &upstreams).expect("render");
        let route = core_route(&config);
        let handlers = route["handle"].as_array().expect("handlers");
        assert_eq!(handlers.len(), 2);
        assert_eq!(handlers[0]["handler"], "headers");
        assert_eq!(handlers[1]["handler"], "static_response");
        assert_eq!(handlers[1]["status_code"], 503);
        assert_eq!(handlers[1]["body"], UNAVAILABLE_BODY);
        assert_eq!(route["terminal"], true);
    }

    #[test]
    fn missing_route_is_an_error() {
        let mut base = base_config();
        base["apps"]["http"]["servers"]["edge"]["routes"] = json!([]);
        let error = render_config(&base, &[]).expect_err("missing route");
        assert!(error.contains(ROUTE_ID), "{error}");
    }

    #[tokio::test]
    async fn apply_posts_the_rendered_config_to_the_admin_socket() {
        let socket = std::env::temp_dir().join(format!(
            "hikari-caddy-test-{}-{}.sock",
            std::process::id(),
            nanoid::nanoid!(6)
        ));
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).expect("bind admin socket");
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut raw = Vec::new();
            let mut buffer = [0_u8; 4096];
            let mut content_length = 0_usize;
            loop {
                let read = stream.read(&mut buffer).await.expect("read");
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&raw);
                if let Some(head_end) = text.find("\r\n\r\n") {
                    if content_length == 0 {
                        content_length = text[..head_end]
                            .lines()
                            .find_map(|line| {
                                line.strip_prefix("Content-Length:")
                                    .and_then(|value| value.trim().parse().ok())
                            })
                            .unwrap_or(0);
                    }
                    if raw.len() >= head_end + 4 + content_length {
                        break;
                    }
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await
                .expect("respond");
            String::from_utf8(raw).expect("utf8")
        });

        let base_path = socket.with_extension("json");
        std::fs::write(&base_path, base_config().to_string()).expect("write base config");
        let client = CaddyClient::new(socket.clone(), base_path.clone());
        client
            .apply(&[Upstream {
                dial: "172.31.240.10:8787".to_string(),
                weight: 100,
            }])
            .await
            .expect("apply");

        let request = handle.await.expect("join");
        assert!(request.starts_with("POST /load HTTP/1.1\r\n"));
        let body = request.split("\r\n\r\n").nth(1).expect("body");
        let loaded: Value = serde_json::from_str(body).expect("json");
        assert_eq!(
            loaded.pointer(
                "/apps/http/servers/edge/routes/1/handle/1/load_balancing/selection_policy/policy"
            ),
            Some(&json!("round_robin"))
        );
        assert_eq!(
            loaded
                .pointer("/apps/http/servers/edge/routes/1/handle/1/upstreams")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(10)
        );
        let _ = std::fs::remove_file(&socket);
        let _ = std::fs::remove_file(&base_path);
    }
}
