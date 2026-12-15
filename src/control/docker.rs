//! Docker Engine placement for control-managed core instances.
//!
//! The control role is the only process that talks to Docker. Core containers get no
//! Docker socket, no database network, and no Caddy admin directory; their only inputs are
//! the image, the per-instance state bind mount, and the core/control environment.
//!
//! The provider speaks the Docker Engine HTTP API directly so the same code works against
//! `unix:///var/run/docker.sock` and a `tcp://` socket-proxy.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use super::transport::{Endpoint, HttpResponse, request, request_stream};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const CREATE_TIMEOUT: Duration = Duration::from_secs(60);
/// Layer pulls are slow on a cold host; the image pull must not be cut short.
const PULL_TIMEOUT: Duration = Duration::from_secs(600);
/// A cold multi-layer pull reports every layer it stores, so its progress stream is far
/// larger than a container list. The cap still bounds a daemon that never stops writing.
const MAX_PULL_BYTES: usize = 256 * 1024 * 1024;
const CORE_LABEL: &str = "hikari.core";
/// Repository digest reported by one pull progress line.
///
/// A store that transfers layers reports `Digest: sha256:…`. A store that answers from cache
/// transfers nothing and reports `Image is up to date for <ref>@sha256:…` instead; that
/// reference names the same identity. Accepting only the first shape would leave every
/// repeat pull unpinned, and placement would quietly fall back to a moving tag.
fn digest_from_pull_status(status: &str) -> Option<&str> {
    if let Some(digest) = status.strip_prefix("Digest: ") {
        return Some(digest.trim());
    }
    status
        .rsplit_once('@')
        .map(|(_, digest)| digest.trim())
        .filter(|digest| digest.starts_with("sha256:"))
}

/// Whether `value` is a `sha256:<64 hex>` digest. The progress stream is external input, so
/// a digest read from it is never trusted to be well formed. A local image id has the same
/// shape, and both name exact bytes.
pub(crate) fn is_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        // Lowercase only: the database constraint that guards a pinned release accepts
        // `[0-9a-f]`, so an uppercase digest would pass this check and then fail the insert.
        hex.len() == 64
            && hex
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}
const CORE_ROLE_LABEL_VALUE: &str = "1";
const COMPOSE_PROJECT_LABEL: &str = "com.docker.compose.project";
const COMPOSE_SERVICE_LABEL: &str = "com.docker.compose.service";
const COMPOSE_CONFIG_HASH_LABEL: &str = "com.docker.compose.config-hash";
const CONTAINER_DATA_DIR: &str = "/srv/app/data";
const CORE_PORT: u16 = 8787;

/// Everything needed to place one core container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CoreContainerSpec {
    pub instance_id: String,
    pub version: String,
    pub image: String,
    pub state_dir: PathBuf,
    pub edge_network: String,
    pub control_network: String,
    pub edge_ipv4: String,
    pub control_url: String,
    pub control_token: Option<String>,
    pub compose_project: Option<String>,
}

impl CoreContainerSpec {
    pub(crate) fn container_name(&self) -> String {
        container_name(&self.instance_id)
    }

    pub(crate) fn data_endpoint(&self) -> String {
        format!("{}:{CORE_PORT}", self.edge_ipv4)
    }
}

/// A labeled core container as reported by Docker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CoreContainer {
    pub id: String,
    pub name: String,
    pub state: String,
    pub instance_id: Option<String>,
    pub version: Option<String>,
    pub edge_ipv4: Option<String>,
    pub networks: Vec<String>,
}

