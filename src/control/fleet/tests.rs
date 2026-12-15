use super::*;
use crate::control::deployment::Tick;
use std::sync::Mutex as StdMutex;

use axum::http::StatusCode;
use hikari_protocol::PROTOCOL_VERSION;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener};

fn subnet() -> Ipv4Subnet {
    Ipv4Subnet::parse("172.31.240.0/24").expect("subnet")
}

#[test]
fn subnet_rejects_invalid_cidr() {
    assert!(Ipv4Subnet::parse("172.31.240.0").is_err());
    assert!(Ipv4Subnet::parse("172.31.240.0/33").is_err());
    assert!(Ipv4Subnet::parse("not-an-ip/24").is_err());
}

#[test]
fn allocation_skips_used_and_out_of_range_addresses() {
    let subnet = subnet();
    let mut used = HashSet::new();
    used.insert("172.31.240.10".parse::<Ipv4Addr>().expect("ip"));
    used.insert("172.31.240.11".parse::<Ipv4Addr>().expect("ip"));
    let start = "172.31.240.10".parse::<Ipv4Addr>().expect("ip");
    assert_eq!(
        subnet.allocate(start, &used).expect("allocate"),
        "172.31.240.12".parse::<Ipv4Addr>().expect("ip")
    );

    let outside = "10.0.0.5".parse::<Ipv4Addr>().expect("ip");
    assert_eq!(
        subnet.allocate(outside, &HashSet::new()).expect("allocate"),
        "172.31.240.1".parse::<Ipv4Addr>().expect("ip")
    );
}

#[test]
fn allocation_reports_an_exhausted_subnet() {
    let small = Ipv4Subnet::parse("10.0.0.0/30").expect("subnet");
    let mut used = HashSet::new();
    used.insert("10.0.0.1".parse::<Ipv4Addr>().expect("ip"));
    used.insert("10.0.0.2".parse::<Ipv4Addr>().expect("ip"));
    let error = small
        .allocate("10.0.0.1".parse::<Ipv4Addr>().expect("ip"), &used)
        .expect_err("exhausted");
    assert!(error.message().contains("no free address"), "{error:?}");
}

#[test]
fn release_validation_rejects_latest_and_empty_images() {
    assert!(validate_release("0.2.0", "img:0.2.0").is_ok());
    // The release pipeline publishes the version tag with a `v` prefix, and that is the
    // reference a control-managed core derives from its own image.
    assert!(validate_release("0.2.0", "img:v0.2.0").is_ok());
    assert!(validate_release("0.2.0", "img:v0.3.0").is_err());
    // A local image id names exact bytes, which is what control registers for itself.
    assert!(
        validate_release(
            "0.2.0",
            "sha256:1a51eea6fb9d15125d66df74727320de17531ec72b395e47b37c73740da861d4"
        )
        .is_ok()
    );
    assert!(validate_release("latest", "img:latest").is_err());
    assert!(validate_release("0.2.0", " ").is_err());
    assert!(validate_release("0.2.0/../x", "img:0.2.0").is_err());
}

#[test]
fn placement_pins_a_registered_tag_but_leaves_an_image_id_alone() {
    let mut release = ReleaseRow {
        version: "0.3.0".to_string(),
        image: "ghcr.io/ivan/hikari:v0.3.0".to_string(),
        image_digest: None,
        protocol_min: 1,
        protocol_max: 1,
        config_schema_min: 1,
        config_schema_max: 1,
        features: json!([]),
        build: json!({}),
        registered_at: 0,
    };
    assert_eq!(
        placed_image(&release, &release.image.clone()),
        "ghcr.io/ivan/hikari:v0.3.0"
    );
    release.image_digest = Some("sha256:abc".to_string());
    assert_eq!(
        placed_image(&release, "ghcr.io/ivan/hikari:v0.3.0"),
        "ghcr.io/ivan/hikari@sha256:abc"
    );
    // An image id already names its bytes; a recorded digest must not rewrite it into a
    // repository reference the local store cannot resolve.
    let id = "sha256:1a51eea6fb9d15125d66df74727320de17531ec72b395e47b37c73740da861d4";
    assert_eq!(placed_image(&release, id), id);
}

#[test]
fn weights_are_bounded() {
    assert!(validate_weight(0).is_ok());
    assert!(validate_weight(100).is_ok());
    assert!(validate_weight(101).is_err());
    assert!(validate_weight(-1).is_err());
}

#[test]
fn deadlines_parse_rfc3339() {
    assert_eq!(
        parse_deadline("2026-12-05T00:00:00Z").expect("deadline"),
        1_796_428_800
    );
    assert!(parse_deadline("tomorrow").is_err());
}

#[derive(Clone)]
struct FakeContainer {
    id: String,
    name: String,
    instance: String,
    version: String,
    ipv4: String,
    state: String,
}

struct FakeDocker {
    endpoint: String,
    containers: Arc<StdMutex<Vec<FakeContainer>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for FakeDocker {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn start_fake_docker() -> FakeDocker {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind docker");
    let endpoint = format!("tcp://{}", listener.local_addr().expect("address"));
    let containers = Arc::new(StdMutex::new(Vec::new()));
    let shared = containers.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let containers = shared.clone();
            tokio::spawn(async move {
                let _ = serve_docker(socket, containers).await;
            });
        }
    });
    FakeDocker {
        endpoint,
        containers,
        handle,
    }
}

