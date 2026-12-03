//! Core-owned internal endpoints (`/internal/v1/meta`, `/internal/v1/status`).
//!
//! Only the core role mounts these routes. They expose runtime metadata and the spool /
//! lease / config summary; control's internal protocol routes stay in `src/control`.

use std::sync::Arc;

use hikari_protocol::PROTOCOL_VERSION;

use super::client::MetaResponse;
use super::runtime::{CoreRuntime, CoreStatus};

pub const META_PATH: &str = "/internal/v1/meta";
pub const STATUS_PATH: &str = "/internal/v1/status";
pub const CONFIG_SCHEMA_MIN: u32 = 1;
pub const CONFIG_SCHEMA_MAX: u32 = 1;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::runtime::CoreRuntimeConfig;

    #[test]
    fn meta_reports_schema_and_features_without_secrets() {
        let dir = tempfile::tempdir().expect("temp dir");
        let runtime = CoreRuntime::open(CoreRuntimeConfig::offline(
            dir.path().to_path_buf(),
            "instance-1",
        ))
        .expect("runtime");
        let meta = meta(&runtime);
        assert_eq!(meta.protocol_version, PROTOCOL_VERSION);
        assert_eq!(meta.config_schema_min, 1);
        assert_eq!(meta.config_schema_max, 1);
        let json = serde_json::to_string(&meta).expect("json");
        assert!(!json.contains("secret"));
    }

    #[test]
    fn status_reports_not_ready_without_snapshot() {
        let dir = tempfile::tempdir().expect("temp dir");
        let runtime = CoreRuntime::open(CoreRuntimeConfig::offline(
            dir.path().to_path_buf(),
            "instance-1",
        ))
        .expect("runtime");
        let status = status(&runtime);
        assert!(!status.ready);
        assert_eq!(status.state, "starting");
        assert_eq!(status.config_revision, 0);
    }
}