impl CoreContainer {
    pub(crate) fn data_endpoint(&self) -> Option<String> {
        self.edge_ipv4
            .as_ref()
            .map(|ipv4| format!("{ipv4}:{CORE_PORT}"))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct DockerClient {
    endpoint: Endpoint,
    timeout: Duration,
    edge_network: String,
}

impl DockerClient {
    pub(crate) fn new(endpoint: Endpoint, edge_network: impl Into<String>) -> Self {
        Self {
            endpoint,
            timeout: DEFAULT_TIMEOUT,
            edge_network: edge_network.into(),
        }
    }

    pub(crate) fn from_host(raw: &str) -> Result<Self, String> {
        Self::from_host_with_edge(raw, "hikari-edge")
    }

    pub(crate) fn from_host_with_edge(
        raw: &str,
        edge_network: impl Into<String>,
    ) -> Result<Self, String> {
        Ok(Self::new(Endpoint::parse(raw)?, edge_network))
    }

    /// All containers labeled `hikari.core=1`, running or stopped.
    pub(crate) async fn list_core_containers(&self) -> Result<Vec<CoreContainer>, String> {
        let filters = urlencoding::encode(r#"{"label":["hikari.core=1"]}"#);
        let response = self
            .get(&format!("/containers/json?all=1&filters={filters}"))
            .await?;
        if response.status != 200 {
            return Err(format!(
                "docker list failed with status {}: {}",
                response.status,
                response.body_text()
            ));
        }
        let items: Vec<Value> = serde_json::from_slice(&response.body)
            .map_err(|error| format!("docker list response is invalid JSON: {error}"))?;
        Ok(items
            .iter()
            .filter_map(|item| parse_list_item(item, &self.edge_network))
            .collect())
    }

    /// Inspects one container; `None` when Docker no longer knows it.
    pub(crate) async fn inspect(&self, id: &str) -> Result<Option<CoreContainer>, String> {
        Ok(self
            .inspect_raw(id)
            .await?
            .and_then(|value| parse_inspect(&value, &self.edge_network)))
    }

    /// Exact image identity of the container this process runs in.
    ///
    /// Core instances run the same artifact as control, so the fleet derives its release
    /// reference from the running container instead of asking the deployment to pin one.
    /// The id is a content hash: it names these exact bytes, and Docker resolves it from the
    /// local store without asking the registry. Docker names the container this process sees
    /// through `HOSTNAME`.
    pub(crate) async fn self_image_id(&self) -> Result<String, String> {
        let id = std::env::var("HOSTNAME")
            .map_err(|_| "HOSTNAME is not set; the control image cannot be resolved".to_string())?;
        let value = self
            .inspect_raw(&id)
            .await?
            .ok_or_else(|| format!("docker does not know container {id}"))?;
        value
            .get("Image")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|image| is_digest(image))
            .ok_or_else(|| format!("docker inspect reports no image id for container {id}"))
    }

    async fn inspect_raw(&self, id: &str) -> Result<Option<Value>, String> {
        let response = self
            .get(&format!("/containers/{}/json", encode(id)))
            .await?;
        if response.status == 404 {
            return Ok(None);
        }
        if response.status != 200 {
            return Err(format!(
                "docker inspect failed with status {}: {}",
                response.status,
                response.body_text()
            ));
        }
        let value: Value = serde_json::from_slice(&response.body)
            .map_err(|error| format!("docker inspect response is invalid JSON: {error}"))?;
        Ok(Some(value))
    }

    /// Creates, connects, and starts a core container. Returns the container id.
    pub(crate) async fn create_core(&self, spec: &CoreContainerSpec) -> Result<String, String> {
        let body = create_body(spec);
        let path = format!(
            "/containers/create?name={}",
            urlencoding::encode(&spec.container_name())
        );
        let response = self
            .request("POST", &path, Some(body.as_bytes()), CREATE_TIMEOUT)
            .await?;
        if response.status != 201 {
            return Err(format!(
                "docker create failed with status {}: {}",
                response.status,
                response.body_text()
            ));
        }
        let value: Value = serde_json::from_slice(&response.body)
            .map_err(|error| format!("docker create response is invalid JSON: {error}"))?;
        let id = value
            .get("Id")
            .and_then(Value::as_str)
            .ok_or_else(|| "docker create response has no Id".to_string())?
            .to_string();

        if let Err(error) = self
            .verify_core_compose_labels(&id, spec.compose_project.as_deref())
            .await
        {
            return Err(match self.remove(&id).await {
                Ok(()) => error,
                Err(cleanup) => {
                    format!("{error}; could not clean up core container {id}: {cleanup}")
                }
            });
        }
        if let Err(error) = self.connect_network(&id, &spec.control_network).await {
            let _ = self.remove(&id).await;
            return Err(error);
        }
        if let Err(error) = self.start(&id).await {
            let _ = self.remove(&id).await;
            return Err(error);
        }
        Ok(id)
    }

    async fn verify_core_compose_labels(
        &self,
        id: &str,
        project: Option<&str>,
    ) -> Result<(), String> {
        let value = self
            .inspect_raw(id)
            .await?
            .ok_or_else(|| "new core container disappeared before startup".to_string())?;
        let labels = value
            .pointer("/Config/Labels")
            .and_then(Value::as_object)
            .ok_or_else(|| "docker inspect response has no core container labels".to_string())?;
        // Docker merges image labels into the container config. Even an empty
        // config-hash label is enough for Compose to consider it for orphan removal.
        if labels.contains_key(COMPOSE_CONFIG_HASH_LABEL) {
            return Err(format!(
                "core image must not carry the {COMPOSE_CONFIG_HASH_LABEL} label"
            ));
        }
        let matches = |key: &str, expected: Option<&str>| match labels.get(key) {
            Some(value) => expected.is_some_and(|expected| value.as_str() == Some(expected)),
            None => expected.is_none(),
        };
        if !matches(COMPOSE_PROJECT_LABEL, project)
            || !matches(COMPOSE_SERVICE_LABEL, project.map(|_| "core"))
        {
            return Err("core container has unexpected Compose ownership labels".to_string());
        }
        Ok(())
    }

    pub(crate) async fn start(&self, id: &str) -> Result<(), String> {
        let response = self
            .request(
                "POST",
                &format!("/containers/{}/start", encode(id)),
                None,
                self.timeout,
            )
            .await?;
        expect_status(response, &[204, 304], "docker start")
    }

    pub(crate) async fn stop(&self, id: &str, grace_secs: u64) -> Result<(), String> {
        let response = self
            .request(
                "POST",
                &format!("/containers/{}/stop?t={grace_secs}", encode(id)),
                None,
                self.timeout,
            )
            .await?;
        expect_status(response, &[204, 304, 404], "docker stop")
    }

    pub(crate) async fn remove(&self, id: &str) -> Result<(), String> {
        let response = self
            .request(
                "DELETE",
                &format!("/containers/{}?force=1&v=0", encode(id)),
                None,
                self.timeout,
            )
            .await?;
        expect_status(response, &[204, 404], "docker remove")
    }

    /// Pulls `image` and returns the repository digest the daemon resolved it to.
    ///
    /// The recorded digest is what placement creates containers from, so a tag rebuilt
    /// upstream cannot change the bits of a release that was already registered. The Engine
    /// reports the digest inside the pull's progress stream and sends no response header for
    /// it, because that header belongs to the registry rather than to the daemon.
    pub(crate) async fn pull_image(&self, image: &str) -> Result<String, String> {
        let (repository, tag) = split_image_reference(image)?;
        let response = self
            .send(
                "POST",
                &format!(
                    "/images/create?fromImage={}&tag={}",
                    encode(&repository),
                    encode(&tag)
                ),
                PULL_TIMEOUT,
                MAX_PULL_BYTES,
            )
            .await?;

        if response.status != 200 {
            return Err(format!(
                "docker pull failed with status {}: {}",
                response.status,
                response.body_text()
            ));
        }
        // `/images/create` streams newline-delimited progress JSON and reports layer
        // failures inside a 200 body. Parse each line structurally: a substring search for
        // `error` also matches a status line for a tag literally named `error`.
        let body = response.body_text();
        let mut digest = None;
        for line in body.lines() {
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if event.get("error").is_some() || event.get("errorDetail").is_some() {
                return Err(format!("docker pull failed: {line}"));
            }
            // The classic image store reports the resolved digest as a `Digest: …` status
            // line and a cached pull as `Image is up to date for …@sha256:…`; the containerd
            // store reports it in the trailing `aux` object. Only a well-formed digest
            // counts, so an unexpected shape is skipped rather than turned into a bad
            // registry record.
            let candidate = event
                .get("status")
                .and_then(Value::as_str)
                .and_then(digest_from_pull_status)
                .or_else(|| {
                    event
                        .get("aux")
                        .and_then(|aux| aux.get("Digest"))
                        .and_then(Value::as_str)
                })
                .filter(|digest| is_digest(digest));
            if let Some(candidate) = candidate {
                digest = Some(candidate.to_string());
            }
        }
        digest.ok_or_else(|| "docker pull returned no repository digest".to_string())
    }

    async fn connect_network(&self, id: &str, network: &str) -> Result<(), String> {
        let body = json!({ "Container": id }).to_string();
        let response = self
            .request(
                "POST",
                &format!("/networks/{}/connect", encode(network)),
                Some(body.as_bytes()),
                self.timeout,
            )
            .await?;
        expect_status(response, &[200, 201], "docker network connect")
    }

    async fn get(&self, path: &str) -> Result<HttpResponse, String> {
        self.request("GET", path, None, self.timeout).await
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<HttpResponse, String> {
        request(&self.endpoint, method, path, body, timeout).await
    }

    /// Sends one request whose response is a progress stream rather than a document.
    async fn send(
        &self,
        method: &str,
        path: &str,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<HttpResponse, String> {
        request_stream(&self.endpoint, method, path, timeout, max_bytes).await
    }
}

/// Rejects a reference the Engine would resolve to something other than an exact tag.
///
/// Registration only requires a non-empty digest tail, so the console can hold a version
/// whose image can never be pulled. Refusing it here makes that a payload error instead of
/// an outage report.
pub(crate) fn validate_image_reference(image: &str) -> Result<(), String> {
    split_image_reference(image).map(|_| ())
}

/// Repository part of an image reference, with its tag or digest removed.
///
/// Unlike [`split_image_reference`] this accepts a floating tag: the caller is reading the
/// reference a running container was started from, not choosing one to pull.
pub(crate) fn image_repository(image: &str) -> Result<String, String> {
    let image = image.trim();
    if image.is_empty() {
        return Err("image reference is empty".to_string());
    }
    let named = image.split('@').next().unwrap_or(image);
    let last_slash = named.rfind('/').map(|index| index + 1).unwrap_or(0);
    match named[last_slash..].rfind(':') {
        Some(offset) => Ok(named[..last_slash + offset].to_string()),
        None => Ok(named.to_string()),
    }
}

/// Splits `registry/repo:tag` into `(repository, tag)`.
///
/// A registry port uses the same `:` as the tag separator, so only a colon after the last
/// `/` introduces the tag. A digest reference is returned as the `tag` parameter because the
/// Engine documents that parameter as "tag or digest".
fn split_image_reference(image: &str) -> Result<(String, String), String> {
    let image = image.trim();
    if image.is_empty() {
        return Err("image reference is empty".to_string());
    }
    if let Some((repository, digest)) = image.split_once('@') {
        let repository = repository.trim();
        let digest = digest.trim();
        if repository.is_empty() || !is_digest(digest) {
            return Err(format!("image {image} has an invalid digest reference"));
        }
        return Ok((repository.to_string(), digest.to_string()));
    }
    let last_slash = image.rfind('/').map(|index| index + 1).unwrap_or(0);
    match image[last_slash..].rfind(':') {
        Some(offset) => {
            let colon = last_slash + offset;
            let tag = &image[colon + 1..];
            // An empty tag is not "no tag": the Engine defaults it to `latest`, which is
            // exactly the floating reference this function refuses below.
            if tag.is_empty() {
                return Err(format!("image {image} has an empty tag"));
            }
            if tag == "latest" {
                return Err(format!(
                    "image {image} uses the latest tag; register an exact version tag"
                ));
            }
            let repository = &image[..colon];
            // An empty repository makes the Engine dispatch to the import path instead of a
            // pull, and the error it returns names nothing about the reference.
            if repository.trim().is_empty() {
                return Err(format!("image {image} has an invalid reference"));
            }
            Ok((repository.to_string(), tag.to_string()))
        }
        None => Err(format!("image {image} has no tag")),
    }
}

#[cfg(test)]
mod image_reference_tests {
    use super::{image_repository, split_image_reference, validate_image_reference};

    #[test]
    fn registration_accepts_a_tag_and_refuses_a_floating_reference() {
        assert!(validate_image_reference("ghcr.io/ivan/hikari:1.2.3").is_ok());
        assert!(validate_image_reference("hikari:latest").is_err());
        assert!(validate_image_reference("hikari").is_err());
    }

    #[test]
    fn repository_of_a_running_reference_keeps_its_registry_port() {
        // A deployment's own container can carry the floating tag that registration
        // refuses, which is exactly the reference the fleet reads back.
        assert_eq!(
            image_repository("ghcr.io/ivanli-cn/tavily-hikari:latest").unwrap(),
            "ghcr.io/ivanli-cn/tavily-hikari"
        );
        assert_eq!(
            image_repository("registry:5000/hikari:0.9.0").unwrap(),
            "registry:5000/hikari"
        );
        assert_eq!(image_repository("hikari@sha256:abc").unwrap(), "hikari");
        assert_eq!(
            image_repository("ghcr.io/ivan/hikari").unwrap(),
            "ghcr.io/ivan/hikari"
        );
    }

    #[test]
    fn tag_separator_is_the_last_colon_after_the_last_slash() {
        assert_eq!(
            split_image_reference("ghcr.io/ivan/hikari:1.2.3").unwrap(),
            ("ghcr.io/ivan/hikari".to_string(), "1.2.3".to_string())
        );
        assert_eq!(
            split_image_reference("registry:5000/hikari:0.9.0").unwrap(),
            ("registry:5000/hikari".to_string(), "0.9.0".to_string())
        );
        assert_eq!(
            split_image_reference("hikari:1.0.0").unwrap(),
            ("hikari".to_string(), "1.0.0".to_string())
        );
    }

    #[test]
    fn latest_and_digest_references_are_rejected() {
        assert!(split_image_reference("hikari:latest").is_err());
        assert!(split_image_reference("hikari").is_err());
        assert!(split_image_reference("hikari@sha256:abc").is_err());
        assert!(split_image_reference("").is_err());
    }
}

fn expect_status(response: HttpResponse, expected: &[u16], context: &str) -> Result<(), String> {
    if expected.contains(&response.status) {
        return Ok(());
    }
    Err(format!(
        "{context} failed with status {}: {}",
        response.status,
        response.body_text()
    ))
}

fn create_body(spec: &CoreContainerSpec) -> String {
    let mut environment = vec![
        format!("CORE_INSTANCE_ID={}", spec.instance_id),
        format!("CORE_STATE_DIR={CONTAINER_DATA_DIR}"),
        format!("CORE_CONTROL_URL={}", spec.control_url),
        format!("PROXY_BIND=0.0.0.0"),
        format!("PROXY_PORT={CORE_PORT}"),
        "HIKARI_ROLE=core".to_string(),
    ];
    if let Some(token) = spec.control_token.as_deref() {
        environment.push(format!("CORE_CONTROL_TOKEN={token}"));
    }
    let mut endpoints = BTreeMap::new();
    endpoints.insert(
        spec.edge_network.clone(),
        json!({ "IPAMConfig": { "IPv4Address": spec.edge_ipv4 } }),
    );
    let mut labels = BTreeMap::from([
        (CORE_LABEL, CORE_ROLE_LABEL_VALUE),
        ("hikari.instance", spec.instance_id.as_str()),
        ("hikari.version", spec.version.as_str()),
    ]);
    if let Some(project) = spec.compose_project.as_deref() {
        // Group the container with the stack without a config hash that would
        // enroll it in Compose's service and orphan reconciliation.
        labels.insert(COMPOSE_PROJECT_LABEL, project);
        labels.insert(COMPOSE_SERVICE_LABEL, "core");
    }
    json!({
        "Image": spec.image,
        "Cmd": ["--role", "core"],
        "Labels": labels,
        "Env": environment,
        "HostConfig": {
            "Binds": [format!("{}:{CONTAINER_DATA_DIR}", spec.state_dir.display())],
            "RestartPolicy": { "Name": "unless-stopped" },
            "NetworkMode": spec.edge_network,
        },
        // The image's default healthcheck probes the control-plane `/health` route,
        // which the core role does not serve. `Healthcheck` is a top-level field of
        // the container config (not `HostConfig`); Docker silently ignores an
        // unknown field, so it must live here to override the image probe. Durations
        // are nanoseconds, as the Engine API requires.
        "Healthcheck": {
            "Test": ["CMD", "curl", "--fail", "--silent", "http://127.0.0.1:8787/readyz"],
            "Interval": 5_000_000_000_i64,
            "Timeout": 5_000_000_000_i64,
            "StartPeriod": 20_000_000_000_i64,
            "Retries": 18,
        },
        "NetworkingConfig": { "EndpointsConfig": endpoints },
    })
    .to_string()
}

fn parse_list_item(value: &Value, edge_network: &str) -> Option<CoreContainer> {
    let id = value.get("Id")?.as_str()?.to_string();
    let labels = value.get("Labels").and_then(Value::as_object);
    if labels
        .and_then(|labels| labels.get(CORE_LABEL))
        .and_then(Value::as_str)
        != Some(CORE_ROLE_LABEL_VALUE)
    {
        return None;
    }
    let name = value
        .get("Names")
        .and_then(Value::as_array)
        .and_then(|names| names.first())
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim_start_matches('/')
        .to_string();
    let state = value
        .get("State")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let networks = value
        .pointer("/NetworkSettings/Networks")
        .and_then(Value::as_object);
    let edge_ipv4 = networks
        .and_then(|networks| networks.get(edge_network))
        .and_then(|network| network.get("IPAddress").and_then(Value::as_str))
        .filter(|ipv4| !ipv4.is_empty())
        .map(str::to_string);
    Some(CoreContainer {
        id,
        name,
        state,
        instance_id: label(labels, "hikari.instance"),
        version: label(labels, "hikari.version"),
        edge_ipv4,
        networks: networks
            .map(|networks| networks.keys().cloned().collect())
            .unwrap_or_default(),
    })
}

fn parse_inspect(value: &Value, edge_network: &str) -> Option<CoreContainer> {
    let id = value.get("Id")?.as_str()?.to_string();
    let labels = value.pointer("/Config/Labels").and_then(Value::as_object);
    if labels
        .and_then(|labels| labels.get(CORE_LABEL))
        .and_then(Value::as_str)
        != Some(CORE_ROLE_LABEL_VALUE)
    {
        return None;
    }
    let state = value
        .pointer("/State/Status")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let name = value
        .get("Name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim_start_matches('/')
        .to_string();
    let networks = value
        .pointer("/NetworkSettings/Networks")
        .and_then(Value::as_object);
    let edge_ipv4 = networks
        .and_then(|networks| networks.get(edge_network))
        .and_then(|network| network.get("IPAddress").and_then(Value::as_str))
        .filter(|ipv4| !ipv4.is_empty())
        .map(str::to_string);
    Some(CoreContainer {
        id,
        name,
        state,
        instance_id: label(labels, "hikari.instance"),
        version: label(labels, "hikari.version"),
        edge_ipv4,
        networks: networks
            .map(|networks| networks.keys().cloned().collect())
            .unwrap_or_default(),
    })
}

fn label(labels: Option<&serde_json::Map<String, Value>>, key: &str) -> Option<String> {
    labels
        .and_then(|labels| labels.get(key))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn container_name(instance_id: &str) -> String {
    let sanitized: String = instance_id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '-'
            }
        })
        .collect();
    format!("hikari-core-{sanitized}")
}

fn encode(segment: &str) -> String {
    urlencoding::encode(segment).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn spec() -> CoreContainerSpec {
        CoreContainerSpec {
            instance_id: "0.2.0-ab12".to_string(),
            version: "0.2.0".to_string(),
            image: "ghcr.io/ivanli-cn/tavily-hikari:0.2.0".to_string(),
            state_dir: PathBuf::from("/var/lib/hikari/core/0.2.0-ab12"),
            edge_network: "hikari-edge".to_string(),
            control_network: "hikari-core-control".to_string(),
            edge_ipv4: "172.31.240.10".to_string(),
            control_url: "http://control:8787".to_string(),
            control_token: Some("s3cret".to_string()),
            compose_project: Some("test-stack".to_string()),
        }
    }

    #[tokio::test]
    async fn pull_reports_the_digest_of_a_transfer_and_of_a_cache_hit() {
        const CACHED: &str = "1111111111111111111111111111111111111111111111111111111111111111";
        const FETCHED: &str = "2222222222222222222222222222222222222222222222222222222222222222";
        let fetched_digest = format!("sha256:{FETCHED}");
        let cached_digest = format!("sha256:{CACHED}");
        let fake = fake_docker(vec![
            pull_response(format!(
                "{{\"status\":\"Pulling fs layer\"}}\n{{\"status\":\"Digest: {fetched_digest}\"}}\n"
            )),
            // A cached pull transfers no layer and answers with the reference it resolved,
            // so a parser that only knows the `Digest:` line leaves the release unpinned.
            pull_response(format!(
                "{{\"status\":\"Image is up to date for ghcr.io/ivanli-cn/tavily-hikari:v0.93.0@{cached_digest}\"}}\n"
            )),
        ])
        .await;
        let client = DockerClient::from_host(&format!("tcp://{}", fake.address)).expect("client");
        assert_eq!(
            client
                .pull_image("ghcr.io/ivanli-cn/tavily-hikari:v0.93.0")
                .await
                .expect("transfer pull"),
            fetched_digest
        );
        assert_eq!(
            client
                .pull_image("ghcr.io/ivanli-cn/tavily-hikari:v0.93.0")
                .await
                .expect("cached pull"),
            cached_digest
        );
        // An unrecognized status must not be mistaken for a digest.
        assert_eq!(digest_from_pull_status("Pulling fs layer"), None);
    }

    /// Wraps a pull progress body in a complete HTTP response.
    fn pull_response(body: String) -> &'static str {
        Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        )
    }

    #[tokio::test]
    async fn core_without_compose_project_starts_with_only_fleet_labels() {
        let fake = fake_docker(vec![
            "HTTP/1.1 201 Created\r\nContent-Length: 12\r\n\r\n{\"Id\":\"abc\"}",
            concat!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
                r#"{"Config":{"Labels":{"hikari.core":"1","hikari.instance":"0.2.0-ab12","hikari.version":"0.2.0"}}}"#,
            ),
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
        ])
        .await;
        let mut spec = spec();
        spec.compose_project = None;
        let client = DockerClient::from_host(&format!("tcp://{}", fake.address)).expect("client");
        assert_eq!(client.create_core(&spec).await.expect("create"), "abc");

        let requests = fake.handle.await.expect("join");
        let body = requests[0].split("\r\n\r\n").nth(1).expect("body");
        let body: Value = serde_json::from_str(body).expect("json body");
        assert_eq!(
            body["Labels"],
            json!({
                "hikari.core": "1",
                "hikari.instance": "0.2.0-ab12",
                "hikari.version": "0.2.0",
            })
        );
        assert!(requests[3].starts_with("POST /containers/abc/start "));
    }