async fn serve_docker(
    mut socket: tokio::net::TcpStream,
    containers: Arc<StdMutex<Vec<FakeContainer>>>,
) -> std::io::Result<()> {
    let mut raw = Vec::new();
    let mut buffer = [0_u8; 4096];
    let mut content_length = 0_usize;
    loop {
        let read = socket.read(&mut buffer).await?;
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
    let text = String::from_utf8_lossy(&raw).into_owned();
    let head_end = text.find("\r\n\r\n").unwrap_or(text.len());
    let head = &text[..head_end];
    let body = text.get(head_end + 4..).unwrap_or_default();
    let mut request_line = head.lines().next().unwrap_or_default().split_whitespace();
    let method = request_line.next().unwrap_or_default();
    let path = request_line.next().unwrap_or_default();
    let (status, payload) = docker_route(method, path, body, &containers);
    let response = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    socket.write_all(response.as_bytes()).await?;
    socket.shutdown().await
}

fn docker_route(
    method: &str,
    path: &str,
    body: &str,
    containers: &Arc<StdMutex<Vec<FakeContainer>>>,
) -> (u16, String) {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    match (method, path) {
        ("POST", "/containers/create") => {
            let value: Value = serde_json::from_str(body).unwrap_or_else(|_| json!({}));
            let id = format!("ctr-{}", nanoid::nanoid!(8));
            let name = query
                .split('&')
                .find_map(|pair| pair.strip_prefix("name="))
                .map(|raw| urlencoding::decode(raw).map(|value| value.into_owned()))
                .transpose()
                .ok()
                .flatten()
                .unwrap_or_default();
            containers.lock().expect("containers").push(
                FakeContainer {
                    id: id.clone(),
                    name,
                    instance: value["Labels"]["hikari.instance"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    version: value["Labels"]["hikari.version"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    ipv4: value["NetworkingConfig"]["EndpointsConfig"]["hikari-edge"]["IPAMConfig"]
                        ["IPv4Address"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    state: "created".to_string(),
                },
            );
            (201, json!({ "Id": id }).to_string())
        }
        ("POST", path) if path.starts_with("/networks/") => (200, "{}".to_string()),
        ("POST", path) if path.ends_with("/start") => {
            let id = container_id(path);
            set_container_state(containers, id, "running");
            (204, String::new())
        }
        ("POST", path) if path.ends_with("/stop") => {
            let id = container_id(path);
            set_container_state(containers, id, "exited");
            (204, String::new())
        }
        ("DELETE", path) if path.starts_with("/containers/") => {
            let id = container_id(path);
            containers
                .lock()
                .expect("containers")
                .retain(|container| container.id != id);
            (204, String::new())
        }
        ("GET", "/containers/json") => {
            let list: Vec<Value> = containers
                .lock()
                .expect("containers")
                .iter()
                .map(container_json)
                .collect();
            (200, Value::Array(list).to_string())
        }
        ("GET", path) if path.ends_with("/json") => {
            let id = container_id(path);
            let containers = containers.lock().expect("containers");
            match containers.iter().find(|container| container.id == id) {
                Some(container) => (200, inspect_json(container).to_string()),
                None => (404, json!({ "message": "no such container" }).to_string()),
            }
        }
        _ => (404, json!({ "message": "not found" }).to_string()),
    }
}

fn container_id(path: &str) -> String {
    path.split('/').nth(2).unwrap_or_default().to_string()
}

fn set_container_state(containers: &Arc<StdMutex<Vec<FakeContainer>>>, id: String, state: &str) {
    if let Some(container) = containers
        .lock()
        .expect("containers")
        .iter_mut()
        .find(|container| container.id == id)
    {
        container.state = state.to_string();
    }
}

fn container_json(container: &FakeContainer) -> Value {
    json!({
        "Id": container.id,
        "Names": [format!("/{}", container.name)],
        "State": container.state,
        "Labels": {
            "hikari.core": "1",
            "hikari.instance": container.instance,
            "hikari.version": container.version,
        },
        "NetworkSettings": { "Networks": { "hikari-edge": { "IPAddress": container.ipv4 } } },
    })
}

fn inspect_json(container: &FakeContainer) -> Value {
    json!({
        "Id": container.id,
        "Name": format!("/{}", container.name),
        "State": { "Status": container.state },
        "Config": { "Labels": {
            "hikari.core": "1",
            "hikari.instance": container.instance,
            "hikari.version": container.version,
        } },
        "NetworkSettings": { "Networks": { "hikari-edge": { "IPAddress": container.ipv4 } } },
    })
}

struct FakeCaddy {
    socket: PathBuf,
    loads: Arc<StdMutex<Vec<Value>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for FakeCaddy {
    fn drop(&mut self) {
        self.handle.abort();
        let _ = std::fs::remove_file(&self.socket);
    }
}

async fn start_fake_caddy() -> FakeCaddy {
    let socket = std::env::temp_dir().join(format!(
        "hikari-caddy-fleet-{}-{}.sock",
        std::process::id(),
        nanoid::nanoid!(6)
    ));
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).expect("bind caddy admin");
    let loads = Arc::new(StdMutex::new(Vec::new()));
    let shared = loads.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let loads = shared.clone();
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buffer = [0_u8; 4096];
                let mut content_length = 0_usize;
                loop {
                    let read = match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => read,
                    };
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
                            let body = text.get(head_end + 4..).unwrap_or_default();
                            if let Ok(value) = serde_json::from_str::<Value>(body) {
                                loads.lock().expect("loads").push(value);
                            }
                            break;
                        }
                    }
                }
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await;
                let _ = stream.shutdown().await;
            });
        }
    });
    FakeCaddy {
        socket,
        loads,
        handle,
    }
}

fn fleet_config(state_root: PathBuf) -> FleetConfig {
    FleetConfig {
        state_root,
        edge_network: "hikari-edge".to_string(),
        control_network: "hikari-core-control".to_string(),
        edge_subnet: Ipv4Subnet::parse("172.31.240.0/24").expect("subnet"),
        ip_start: "172.31.240.10".parse().expect("ip"),
        control_url: "http://control:8787".to_string(),
        control_token: None,
        compose_project: None,
        host_id: "test-host".to_string(),
        placement_id: "docker-local".to_string(),
        prune_grace_secs: 0,
        max_replicas: 4,
    }
}

