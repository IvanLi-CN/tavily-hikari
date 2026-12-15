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

    /// Builds the full config with the given pool and loads it unless the edge already
    /// serves exactly this document.
    ///
    /// Two guards decide the skip together. The body must be the one this client loaded
    /// last, so any change to the rendered document — an edited `bootstrap.json`, a new
    /// weight, the empty-pool placeholder — is delivered. Caddy must also still serve the
    /// rendered core route, read from its live config: a restarted edge comes back on
    /// `bootstrap.json`, where the pooled route has been replaced by the static 503
    /// placeholder, and a body comparison alone cannot see that.
    pub(crate) async fn apply(&self, upstreams: &[Upstream]) -> Result<(), String> {
        let config = self.render(upstreams)?;
        let body = serde_json::to_vec(&config)
            .map_err(|error| format!("serialize caddy config: {error}"))?;
        if self.loaded_matches(&body) && self.serves_core_route(&config).await {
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

    /// True when this exact document was the last one this client loaded.
    fn loaded_matches(&self, body: &[u8]) -> bool {
        self.last_loaded
            .lock()
            .map(|last| last.as_deref() == Some(body))
            .unwrap_or(false)
    }

    /// True when Caddy already serves the rendered core data route.
    ///
    /// Only the route's own signature is compared: Caddy normalizes unrelated parts of the
    /// document it reports, and comparing the whole document would reload the edge on
    /// every reconcile pass. An unreadable admin config is not proof of a match, so it
    /// falls through to a load.
    async fn serves_core_route(&self, desired: &Value) -> bool {
        let Ok(response) = request(&self.endpoint, "GET", "/config/", None, self.timeout).await
        else {
            return false;
        };
        if response.status != 200 {
            return false;
        }
        let Ok(running) = serde_json::from_slice::<Value>(&response.body) else {
            return false;
        };
        let (Some(desired), Some(running)) = (
            core_route_signature(desired),
            core_route_signature(&running),
        ) else {
            return false;
        };
        desired == running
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

/// What the core data route currently answers with.
///
/// The dials alone are not enough: the sanitizing `headers` handler and the `match` decide
/// whether the route strips spoofable client-IP headers and which paths it serves, and an
/// out-of-band admin load can drop either while the dials stay identical.
#[derive(Debug, PartialEq)]
enum CoreRoute {
    /// The static placeholder served when the pool holds no active upstream.
    Placeholder(RouteShape),
    /// The upstream dials the route proxies to, in a comparison-stable order.
    Proxied {
        dials: Vec<String>,
        shape: RouteShape,
    },
}

/// The parts of the route a signature comparison cannot derive from the dials.
#[derive(Debug, PartialEq)]
struct RouteShape {
    headers: Value,
    matches: Value,
}

fn core_route_signature(config: &Value) -> Option<CoreRoute> {
    let route = route_by_id(config, ROUTE_ID)?;
    let handlers = route.get("handle")?.as_array()?;
    let shape = RouteShape {
        headers: handlers
            .iter()
            .find(|handler| handler.get("handler").and_then(Value::as_str) == Some("headers"))
            .cloned()
            .unwrap_or_else(sanitizing_headers),
        matches: route.get("match").cloned().unwrap_or(Value::Null),
    };
    if handlers
        .iter()
        .any(|handler| handler.get("handler").and_then(Value::as_str) == Some("static_response"))
    {
        return Some(CoreRoute::Placeholder(shape));
    }
    let mut dials: Vec<String> = handlers
        .iter()
        .find(|handler| handler.get("handler").and_then(Value::as_str) == Some("reverse_proxy"))?
        .get("upstreams")?
        .as_array()?
        .iter()
        .filter_map(|upstream| upstream.get("dial").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    dials.sort_unstable();
    Some(CoreRoute::Proxied { dials, shape })
}

fn route_by_id<'a>(config: &'a Value, id: &str) -> Option<&'a Value> {
    config
        .pointer("/apps/http/servers")?
        .as_object()?
        .values()
        .find_map(|server| {
            server
                .get("routes")?
                .as_array()?
                .iter()
                .find(|route| route.get("@id").and_then(Value::as_str) == Some(id))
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
    use tokio::net::{UnixListener, UnixStream};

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
                    "handle": [{ "handler": "static_response", "status_code": 503 }],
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

    /// Minimal Caddy admin fake: `/config/` reports the live document, `/load` replaces it.
    struct FakeCaddy {
        socket: PathBuf,
        running: std::sync::Arc<tokio::sync::Mutex<Value>>,
        loads: std::sync::Arc<tokio::sync::Mutex<Vec<Value>>>,
        attempts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        rejected: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl FakeCaddy {
        fn start() -> Self {
            let socket = std::env::temp_dir().join(format!(
                "hikari-caddy-test-{}-{}.sock",
                std::process::id(),
                nanoid::nanoid!(6)
            ));
            let _ = std::fs::remove_file(&socket);
            let listener = UnixListener::bind(&socket).expect("bind admin socket");
            let running = std::sync::Arc::new(tokio::sync::Mutex::new(base_config()));
            let loads = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
            let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let rejected = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let served = (
                running.clone(),
                loads.clone(),
                attempts.clone(),
                rejected.clone(),
            );
            tokio::spawn(async move {
                let (running, loads, attempts, rejected) = served;
                while let Ok((mut stream, _)) = listener.accept().await {
                    let request =
                        String::from_utf8_lossy(&read_request(&mut stream).await).into_owned();
                    let (method, path) = method_and_path(&request);
                    if method == "POST" && path == "/load" {
                        attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if rejected.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                            rejected.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                            respond(&mut stream, 400, "{\"error\":\"rejected\"}").await;
                            continue;
                        }
                        let loaded: Value = serde_json::from_str(
                            request.split("\r\n\r\n").nth(1).unwrap_or_default(),
                        )
                        .expect("loaded config");
                        *running.lock().await = loaded.clone();
                        loads.lock().await.push(loaded);
                        respond(&mut stream, 200, "").await;
                    } else if method == "GET" && path == "/config/" {
                        let current = running.lock().await.to_string();
                        respond(&mut stream, 200, &current).await;
                    } else {
                        respond(&mut stream, 404, "").await;
                    }
                }
            });
            Self {
                socket,
                running,
                loads,
                attempts,
                rejected,
            }
        }

        fn client(&self) -> CaddyClient {
            let base_path = self.base_path();
            std::fs::write(&base_path, base_config().to_string()).expect("write base config");
            CaddyClient::new(self.socket.clone(), base_path)
        }

        fn base_path(&self) -> PathBuf {
            self.socket.with_extension("json")
        }

        /// Rewrites the mounted base document, the way an operator edits it on the host.
        fn rewrite_base(&self, config: &Value) {
            std::fs::write(self.base_path(), config.to_string()).expect("rewrite base config");
        }

        /// Simulates an edge restart that comes back on the shipped base document.
        async fn restart_on_base_config(&self) {
            *self.running.lock().await = base_config();
        }

        /// Rejects the next `/load` with 400 without touching the running document.
        fn reject_next_load(&self) {
            self.rejected.store(1, std::sync::atomic::Ordering::SeqCst);
        }

        fn attempts(&self) -> usize {
            self.attempts.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    async fn read_request(stream: &mut UnixStream) -> Vec<u8> {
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
        raw
    }

    fn method_and_path(request: &str) -> (String, String) {
        let mut parts = request.lines().next().unwrap_or_default().split(' ');
        (
            parts.next().unwrap_or_default().to_string(),
            parts.next().unwrap_or_default().to_string(),
        )
    }

    async fn respond(stream: &mut UnixStream, status: u16, body: &str) {
        let head = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        stream
            .write_all(head.as_bytes())
            .await
            .expect("respond head");
        stream
            .write_all(body.as_bytes())
            .await
            .expect("respond body");
    }

    #[tokio::test]
    async fn apply_posts_the_rendered_config_to_the_admin_socket() {
        let caddy = FakeCaddy::start();
        caddy
            .client()
            .apply(&[Upstream {
                dial: "172.31.240.10:8787".to_string(),
                weight: 100,
            }])
            .await
            .expect("apply");

        let loads = caddy.loads.lock().await;
        assert_eq!(loads.len(), 1);
        assert_eq!(
            loads[0].pointer(
                "/apps/http/servers/edge/routes/1/handle/1/load_balancing/selection_policy/policy"
            ),
            Some(&json!("round_robin"))
        );
        assert_eq!(
            loads[0]
                .pointer("/apps/http/servers/edge/routes/1/handle/1/upstreams")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(10)
        );
    }

    #[tokio::test]
    async fn apply_skips_the_load_when_the_edge_already_serves_the_route() {
        let caddy = FakeCaddy::start();
        let client = caddy.client();
        let upstreams = [Upstream {
            dial: "172.31.240.10:8787".to_string(),
            weight: 100,
        }];
        client.apply(&upstreams).await.expect("first apply");
        client.apply(&upstreams).await.expect("second apply");
        assert_eq!(caddy.loads.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn apply_reloads_after_the_edge_restarts_on_the_base_config() {
        let caddy = FakeCaddy::start();
        let client = caddy.client();
        let upstreams = [Upstream {
            dial: "172.31.240.10:8787".to_string(),
            weight: 100,
        }];
        client.apply(&upstreams).await.expect("first apply");
        caddy.restart_on_base_config().await;
        client.apply(&upstreams).await.expect("apply after restart");
        assert_eq!(caddy.loads.lock().await.len(), 2);
        assert_eq!(
            caddy
                .running
                .lock()
                .await
                .pointer("/apps/http/servers/edge/routes/1/handle/1/upstreams")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(10)
        );
    }

    #[tokio::test]
    async fn apply_skips_the_placeholder_while_the_pool_stays_empty() {
        let caddy = FakeCaddy::start();
        let client = caddy.client();
        let upstreams = [Upstream {
            dial: "172.31.240.10:8787".to_string(),
            weight: 0,
        }];
        client.apply(&upstreams).await.expect("first apply");
        client.apply(&upstreams).await.expect("second apply");
        assert_eq!(caddy.loads.lock().await.len(), 1);
        assert_eq!(
            caddy
                .running
                .lock()
                .await
                .pointer("/apps/http/servers/edge/routes/1/handle/1/handler"),
            Some(&json!("static_response"))
        );
    }

    #[tokio::test]
    async fn apply_reloads_when_the_pool_weights_change() {
        let caddy = FakeCaddy::start();
        let client = caddy.client();
        client
            .apply(&[Upstream {
                dial: "172.31.240.10:8787".to_string(),
                weight: 100,
            }])
            .await
            .expect("full weight");
        client
            .apply(&[Upstream {
                dial: "172.31.240.10:8787".to_string(),
                weight: 90,
            }])
            .await
            .expect("reduced weight");
        assert_eq!(caddy.loads.lock().await.len(), 2);
    }

    #[tokio::test]
    async fn apply_reloads_when_a_non_core_part_of_the_base_config_changes() {
        let caddy = FakeCaddy::start();
        let client = caddy.client();
        let upstreams = [Upstream {
            dial: "172.31.240.10:8787".to_string(),
            weight: 100,
        }];
        client.apply(&upstreams).await.expect("first apply");

        let mut edited = base_config();
        edited["apps"]["http"]["grace_period"] = json!("300s");
        caddy.rewrite_base(&edited);
        client.apply(&upstreams).await.expect("apply after edit");

        let loads = caddy.loads.lock().await;
        assert_eq!(loads.len(), 2);
        assert_eq!(
            loads[1].pointer("/apps/http/grace_period"),
            Some(&json!("300s"))
        );
    }

    #[tokio::test]
    async fn apply_retries_a_rejected_load_instead_of_caching_it() {
        let caddy = FakeCaddy::start();
        let client = caddy.client();
        let upstreams = [Upstream {
            dial: "172.31.240.10:8787".to_string(),
            weight: 100,
        }];
        caddy.reject_next_load();
        let error = client.apply(&upstreams).await.expect_err("rejected load");
        assert!(error.contains("400"), "{error}");

        client.apply(&upstreams).await.expect("retry");

        assert_eq!(caddy.attempts(), 2);
        assert_eq!(caddy.loads.lock().await.len(), 1);
        assert_eq!(
            caddy
                .running
                .lock()
                .await
                .pointer("/apps/http/servers/edge/routes/1/handle/1/upstreams")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(10)
        );
    }

    #[tokio::test]
    async fn apply_reloads_when_the_core_route_loses_its_header_sanitizing() {
        let caddy = FakeCaddy::start();
        let client = caddy.client();
        let upstreams = [Upstream {
            dial: "172.31.240.10:8787".to_string(),
            weight: 100,
        }];
        client.apply(&upstreams).await.expect("first apply");

        let mut stripped = caddy.running.lock().await.clone();
        stripped["apps"]["http"]["servers"]["edge"]["routes"][1]["handle"][0] =
            json!({ "handler": "headers", "request": { "delete": ["X-Real-IP"] } });
        *caddy.running.lock().await = stripped;
        client.apply(&upstreams).await.expect("apply after drift");

        assert_eq!(caddy.loads.lock().await.len(), 2);
    }
}
