//! VER-CCP-012 coverage for the control-plane core fleet metric surface.
//!
//! The families live in the shared registry; these tests scrape it and assert the
//! alertable series exist with bounded, non-sensitive labels.

use super::*;

fn sample_label_names(line: &str) -> Vec<&str> {
    let Some(start) = line.find('{') else {
        return Vec::new();
    };
    let Some(end) = line[start..].find('}').map(|offset| start + offset) else {
        return Vec::new();
    };
    line[start + 1..end]
        .split(',')
        .filter_map(|pair| pair.split_once('=').map(|(name, _)| name.trim()))
        .collect()
}

fn sensitive_label_name(name: &str) -> bool {
    const SENSITIVE: &[&str] = &[
        "token",
        "key",
        "request",
        "url",
        "uri",
        "path",
        "route",
        "sql",
        "query",
        "body",
        "error",
        "message",
        "subject",
        "account",
        "lease_id",
        "authorization",
        "cookie",
        "secret",
        "credential",
    ];
    let name = name.to_ascii_lowercase();
    SENSITIVE.iter().any(|needle| name.contains(needle))
}

fn sample_line<'a>(output: &'a str, family: &str) -> &'a str {
    let prefix = format!("{family}{{");
    output
        .lines()
        .find(|line| line.starts_with(&prefix))
        .unwrap_or_else(|| panic!("missing sample for {family}: {output}"))
}

fn sample_value(line: &str) -> &str {
    line.rsplit_once(' ').map(|(_, value)| value).unwrap_or("")
}

fn core_fleet_sample() -> CoreFleetSample {
    CoreFleetSample {
        max_instances: 4,
        control_config_revision: Some(7),
        usage_ingest_lag_seconds: Some(12),
        usage_ingest_pending_events: 3,
        instances: vec![
            CoreInstanceSample {
                instance_id: "0.2.0-a".to_string(),
                version: "0.2.0".to_string(),
                state: "running".to_string(),
                weight: 100,
                inflight: 2,
                spool_unacked: 5,
                config_revision: 6,
                last_heartbeat: Some(1_796_428_800),
            },
            CoreInstanceSample {
                instance_id: "0.2.0-b".to_string(),
                version: "0.2.0".to_string(),
                state: "stopped".to_string(),
                weight: 0,
                inflight: 0,
                spool_unacked: 0,
                config_revision: 7,
                last_heartbeat: None,
            },
        ],
    }
}

/// Scraping the control registry exposes every required fleet family with bounded labels
/// and no sensitive label names.
#[test]
fn control_fleet_families_are_exported_with_low_cardinality_labels() {
    let metrics = Metrics::new(None).expect("metrics");
    metrics.publish_core_fleet(&core_fleet_sample());
    metrics.record_core_lease_denial("user", "insufficient_credits");
    metrics.record_core_request("0.2.0", "5xx", "error", Some(Duration::from_millis(120)));
    let output = metrics.gather_test_metrics();

    for family in [
        "hikari_core_version_info",
        "hikari_core_instance_state",
        "hikari_core_instance_weight",
        "hikari_core_instance_inflight",
        "hikari_core_instance_spool_unacked",
        "hikari_core_instance_config_revision",
        "hikari_core_instance_last_heartbeat_timestamp_seconds",
        "hikari_control_config_revision",
        "hikari_core_usage_ingest_lag_seconds",
        "hikari_core_usage_ingest_pending_events",
        "hikari_core_lease_denials_total",
        "hikari_core_requests_total",
        "hikari_core_request_duration_seconds",
    ] {
        assert!(
            output.contains(&format!("# TYPE {family} ")),
            "missing family {family}: {output}"
        );
    }

    // Every alertable series carries the observed value for the instance it describes.
    let weight = sample_line(&output, "hikari_core_instance_weight");
    assert!(
        weight.contains("instance_id=\"0.2.0-a\"")
            && weight.contains("version=\"0.2.0\"")
            && sample_value(weight) == "100",
        "{weight}"
    );
    let spool = sample_line(&output, "hikari_core_instance_spool_unacked");
    assert!(
        spool.contains("instance_id=\"0.2.0-a\"") && sample_value(spool) == "5",
        "{spool}"
    );
    let heartbeat = sample_line(
        &output,
        "hikari_core_instance_last_heartbeat_timestamp_seconds",
    );
    assert_eq!(sample_value(heartbeat), "1796428800", "{heartbeat}");
    assert_eq!(
        output
            .lines()
            .filter(
                |line| line.starts_with("hikari_core_instance_last_heartbeat_timestamp_seconds{")
            )
            .count(),
        1,
        "an instance without a heartbeat must not export a stale timestamp: {output}"
    );
    let stopped = output.lines().find(|line| {
        line.starts_with("hikari_core_instance_state{") && line.contains("state=\"stopped\"")
    });
    assert_eq!(stopped.map(sample_value), Some("1"), "{output}");
    assert_eq!(
        sample_value(sample_line(&output, "hikari_control_config_revision")),
        "7"
    );
    assert_eq!(
        sample_value(sample_line(&output, "hikari_core_usage_ingest_lag_seconds")),
        "12"
    );
    assert_eq!(
        sample_value(sample_line(
            &output,
            "hikari_core_usage_ingest_pending_events"
        )),
        "3"
    );
    let denials = sample_line(&output, "hikari_core_lease_denials_total");
    assert!(
        denials.contains("reason=\"insufficient_credits\"")
            && denials.contains("scope=\"user\"")
            && sample_value(denials) == "1",
        "{denials}"
    );
    let requests = sample_line(&output, "hikari_core_requests_total");
    assert!(
        requests.contains("version=\"0.2.0\"")
            && requests.contains("outcome=\"error\"")
            && sample_value(requests) == "1",
        "{requests}"
    );
    let duration = sample_line(&output, "hikari_core_request_duration_seconds_count");
    assert!(
        duration.contains("version=\"0.2.0\"") && sample_value(duration) == "1",
        "{duration}"
    );

    for line in output.lines().filter(|line| !line.starts_with('#')) {
        for label in sample_label_names(line) {
            assert!(
                !sensitive_label_name(label),
                "sensitive label {label} in {line}"
            );
        }
    }
}

#[test]
fn core_version_labels_stay_bounded() {
    assert_eq!(bounded_core_version("0.2.0"), "0.2.0");
    assert_eq!(
        bounded_core_version(" 1.0.0-rc.1+build "),
        "1.0.0-rc.1+build"
    );
    assert_eq!(bounded_core_version(""), "other");
    assert_eq!(bounded_core_version("abc/def"), "other");
    assert_eq!(bounded_core_version(&"v".repeat(65)), "other");
    assert_eq!(core_state_label("running"), "running");
    assert_eq!(core_state_label("weird"), "other");

    let metrics = Metrics::new(None).expect("metrics");
    metrics.record_core_request("not a version", "2xx", "success", None);
    let output = metrics.gather_test_metrics();
    assert!(output.contains("version=\"other\""), "{output}");
    assert!(!output.contains("not a version"), "{output}");
}