/// Opens the isolated test database, or `None` when this machine has none configured.
///
/// An unset `TAVILY_TEST_PG_URL` is the documented skip: the suite still runs everywhere.
/// A configured but broken database is not a skip — swallowing that error turned the only
/// coverage of deploy, rollback and prune into a green no-op in CI.
async fn test_pool() -> Option<PgPool> {
    let Some(base) = std::env::var("TAVILY_TEST_PG_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
    else {
        println!("postgresql test: skipped (TAVILY_TEST_PG_URL unset)");
        return None;
    };
    let url = crate::test_database_url_with_isolation(&base);
    crate::ensure_test_database(&url).await;
    let pool = PgPool::connect(&url)
        .await
        .unwrap_or_else(|error| panic!("connect isolated test database: {error}"));
    sqlx::query("DELETE FROM control.core_instances")
        .execute(&pool)
        .await
        .expect("clear control.core_instances");
    sqlx::query("DELETE FROM control.core_releases")
        .execute(&pool)
        .await
        .expect("clear control.core_releases");
    // An open deployment blocks every later cutover, so a leftover from an interrupted run
    // would turn an unrelated test into a false failure.
    sqlx::query("DELETE FROM control.core_deployments")
        .execute(&pool)
        .await
        .expect("clear control.core_deployments");
    Some(pool)
}

fn core_route(config: &Value) -> &Value {
    config
        .pointer("/apps/http/servers/edge/routes")
        .and_then(Value::as_array)
        .and_then(|routes| {
            routes
                .iter()
                .find(|route| route["@id"] == "core-data-plane")
        })
        .expect("core route")
}

#[tokio::test]
async fn fleet_manages_weights_drain_rollback_and_prune_with_fake_providers() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let docker = start_fake_docker().await;
    let caddy = start_fake_caddy().await;
    let state_root = tempfile::tempdir().expect("state root");
    let base_config = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ops/caddy/bootstrap.json");
    let fleet = Fleet::for_tests(
        pool.clone(),
        fleet_config(state_root.path().to_path_buf()),
        DockerClient::from_host(&docker.endpoint).expect("docker client"),
        CaddyClient::new(caddy.socket.clone(), base_config),
    );

    fleet
        .register_release(ReleaseRequest {
            version: "0.2.0".to_string(),
            image: "hikari:0.2.0".to_string(),
            image_digest: None,
            protocol_min: 1,
            protocol_max: 1,
            config_schema_min: 1,
            config_schema_max: 1,
            features: Vec::new(),
            build: None,
        })
        .await
        .expect("register release");
    let deployed = fleet
        .deploy(DeployRequest {
            version: "0.2.0".to_string(),
            image: "hikari:0.2.0".to_string(),
            replicas: 2,
            weight: 0,
        })
        .await
        .expect("deploy");
    assert_eq!(deployed.len(), 2);
    assert_eq!(deployed[0].state, "running");
    assert_eq!(
        deployed[0].data_endpoint.as_deref(),
        Some("172.31.240.10:8787")
    );
    assert_eq!(
        deployed[1].data_endpoint.as_deref(),
        Some("172.31.240.11:8787")
    );
    assert_eq!(docker.containers.lock().expect("containers").len(), 2);
    let empty = caddy
        .loads
        .lock()
        .expect("loads")
        .last()
        .cloned()
        .expect("load");
    assert_eq!(core_route(&empty)["handle"][1]["status_code"], 503);

    let first = deployed[0].instance_id.clone();
    let weighted = fleet
        .set_weights(WeightsRequest {
            weights: BTreeMap::from([(first.clone(), 100)]),
        })
        .await
        .expect("weights");
    assert_eq!(weighted[0].weight, 100);
    let loaded = caddy
        .loads
        .lock()
        .expect("loads")
        .last()
        .cloned()
        .expect("load");
    let proxy = core_route(&loaded)["handle"]
        .as_array()
        .and_then(|handlers| {
            handlers
                .iter()
                .find(|handler| handler["handler"] == "reverse_proxy")
        })
        .expect("reverse proxy handler");
    assert_eq!(proxy["upstreams"].as_array().map(Vec::len), Some(10));
    assert!(
        fleet
            .set_weights(WeightsRequest {
                weights: BTreeMap::from([(first.clone(), 101)]),
            })
            .await
            .is_err()
    );

    let drained = fleet
        .drain(DrainRequest {
            instance_id: first.clone(),
            reason: Some("rollout".to_string()),
            deadline: Some("2026-12-05T00:00:00Z".to_string()),
            force: false,
        })
        .await
        .expect("drain");
    assert_eq!(drained.instance.weight, 0);
    assert_eq!(drained.instance.desired_state, "draining");
    assert!(!drained.drain_delivered);

    fleet
        .register_release(ReleaseRequest {
            version: "0.3.0".to_string(),
            image: "hikari:0.3.0".to_string(),
            image_digest: None,
            protocol_min: 1,
            protocol_max: 1,
            config_schema_min: 1,
            config_schema_max: 1,
            features: Vec::new(),
            build: None,
        })
        .await
        .expect("register newer release");
    let newer = fleet
        .deploy(DeployRequest {
            version: "0.3.0".to_string(),
            image: "hikari:0.3.0".to_string(),
            replicas: 1,
            weight: 0,
        })
        .await
        .expect("deploy newer");
    fleet
        .set_weights(WeightsRequest {
            weights: BTreeMap::from([(newer[0].instance_id.clone(), 100)]),
        })
        .await
        .expect("promote newer");
    let rolled_back = fleet
        .rollback(RollbackRequest {
            version: "0.2.0".to_string(),
        })
        .await
        .expect("rollback");
    let old_weights: Vec<i32> = rolled_back
        .iter()
        .filter(|row| row.version == "0.2.0" && row.desired_state == "active")
        .map(|row| row.weight)
        .collect();
    assert_eq!(old_weights, vec![100]);
    assert_eq!(
        rolled_back
            .iter()
            .find(|row| row.version == "0.3.0")
            .expect("newer row")
            .weight,
        0
    );

    // A stopped, drained instance past the grace period is pruned with its container.
    let victim = newer[0].instance_id.clone();
    {
        let mut containers = docker.containers.lock().expect("containers");
        if let Some(container) = containers.iter_mut().find(|c| c.instance == victim) {
            container.state = "exited".to_string();
        }
    }
    sqlx::query(
        // Retired plus a recorded heartbeat is what the prune demands as proof: the row
        // must show a deliberate stop and one acknowledged, empty spool report.
        "UPDATE control.core_instances SET state = 'stopped', desired_state = 'retired', \
         weight = 0, updated_at = 0, last_heartbeat = 1_796_428_800 \
         WHERE instance_id = $1",
    )
    .bind(&victim)
    .execute(&pool)
    .await
    .expect("mark stopped");
    let pruned = fleet.prune().await.expect("prune");
    assert!(pruned.pruned.contains(&victim), "{:?}", pruned.pruned);
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM control.core_instances WHERE instance_id = $1")
            .bind(&victim)
            .fetch_one(&pool)
            .await
            .expect("count");
    assert_eq!(remaining, 0);
    assert!(
        !docker
            .containers
            .lock()
            .expect("containers")
            .iter()
            .any(|container| container.instance == victim)
    );

    // Reconcile marks an instance whose container vanished as stopped and leaves an
    // unknown labeled container untouched.
    let active = rolled_back
        .iter()
        .find(|row| row.version == "0.2.0" && row.weight == 100)
        .expect("active old instance")
        .instance_id
        .clone();
    docker
        .containers
        .lock()
        .expect("containers")
        .retain(|container| container.instance != active);
    let report = fleet.reconcile().await.expect("reconcile");
    assert!(report.missing.contains(&active), "{:?}", report.missing);
    let state: String =
        sqlx::query_scalar("SELECT state FROM control.core_instances WHERE instance_id = $1")
            .bind(&active)
            .fetch_one(&pool)
            .await
            .expect("state");
    assert_eq!(state, "stopped");

    pool.close().await;
}

/// A zero the core reported before the drain opened is a serving-phase reading, not proof.
///
/// The window is what makes the counter an observation: without it a hung core that was
/// empty an hour before the drain would hand prune a proof the registry never received.
#[test]
fn a_zero_from_before_the_drain_window_is_not_a_drain_observation() {
    let mut row = instance_row("inst-a", "1.0.0", "draining");
    row.draining_started_at = Some(2_000);
    assert!(!zero_observed_after_drain(&row, 1_999));
    assert!(zero_observed_after_drain(&row, 2_000));
    // A row with no window predates the drain timeline; its counters belong to another
    // phase and cannot be read as an observation either.
    row.draining_started_at = None;
    assert!(!zero_observed_after_drain(&row, 5_000));
}