    struct FakeDocker {
        address: String,
        handle: tokio::task::JoinHandle<Vec<String>>,
    }

    async fn fake_docker(responses: Vec<&'static str>) -> FakeDocker {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address").to_string();
        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();
            for response in responses {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut raw = Vec::new();
                let mut buffer = [0_u8; 4096];
                let mut content_length = 0_usize;
                loop {
                    let read = socket.read(&mut buffer).await.expect("read");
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
                requests.push(String::from_utf8(raw).expect("utf8 request"));
                socket.write_all(response.as_bytes()).await.expect("write");
                socket.shutdown().await.expect("shutdown");
            }
            requests
        });
        FakeDocker { address, handle }
    }

    #[tokio::test]
    async fn create_core_sends_labels_restart_network_and_bind() {
        let fake = fake_docker(vec![
            "HTTP/1.1 201 Created\r\nContent-Length: 12\r\n\r\n{\"Id\":\"abc\"}",
            concat!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
                r#"{"Config":{"Labels":{"com.docker.compose.project":"test-stack","com.docker.compose.service":"core"}}}"#,
            ),
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
        ])
        .await;
        let client = DockerClient::from_host(&format!("tcp://{}", fake.address)).expect("client");
        let id = client.create_core(&spec()).await.expect("create");
        assert_eq!(id, "abc");

        let requests = fake.handle.await.expect("join");
        assert_eq!(requests.len(), 4);
        let create = &requests[0];
        assert!(create.starts_with("POST /containers/create?name=hikari-core-0.2.0-ab12 "));
        let body = create.split("\r\n\r\n").nth(1).expect("body");
        let value: Value = serde_json::from_str(body).expect("json body");
        assert_eq!(value["Image"], "ghcr.io/ivanli-cn/tavily-hikari:0.2.0");
        assert_eq!(value["Cmd"], json!(["--role", "core"]));
        assert_eq!(value["Labels"]["hikari.core"], "1");
        assert_eq!(value["Labels"]["hikari.instance"], "0.2.0-ab12");
        assert_eq!(value["Labels"]["hikari.version"], "0.2.0");
        let labels = value["Labels"].as_object().expect("labels");
        assert_eq!(labels["com.docker.compose.project"], "test-stack");
        assert_eq!(labels["com.docker.compose.service"], "core");
        assert!(!labels.contains_key("com.docker.compose.config-hash"));
        assert_eq!(
            value["HostConfig"]["RestartPolicy"]["Name"],
            "unless-stopped"
        );
        assert_eq!(value["HostConfig"]["NetworkMode"], "hikari-edge");
        assert_eq!(
            value["HostConfig"]["Binds"],
            json!(["/var/lib/hikari/core/0.2.0-ab12:/srv/app/data"])
        );
        // The core role serves /readyz, not the control-plane /health the image
        // healthcheck defaults to; the container must carry an explicit probe.
        assert_eq!(
            value["Healthcheck"]["Test"],
            json!([
                "CMD",
                "curl",
                "--fail",
                "--silent",
                "http://127.0.0.1:8787/readyz"
            ])
        );
        assert_eq!(value["Healthcheck"]["Interval"], 5_000_000_000_i64);
        assert_eq!(
            value["NetworkingConfig"]["EndpointsConfig"]["hikari-edge"]["IPAMConfig"]["IPv4Address"],
            "172.31.240.10"
        );
        let environment = value["Env"].as_array().expect("env");
        assert!(
            environment
                .iter()
                .any(|value| value == "CORE_INSTANCE_ID=0.2.0-ab12")
        );
        assert!(
            environment
                .iter()
                .any(|value| value == "CORE_STATE_DIR=/srv/app/data")
        );
        assert!(
            environment
                .iter()
                .any(|value| value == "CORE_CONTROL_TOKEN=s3cret")
        );

        assert!(requests[1].starts_with("GET /containers/abc/json "));
        assert!(requests[2].starts_with("POST /networks/hikari-core-control/connect "));
        assert!(requests[2].contains("\"Container\":\"abc\""));
        assert!(requests[3].starts_with("POST /containers/abc/start "));
    }

    #[tokio::test]
    async fn create_core_removes_container_before_start_on_unsafe_labels_or_inspect_failure() {
        for (project, inspect_response, expected_error) in [
            (
                Some("test-stack"),
                concat!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
                    r#"{"Config":{"Labels":{"com.docker.compose.project":"test-stack","com.docker.compose.service":"core","com.docker.compose.config-hash":""}}}"#,
                ),
                "com.docker.compose.config-hash",
            ),
            (
                None,
                concat!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
                    r#"{"Config":{"Labels":{"com.docker.compose.project":"different-stack"}}}"#,
                ),
                "unexpected Compose ownership labels",
            ),
            (
                Some("test-stack"),
                "HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\n\r\n",
                "docker inspect failed with status 503",
            ),
        ] {
            let fake = fake_docker(vec![
                "HTTP/1.1 201 Created\r\nContent-Length: 12\r\n\r\n{\"Id\":\"abc\"}",
                inspect_response,
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
            ])
            .await;
            let client =
                DockerClient::from_host(&format!("tcp://{}", fake.address)).expect("client");
            let mut spec = spec();
            spec.compose_project = project.map(str::to_string);
            let error = client.create_core(&spec).await.expect_err("unsafe core");
            assert!(error.contains(expected_error), "{error}");
            let requests = fake.handle.await.expect("join");
            assert!(requests[1].starts_with("GET /containers/abc/json "));
            assert!(requests[2].starts_with("DELETE /containers/abc?force=1&v=0 "));
        }
    }

    #[tokio::test]
    async fn create_failure_does_not_start_the_container() {
        let fake = fake_docker(vec![
            "HTTP/1.1 404 Not Found\r\nContent-Length: 19\r\n\r\n{\"message\":\"no image\"}",
        ])
        .await;
        let client = DockerClient::from_host(&format!("tcp://{}", fake.address)).expect("client");
        let error = client.create_core(&spec()).await.expect_err("create fails");
        assert!(error.contains("404"), "{error}");
        assert_eq!(fake.handle.await.expect("join").len(), 1);
    }

    #[test]
    fn list_items_only_keep_labeled_core_containers() {
        let value: Value = serde_json::from_str(
            r#"{
                "Id": "abc",
                "Names": ["/hikari-core-0.2.0-ab12"],
                "State": "running",
                "Labels": {"hikari.core": "1", "hikari.instance": "0.2.0-ab12", "hikari.version": "0.2.0"},
                "NetworkSettings": {"Networks": {
                    "hikari-core-control": {"IPAddress": "172.31.241.2"},
                    "hikari-edge": {"IPAddress": "172.31.240.10"}
                }}
            }"#,
        )
        .expect("json");
        let container = parse_list_item(&value, "hikari-edge").expect("core container");
        assert_eq!(container.instance_id.as_deref(), Some("0.2.0-ab12"));
        assert_eq!(
            container.data_endpoint().as_deref(),
            Some("172.31.240.10:8787")
        );
        let mut networks = container.networks.clone();
        networks.sort();
        assert_eq!(
            networks,
            vec!["hikari-core-control".to_string(), "hikari-edge".to_string()]
        );

        let other: Value = serde_json::from_str(
            r#"{"Id":"def","Names":["/postgres"],"State":"running","Labels":{}}"#,
        )
        .expect("json");
        assert!(parse_list_item(&other, "hikari-edge").is_none());
    }

    #[test]
    fn container_names_are_docker_safe() {
        assert_eq!(container_name("0.2.0/abc def"), "hikari-core-0.2.0-abc-def");
    }
}