/// Auto-advance ends only by failure, a timeout, or an explicit rollback. A warm-up that
/// never finishes has to terminalize the record and put the source back in front of the
/// pool, or the site stays on a half-placed version forever.
#[tokio::test]
async fn a_warm_up_that_never_finishes_fails_the_deployment_and_restores_the_source() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let docker = start_fake_docker().await;
    let caddy = start_fake_caddy().await;
    let state_root = tempfile::tempdir().expect("state root");
    let base_config = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ops/caddy/bootstrap.json");
    let fleet = Fleet::for_tests(
        pool.clone(),
        fleet_config(state_root.path().to_path_buf()),
        DockerClient::from_host(&docker.endpoint).expect("docker client"),
        CaddyClient::new(caddy.socket.clone(), base_config),
    );
    for version in ["0.1.0", "0.2.0"] {
        fleet
            .register_release(ReleaseRequest {
                version: version.to_string(),
                image: format!("hikari:{version}"),
                image_digest: None,
                protocol_min: default_protocol(),
                protocol_max: default_protocol(),
                config_schema_min: default_schema(),
                config_schema_max: default_schema(),
                features: Vec::new(),
                build: None,
            })
            .await
            .expect("register release");
    }
    insert_instance(
        &pool,
        "0.1.0-a",
        "0.1.0",
        None,
        "active",
        100,
        "running",
        Some("172.31.240.20:8787"),
    )
    .await;
    insert_deployment(&pool, "dep-warm", "0.1.0", "0.2.0", "warming").await;
    // The target never leaves `created`: it can never report ready.
    insert_instance(
        &pool,
        "0.2.0-a",
        "0.2.0",
        Some("dep-warm"),
        "active",
        0,
        "created",
        Some("172.31.240.10:8787"),
    )
    .await;
    // Age the record past the warm-up window instead of waiting it out.
    sqlx::query("UPDATE control.core_deployments SET created_at = $2 WHERE deployment_id = $1")
        .bind("dep-warm")
        .bind(now_ts() - 100_000)
        .execute(&pool)
        .await
        .expect("age the deployment");

    let (outcome, reason) = tick(&fleet).await;
    assert_eq!(
        outcome, "failed",
        "a warm-up that never finishes must terminalize the record"
    );
    assert!(
        reason.contains("warm-up timeout"),
        "unexpected failure reason: {reason}"
    );
    assert_eq!(
        instance_weight(&pool, "0.1.0-a").await,
        100,
        "the source must own the pool again"
    );
    assert_eq!(
        instance_weight(&pool, "0.2.0-a").await,
        0,
        "the version that never warmed up must not keep a share"
    );

    pool.close().await;
}
fn instance_row(instance_id: &str, version: &str, desired_state: &str) -> InstanceRow {
    InstanceRow {
        instance_id: instance_id.to_string(),
        version: version.to_string(),
        image: format!("hikari:{version}"),
        placement_id: "docker-local".to_string(),
        host_id: "test-host".to_string(),
        runtime_ref: None,
        data_endpoint: None,
        desired_state: desired_state.to_string(),
        weight: 0,
        state: "stopped".to_string(),
        config_revision: 0,
        inflight: 0,
        spool_unacked: 0,
        last_heartbeat: None,
        drain_deadline: None,
        created_at: 0,
        updated_at: 0,
        deployment_id: None,
        draining_started_at: None,
        spool_zero_at: None,
        cleanup_blocked_at: None,
        spool_dropped_total: 0,
        spool_bytes: 0,
        spool_oldest_unacked_at: None,
        spool_attached: None,
        drain_forced: false,
    }
}

fn release_row(version: &str) -> ReleaseRow {
    ReleaseRow {
        version: version.to_string(),
        image: format!("hikari:{version}"),
        image_digest: None,
        protocol_min: default_protocol(),
        protocol_max: default_protocol(),
        config_schema_min: default_schema(),
        config_schema_max: default_schema(),
        features: json!([]),
        build: json!({}),
        registered_at: 0,
    }
}

/// A fleet with no storage: the lazily connected pool never opens a connection, so
/// provider and drain-proof tests need no PostgreSQL.
fn offline_fleet(state_root: PathBuf, token: Option<&str>) -> Fleet {
    let pool = PgPool::connect_lazy("postgres://hikari@127.0.0.1:1/hikari").expect("lazy pool");
    let mut config = fleet_config(state_root);
    config.control_token = token.map(str::to_owned);
    Fleet::for_tests(
        pool,
        config,
        DockerClient::from_host("tcp://127.0.0.1:1").expect("docker client"),
        CaddyClient::new(
            PathBuf::from("/tmp/hikari-caddy-probe.sock"),
            PathBuf::from("/tmp/hikari-caddy-probe.json"),
        ),
    )
}

struct FakeStatus {
    endpoint: String,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for FakeStatus {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn start_fake_core_status(unacked: u64, attached: bool) -> FakeStatus {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind status");
    let endpoint = listener.local_addr().expect("address").to_string();
    let handle = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut raw = Vec::new();
            let mut buffer = [0_u8; 512];
            while let Ok(read) = socket.read(&mut buffer).await {
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&buffer[..read]);
                if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let body = json!({
                "protocol_version": PROTOCOL_VERSION,
                "instance_id": "probe",
                "state": "running",
                "ready": true,
                "spool": {
                    "attached": attached,
                    "bytes": 0,
                    "unacked_events": unacked,
                    "last_ack_seq": 0,
                    "dropped_total": 0,
                },
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    FakeStatus { endpoint, handle }
}

#[test]
fn release_ranges_must_intersect_control_versions() {
    assert!(ensure_range_intersects_control(1, 1, 1, 1).is_ok());
    assert!(ensure_range_intersects_control(1, 4, 1, 3).is_ok());

    let error = ensure_range_intersects_control(2, 5, 1, 1).expect_err("protocol gap");
    assert_eq!(error.code(), "incompatible_version");
    assert_eq!(error.status(), StatusCode::CONFLICT);

    let error = ensure_range_intersects_control(1, 1, 3, 9).expect_err("schema gap");
    assert_eq!(error.code(), "invalid_payload");
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);

    let error = ensure_range_intersects_control(0, 1, 1, 1).expect_err("min");
    assert_eq!(error.code(), "invalid_payload");
    let error = ensure_range_intersects_control(3, 2, 1, 1).expect_err("order");
    assert_eq!(error.code(), "invalid_payload");
}

#[test]
fn stored_releases_are_rechecked_against_control_versions() {
    assert!(ensure_release_compatible(&release_row("0.2.0")).is_ok());

    let mut stale = release_row("0.3.0");
    stale.protocol_min = default_protocol() + 1;
    stale.protocol_max = default_protocol() + 2;
    assert_eq!(
        ensure_release_compatible(&stale)
            .expect_err("stale protocol")
            .code(),
        "incompatible_version"
    );

    let mut stale = release_row("0.4.0");
    stale.config_schema_min = default_schema() + 1;
    stale.config_schema_max = default_schema() + 2;
    assert_eq!(
        ensure_release_compatible(&stale)
            .expect_err("stale schema")
            .code(),
        "invalid_payload"
    );
}

#[test]
fn state_dir_names_are_validated_before_removal() {
    assert!(state_dir_name_is_safe("0.2.0-abcd1234"));
    assert!(!state_dir_name_is_safe(""));
    assert!(!state_dir_name_is_safe("../../etc"));
    assert!(!state_dir_name_is_safe("sub/dir"));
    assert!(!state_dir_name_is_safe(
        &"x".repeat(MAX_INSTANCE_ID_LEN + 1)
    ));
}

#[test]
fn only_a_final_drained_heartbeat_acknowledges_the_spool() {
    let mut retired = instance_row("i-1", "0.2.0", "retired");
    retired.last_heartbeat = Some(1_796_428_800);
    // Rows that predate the drain window keep working on their counters alone.
    assert!(final_heartbeat_ack_proves_drained(&retired));

    // Once the window exists, only a zero recorded inside it counts.
    retired.draining_started_at = Some(1_796_428_700);
    retired.spool_zero_at = Some(1_796_428_800);
    assert!(final_heartbeat_ack_proves_drained(&retired));

    // A zero observed before the drain began belongs to the serving phase.
    retired.spool_zero_at = Some(1_796_428_600);
    assert!(!final_heartbeat_ack_proves_drained(&retired));

    // No recorded zero inside the window is no proof either.
    retired.spool_zero_at = None;
    assert!(!final_heartbeat_ack_proves_drained(&retired));
    retired.spool_zero_at = Some(1_796_428_800);

    retired.spool_unacked = 1;
    assert!(!final_heartbeat_ack_proves_drained(&retired));

    retired.spool_unacked = 0;
    retired.last_heartbeat = None;
    assert!(!final_heartbeat_ack_proves_drained(&retired));

    let mut active = instance_row("i-2", "0.2.0", "active");
    active.last_heartbeat = Some(1_796_428_800);
    assert!(
        !final_heartbeat_ack_proves_drained(&active),
        "an instance that vanished while active is not an acknowledgement"
    );
}

#[test]
fn a_console_drained_instance_acknowledges_its_own_drain() {
    // Console drains leave `desired_state = draining`; only the internal retire path
    // sets `retired`, and a stopped instance has no reachable data endpoint, so
    // requiring `retired` would make console prune impossible for its own rows.
    let mut drained = instance_row("i-3", "0.2.0", "draining");
    drained.last_heartbeat = Some(1_796_428_800);
    drained.draining_started_at = Some(1_796_428_700);
    drained.spool_zero_at = Some(1_796_428_800);
    assert!(final_heartbeat_ack_proves_drained(&drained));

    // Without a zero recorded inside the window it is still unproven.
    drained.spool_zero_at = None;
    assert!(!final_heartbeat_ack_proves_drained(&drained));

    // A serving instance is never an acknowledgement, window or not.
    let mut active = instance_row("i-4", "0.2.0", "active");
    active.last_heartbeat = Some(1_796_428_800);
    active.draining_started_at = Some(1_796_428_700);
    active.spool_zero_at = Some(1_796_428_800);
    assert!(!final_heartbeat_ack_proves_drained(&active));
}

#[tokio::test]
async fn status_probe_reports_the_live_spool_state() {
    let state_root = tempfile::tempdir().expect("state root");
    let fleet = offline_fleet(state_root.path().to_path_buf(), Some("probe-token"));
    let mut row = instance_row("i-1", "0.2.0", "active");

    let drained = start_fake_core_status(0, true).await;
    row.data_endpoint = Some(drained.endpoint.clone());
    assert_eq!(fleet.probe_spool(&row).await, SpoolProbe::Drained);

    let residual = start_fake_core_status(4, true).await;
    row.data_endpoint = Some(residual.endpoint.clone());
    assert_eq!(fleet.probe_spool(&row).await, SpoolProbe::Residual(4));

    let detached = start_fake_core_status(0, false).await;
    row.data_endpoint = Some(detached.endpoint.clone());
    assert_eq!(fleet.probe_spool(&row).await, SpoolProbe::Residual(0));

    row.data_endpoint = Some("127.0.0.1:1".to_string());
    assert_eq!(fleet.probe_spool(&row).await, SpoolProbe::Unavailable);
    row.data_endpoint = None;
    assert_eq!(fleet.probe_spool(&row).await, SpoolProbe::Unavailable);

    let tokenless = offline_fleet(state_root.path().to_path_buf(), None);
    row.data_endpoint = Some(drained.endpoint.clone());
    assert_eq!(tokenless.probe_spool(&row).await, SpoolProbe::Unavailable);
}

#[tokio::test]
async fn prune_proof_requires_evidence() {
    let state_root = tempfile::tempdir().expect("state root");
    let fleet = offline_fleet(state_root.path().to_path_buf(), Some("probe-token"));

    let mut active = instance_row("i-1", "0.2.0", "active");
    active.last_heartbeat = Some(1_796_428_800);
    assert_eq!(
        fleet.spool_drain_proof(&active).await,
        SpoolDrainProof::Unknown
    );

    let mut retired = instance_row("i-2", "0.2.0", "retired");
    retired.last_heartbeat = Some(1_796_428_800);
    assert_eq!(
        fleet.spool_drain_proof(&retired).await,
        SpoolDrainProof::FinalHeartbeatAck,
        "a row that predates the drain window falls back to its counters"
    );

    // With a window, a zero outside it proves nothing.
    retired.draining_started_at = Some(1_796_428_700);
    assert_eq!(
        fleet.spool_drain_proof(&retired).await,
        SpoolDrainProof::Unknown,
        "the drain window never observed a zero"
    );
    retired.spool_zero_at = Some(1_796_428_800);
    assert_eq!(
        fleet.spool_drain_proof(&retired).await,
        SpoolDrainProof::FinalHeartbeatAck
    );

    let drained = start_fake_core_status(0, true).await;
    let mut probed = instance_row("i-3", "0.2.0", "active");
    probed.data_endpoint = Some(drained.endpoint.clone());
    assert_eq!(
        fleet.spool_drain_proof(&probed).await,
        SpoolDrainProof::StatusFastPath,
        "a live empty spool on a row without a drain window is accepted"
    );

    // Once the window exists, an empty spool that the window never observed as zero
    // is not proof: the instance may have emptied before the drain began.
    probed.draining_started_at = Some(1_796_428_700);
    assert_eq!(
        fleet.spool_drain_proof(&probed).await,
        SpoolDrainProof::Unknown,
        "the drain window never observed a zero"
    );
    probed.spool_zero_at = Some(1_796_428_800);
    assert_eq!(
        fleet.spool_drain_proof(&probed).await,
        SpoolDrainProof::StatusFastPath
    );

    let residual = start_fake_core_status(3, true).await;
    probed.data_endpoint = Some(residual.endpoint.clone());
    assert_eq!(
        fleet.spool_drain_proof(&probed).await,
        SpoolDrainProof::Unknown,
        "residual spool events must never count as drained"
    );
}

async fn insert_stopped_instance(
    pool: &PgPool,
    instance_id: &str,
    version: &str,
    desired_state: &str,
    data_endpoint: Option<&str>,
    last_heartbeat: Option<i64>,
) {
    sqlx::query(
        "INSERT INTO control.core_instances \
         (instance_id, version, image, placement_id, host_id, runtime_ref, data_endpoint, \
          desired_state, weight, state, config_revision, inflight, spool_unacked, \
          last_heartbeat, drain_deadline, created_at, updated_at) \
         VALUES ($1, $2, $3, 'docker-local', 'test-host', NULL, $4, $5, 0, 'stopped', \
                 0, 0, 0, $6, NULL, 0, 0)",
    )
    .bind(instance_id)
    .bind(version)
    .bind(format!("hikari:{version}"))
    .bind(data_endpoint)
    .bind(desired_state)
    .bind(last_heartbeat)
    .execute(pool)
    .await
    .expect("insert instance");
}

#[tokio::test]
async fn prune_keeps_an_unproven_instance_and_removes_acknowledged_ones() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let docker = start_fake_docker().await;
    let caddy = start_fake_caddy().await;
    let state_root = tempfile::tempdir().expect("state root");
    let base_config = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ops/caddy/bootstrap.json");
    let mut config = fleet_config(state_root.path().to_path_buf());
    config.control_token = Some("probe-token".to_string());
    let fleet = Fleet::for_tests(
        pool.clone(),
        config,
        DockerClient::from_host(&docker.endpoint).expect("docker client"),
        CaddyClient::new(caddy.socket.clone(), base_config),
    );
    fleet
        .register_release(ReleaseRequest {
            version: "0.2.0".to_string(),
            image: "hikari:0.2.0".to_string(),
            image_digest: None,
            protocol_min: default_protocol(),
            protocol_max: default_protocol(),
            config_schema_min: default_schema(),
            config_schema_max: default_schema(),
            features: Vec::new(),
            build: None,
        })
        .await
        .expect("register release");

    let live = start_fake_core_status(0, true).await;
    for (instance_id, desired_state, data_endpoint, heartbeat) in [
        ("0.2.0-unknown", "active", None, None),
        ("0.2.0-acked", "retired", None, Some(1_796_428_800)),
        ("0.2.0-probed", "active", Some(live.endpoint.as_str()), None),
    ] {
        insert_stopped_instance(
            &pool,
            instance_id,
            "0.2.0",
            desired_state,
            data_endpoint,
            heartbeat,
        )
        .await;
        let dir = state_root.path().join(instance_id);
        std::fs::create_dir_all(&dir).expect("state dir");
        std::fs::write(dir.join("spool.log"), b"unacked").expect("spool file");
    }

    let report = fleet.prune().await.expect("prune");
    assert_eq!(
        report.retained,
        vec!["0.2.0-unknown".to_string()],
        "{report:?}"
    );
    assert!(
        !report.pruned.contains(&"0.2.0-unknown".to_string()),
        "an unproven spool keeps the row that explains it: {report:?}"
    );
    assert!(
        state_root.path().join("0.2.0-unknown").exists(),
        "an unproven spool must keep its state directory"
    );
    assert!(!state_root.path().join("0.2.0-acked").exists());
    assert!(!state_root.path().join("0.2.0-probed").exists());
    let blocked: Option<i64> = sqlx::query_scalar(
        "SELECT cleanup_blocked_at FROM control.core_instances WHERE instance_id = $1",
    )
    .bind("0.2.0-unknown")
    .fetch_one(&pool)
    .await
    .expect("blocked_at");
    assert!(blocked.is_some(), "the refusal must be recorded on the row");
    let remaining: Vec<String> =
        sqlx::query_scalar("SELECT instance_id FROM control.core_instances WHERE version = $1")
            .bind("0.2.0")
            .fetch_all(&pool)
            .await
            .expect("remaining rows");
    assert_eq!(
        remaining,
        vec!["0.2.0-unknown".to_string()],
        "the sweep removes only the instances it could prove drained"
    );
    pool.close().await;
}

/// The console's per-instance prune is the only operation that deletes evidence, and it
/// must refuse without a drain proof instead of trusting the last reported counter.
#[tokio::test]
async fn console_prune_refuses_an_instance_without_a_drain_proof() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let docker = start_fake_docker().await;
    let caddy = start_fake_caddy().await;
    let state_root = tempfile::tempdir().expect("state root");
    let base_config = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ops/caddy/bootstrap.json");
    let fleet = Fleet::for_tests(
        pool.clone(),
        fleet_config(state_root.path().to_path_buf()),
        DockerClient::from_host(&docker.endpoint).expect("docker client"),
        CaddyClient::new(caddy.socket.clone(), base_config),
    );
    fleet
        .register_release(ReleaseRequest {
            version: "0.2.0".to_string(),
            image: "hikari:0.2.0".to_string(),
            image_digest: None,
            protocol_min: default_protocol(),
            protocol_max: default_protocol(),
            config_schema_min: default_schema(),
            config_schema_max: default_schema(),
            features: Vec::new(),
            build: None,
        })
        .await
        .expect("register release");
    // No heartbeat and no reachable core: the spool state is unknown, so the instance is
    // stopped and past the grace period but still not provable.
    insert_stopped_instance(&pool, "0.2.0-blocked", "0.2.0", "active", None, None).await;
    let dir = state_root.path().join("0.2.0-blocked");
    std::fs::create_dir_all(&dir).expect("state dir");
    std::fs::write(dir.join("spool.log"), b"unacked").expect("spool file");

    let report = fleet
        .prune_instances(&["0.2.0-blocked".to_string()])
        .await
        .expect("prune_instances");
    assert_eq!(
        report.retained,
        vec!["0.2.0-blocked".to_string()],
        "{report:?}"
    );
    assert!(report.pruned.is_empty(), "{report:?}");
    assert!(
        dir.exists(),
        "an unproven spool must keep its state directory"
    );
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM control.core_instances WHERE instance_id = $1")
            .bind("0.2.0-blocked")
            .fetch_one(&pool)
            .await
            .expect("count");
    assert_eq!(remaining, 1, "a refused prune must not delete the row");
    let blocked_at: Option<i64> = sqlx::query_scalar(
        "SELECT cleanup_blocked_at FROM control.core_instances WHERE instance_id = $1",
    )
    .bind("0.2.0-blocked")
    .fetch_one(&pool)
    .await
    .expect("blocked_at");
    assert!(
        blocked_at.is_some(),
        "the refusal must be recorded on the row"
    );

    // An empty request is a caller error, not a silent no-op.
    let error = fleet
        .prune_instances(&[])
        .await
        .expect_err("empty prune request");
    assert_eq!(error.code(), "invalid_payload");
    pool.close().await;
}

/// Forced drain is the one action that interrupts in-flight work, so its reason is
/// mandatory and must be rejected before any state changes.
#[tokio::test]
async fn forced_drain_requires_a_reason() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let docker = start_fake_docker().await;
    let caddy = start_fake_caddy().await;
    let state_root = tempfile::tempdir().expect("state root");
    let base_config = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ops/caddy/bootstrap.json");
    let fleet = Fleet::for_tests(
        pool.clone(),
        fleet_config(state_root.path().to_path_buf()),
        DockerClient::from_host(&docker.endpoint).expect("docker client"),
        CaddyClient::new(caddy.socket.clone(), base_config),
    );
    fleet
        .register_release(ReleaseRequest {
            version: "0.2.0".to_string(),
            image: "hikari:0.2.0".to_string(),
            image_digest: None,
            protocol_min: default_protocol(),
            protocol_max: default_protocol(),
            config_schema_min: default_schema(),
            config_schema_max: default_schema(),
            features: Vec::new(),
            build: None,
        })
        .await
        .expect("register release");
    // Seeded once so the request can only fail on the reason: an absent instance would
    // fail with a different code and the guard would go untested. A rejected request
    // changes nothing, so the same row serves every case.
    insert_stopped_instance(&pool, "0.2.0-a", "0.2.0", "active", None, None).await;
    for reason in [None, Some(""), Some("   ")] {
        let error = fleet
            .drain(DrainRequest {
                instance_id: "0.2.0-a".to_string(),
                reason: reason.map(str::to_string),
                deadline: None,
                force: true,
            })
            .await
            .expect_err("forced drain without a reason");
        assert_eq!(error.code(), "invalid_payload", "reason {reason:?}");
        assert!(
            error.message().contains("reason"),
            "the refusal must name the missing reason: {}",
            error.message()
        );
    }
    pool.close().await;
}

#[tokio::test]
async fn incompatible_releases_are_rejected_at_register_and_at_promotion() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let docker = start_fake_docker().await;
    let caddy = start_fake_caddy().await;
    let state_root = tempfile::tempdir().expect("state root");
    let base_config = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ops/caddy/bootstrap.json");
    let fleet = Fleet::for_tests(
        pool.clone(),
        fleet_config(state_root.path().to_path_buf()),
        DockerClient::from_host(&docker.endpoint).expect("docker client"),
        CaddyClient::new(caddy.socket.clone(), base_config),
    );

    let error = fleet
        .register_release(ReleaseRequest {
            version: "9.0.0".to_string(),
            image: "hikari:9.0.0".to_string(),
            image_digest: None,
            protocol_min: 9,
            protocol_max: 9,
            config_schema_min: default_schema(),
            config_schema_max: default_schema(),
            features: Vec::new(),
            build: None,
        })
        .await
        .expect_err("protocol gap");
    assert_eq!(error.code(), "incompatible_version");
    let error = fleet
        .register_release(ReleaseRequest {
            version: "9.1.0".to_string(),
            image: "hikari:9.1.0".to_string(),
            image_digest: None,
            protocol_min: default_protocol(),
            protocol_max: default_protocol(),
            config_schema_min: 9,
            config_schema_max: 9,
            features: Vec::new(),
            build: None,
        })
        .await
        .expect_err("schema gap");
    assert_eq!(error.code(), "invalid_payload");

    // A release registered before a control upgrade stays stored; it must not be
    // deployed afterwards.
    sqlx::query(
        "INSERT INTO control.core_releases \
         (version, image, protocol_min, protocol_max, config_schema_min, \
          config_schema_max, features, build, registered_at) \
         VALUES ('0.5.0', 'hikari:0.5.0', 9, 9, 1, 1, '[]'::jsonb, '{}'::jsonb, 0)",
    )
    .execute(&pool)
    .await
    .expect("seed pre-upgrade release");
    let error = fleet
        .deploy(DeployRequest {
            version: "0.5.0".to_string(),
            image: "hikari:0.5.0".to_string(),
            replicas: 1,
            weight: 0,
        })
        .await
        .expect_err("stale protocol deploy");
    assert_eq!(error.code(), "incompatible_version");
    assert_eq!(
        docker.containers.lock().expect("containers").len(),
        0,
        "no container may be placed for an incompatible release"
    );

    sqlx::query(
        "INSERT INTO control.core_instances \
         (instance_id, version, image, placement_id, host_id, runtime_ref, data_endpoint, \
          desired_state, weight, state, config_revision, inflight, spool_unacked, \
          last_heartbeat, drain_deadline, created_at, updated_at) \
         VALUES ('0.5.0-1', '0.5.0', 'hikari:0.5.0', 'docker-local', 'test-host', NULL, \
                 '172.31.240.10:8787', 'active', 0, 'running', 0, 0, 0, NULL, NULL, 0, 0)",
    )
    .execute(&pool)
    .await
    .expect("seed stale instance");
    let error = fleet
        .set_weights(WeightsRequest {
            weights: BTreeMap::from([("0.5.0-1".to_string(), 100)]),
        })
        .await
        .expect_err("stale protocol promotion");
    assert_eq!(error.code(), "incompatible_version");
    // Draining (weight zero) stays allowed, so an operator can always pull traffic.
    let drained = fleet
        .set_weights(WeightsRequest {
            weights: BTreeMap::from([("0.5.0-1".to_string(), 0)]),
        })
        .await
        .expect("zero weight");
    assert_eq!(drained[0].weight, 0);
    pool.close().await;
}
/// Inserts one instance row with the lifecycle fields a cutover manipulates.
#[allow(clippy::too_many_arguments)]
async fn insert_instance(
    pool: &PgPool,
    instance_id: &str,
    version: &str,
    deployment_id: Option<&str>,
    desired_state: &str,
    weight: i32,
    state: &str,
    data_endpoint: Option<&str>,
) {
    let now = now_ts();
    sqlx::query(
        "INSERT INTO control.core_instances \
         (instance_id, version, image, placement_id, host_id, runtime_ref, data_endpoint, \
          desired_state, weight, state, config_revision, inflight, spool_unacked, \
          last_heartbeat, drain_deadline, created_at, updated_at, deployment_id) \
         VALUES ($1, $2, $3, 'docker-local', 'test-host', NULL, $4, $5, $6, $7, \
                 0, 0, 0, NULL, NULL, $8, $8, $9)",
    )
    .bind(instance_id)
    .bind(version)
    .bind(format!("hikari:{version}"))
    .bind(data_endpoint)
    .bind(desired_state)
    .bind(weight)
    .bind(state)
    .bind(now)
    .bind(deployment_id)
    .execute(pool)
    .await
    .expect("insert instance");
}

async fn insert_deployment(pool: &PgPool, deployment_id: &str, from: &str, to: &str, state: &str) {
    let now = now_ts();
    sqlx::query(
        "INSERT INTO control.core_deployments \
         (deployment_id, from_version, to_version, state, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $5)",
    )
    .bind(deployment_id)
    .bind(from)
    .bind(to)
    .bind(state)
    .bind(now)
    .execute(pool)
    .await
    .expect("insert deployment");
}

/// Runs one tick and flattens the result into something an assertion can name.
async fn tick(fleet: &Fleet) -> (String, String) {
    match fleet.advance_deployment().await.expect("deployment tick") {
        Tick::Idle => ("idle".to_string(), String::new()),
        Tick::Waiting { state, .. } => ("waiting".to_string(), state),
        Tick::Advanced { state, .. } => ("advanced".to_string(), state),
        Tick::Failed { reason, .. } => ("failed".to_string(), reason),
    }
}

async fn instance_weight(pool: &PgPool, instance_id: &str) -> i32 {
    sqlx::query_scalar("SELECT weight FROM control.core_instances WHERE instance_id = $1")
        .bind(instance_id)
        .fetch_one(pool)
        .await
        .expect("instance weight")
}

/// Releases the dwell gate the way an operator would: the timer is the only thing between
/// two stages, so the test moves it instead of sleeping out a minute.
async fn clear_dwell(pool: &PgPool) {
    sqlx::query("UPDATE control.core_deployments SET stage_not_before = NULL")
        .execute(pool)
        .await
        .expect("clear dwell");
}

/// The staged cutover is the heart of this feature: one decision per tick, the dwell gate
/// between stages, the per-stage weights, and a drain window before the record completes.
#[tokio::test]
async fn the_staged_cutover_walks_every_stage_and_drains_the_source() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let docker = start_fake_docker().await;
    let caddy = start_fake_caddy().await;
    let state_root = tempfile::tempdir().expect("state root");
    let base_config = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ops/caddy/bootstrap.json");
    let fleet = Fleet::for_tests(
        pool.clone(),
        fleet_config(state_root.path().to_path_buf()),
        DockerClient::from_host(&docker.endpoint).expect("docker client"),
        CaddyClient::new(caddy.socket.clone(), base_config),
    );
    for version in ["0.1.0", "0.2.0"] {
        fleet
            .register_release(ReleaseRequest {
                version: version.to_string(),
                image: format!("hikari:{version}"),
                image_digest: None,
                protocol_min: default_protocol(),
                protocol_max: default_protocol(),
                config_schema_min: default_schema(),
                config_schema_max: default_schema(),
                features: Vec::new(),
                build: None,
            })
            .await
            .expect("register release");
    }
    insert_instance(
        &pool,
        "0.1.0-a",
        "0.1.0",
        None,
        "active",
        100,
        "running",
        Some("172.31.240.20:8787"),
    )
    .await;
    // The deployment row owns the cutover, so the instances it placed cannot exist
    // before it: the registry column is a foreign key.
    insert_deployment(&pool, "dep-staged", "0.1.0", "0.2.0", "warming").await;
    // One replica is still warming, the other is already serving.
    insert_instance(
        &pool,
        "0.2.0-a",
        "0.2.0",
        Some("dep-staged"),
        "active",
        0,
        "created",
        Some("172.31.240.10:8787"),
    )
    .await;
    insert_instance(
        &pool,
        "0.2.0-b",
        "0.2.0",
        Some("dep-staged"),
        "active",
        0,
        "running",
        Some("172.31.240.11:8787"),
    )
    .await;

    assert_eq!(
        tick(&fleet).await,
        ("waiting".to_string(), "warming".to_string()),
        "a replica that is not running yet holds the cutover at warm-up"
    );

    // An operator drains the lagging replica. It can never report ready, so waiting on it
    // would hold the cutover until the warm-up timeout and then fail it.
    sqlx::query(
        "UPDATE control.core_instances SET desired_state = 'draining', state = 'stopped', \
         weight = 0, draining_started_at = $1 WHERE instance_id = '0.2.0-a'",
    )
    .bind(now_ts())
    .execute(&pool)
    .await
    .expect("drain the lagging replica");
    assert_eq!(
        tick(&fleet).await,
        ("advanced".to_string(), "ready".to_string()),
        "a drained replica must not keep the cutover from starting"
    );

    // First stage: 10% of the pool on the ready replica, the rest on the source.
    assert_eq!(
        tick(&fleet).await,
        ("advanced".to_string(), "shifting".to_string())
    );
    assert_eq!(instance_weight(&pool, "0.2.0-b").await, 10);
    assert_eq!(instance_weight(&pool, "0.1.0-a").await, 90);
    assert_eq!(
        instance_weight(&pool, "0.2.0-a").await,
        0,
        "a drained replica keeps no share"
    );

    assert_eq!(
        tick(&fleet).await,
        ("waiting".to_string(), "shifting".to_string()),
        "the minimum dwell time is what holds the next stage"
    );
    clear_dwell(&pool).await;
    assert_eq!(
        tick(&fleet).await,
        ("advanced".to_string(), "shifting".to_string())
    );
    assert_eq!(instance_weight(&pool, "0.2.0-b").await, 50);
    assert_eq!(instance_weight(&pool, "0.1.0-a").await, 50);

    clear_dwell(&pool).await;
    assert_eq!(
        tick(&fleet).await,
        ("advanced".to_string(), "shifting".to_string())
    );
    assert_eq!(instance_weight(&pool, "0.2.0-b").await, 100);
    assert_eq!(instance_weight(&pool, "0.1.0-a").await, 0);

    // The last stage opens the drain window instead of completing: the old version has to
    // prove its spool emptied, and a running replica with no proof is not drained.
    clear_dwell(&pool).await;
    assert_eq!(
        tick(&fleet).await,
        ("advanced".to_string(), "draining_old".to_string())
    );
    assert_eq!(
        tick(&fleet).await,
        ("waiting".to_string(), "draining_old".to_string())
    );

    sqlx::query(
        "UPDATE control.core_instances SET state = 'stopped' WHERE instance_id = '0.1.0-a'",
    )
    .execute(&pool)
    .await
    .expect("stop the source");
    assert_eq!(
        tick(&fleet).await,
        ("advanced".to_string(), "completed".to_string())
    );

    pool.close().await;
}
