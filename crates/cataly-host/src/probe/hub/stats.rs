use cataly_protocol::{Fault, HubLatency, HubStats};
use serde::{Deserialize, Deserializer, de::Error as _};
use serde_json::value::RawValue;

#[derive(Deserialize)]
struct StatsJson {
    #[serde(deserialize_with = "Option::deserialize")]
    rss_bytes: Option<u64>,
    anon_bytes: Option<u64>,
    private_commit_bytes: Option<u64>,
    tasks: Option<u64>,
    #[serde(deserialize_with = "deserialize_latency")]
    control_latency: Option<HubLatency>,
    #[serde(deserialize_with = "deserialize_latency")]
    store_commit_latency: Option<HubLatency>,
    #[serde(default, deserialize_with = "deserialize_latency")]
    wake_latency: Option<HubLatency>,
    #[serde(default, deserialize_with = "deserialize_latency")]
    agent_start_latency: Option<HubLatency>,
}

fn deserialize_latency<'de, D>(deserializer: D) -> Result<Option<HubLatency>, D::Error>
where
    D: Deserializer<'de>,
{
    let Some(raw) = Option::<&RawValue>::deserialize(deserializer)? else {
        return Ok(None);
    };

    let json = raw.get();
    if !json.starts_with('{') {
        return Err(D::Error::custom("expected a latency object"));
    }

    // The upstream public protocol can add fields. The private IPC type
    // deliberately rejects fields that the host has not projected.
    #[derive(Deserialize)]
    struct Sample {
        count: u64,
        p50_us: u64,
        p90_us: u64,
        p95_us: u64,
        p99_us: u64,
        max_us: u64,
    }
    let Sample {
        count,
        p50_us,
        p90_us,
        p95_us,
        p99_us,
        max_us,
    } = serde_json::from_str(json).map_err(D::Error::custom)?;
    let latency = HubLatency {
        count,
        p50_us,
        p90_us,
        p95_us,
        p99_us,
        max_us,
    };
    if !latency.valid() {
        return Err(D::Error::custom("invalid latency statistics"));
    }

    Ok(Some(latency))
}

pub(super) fn parse(bytes: &[u8]) -> Result<HubStats, Fault> {
    if !bytes.trim_ascii_start().starts_with(b"{") {
        return Err(Fault::Protocol);
    }

    let stats: StatsJson = serde_json::from_slice(bytes).map_err(|_| Fault::Protocol)?;
    Ok(HubStats {
        rss_bytes: stats.rss_bytes,
        anon_bytes: stats.anon_bytes,
        private_commit_bytes: stats.private_commit_bytes,
        tasks: stats.tasks,
        control_latency: stats.control_latency,
        store_commit_latency: stats.store_commit_latency,
        wake_latency: stats.wake_latency,
        agent_start_latency: stats.agent_start_latency,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_stats_and_ignores_extra_fields() {
        let stats = parse(
            br#"{
                "rss_bytes": null,
                "anon_bytes": 12,
                "tasks": 0,
                "control_latency": {
                    "count": 1, "p50_us": 4, "p90_us": 4, "p95_us": 4,
                    "p99_us": 4, "max_us": 4, "extra": true
                },
                "store_commit_latency": null,
                "wake_latency": null,
                "extra": {"message": "ignored"}
            }"#,
        )
        .expect("valid stats");

        assert_eq!(
            stats,
            HubStats {
                rss_bytes: None,
                anon_bytes: Some(12),
                private_commit_bytes: None,
                tasks: Some(0),
                control_latency: Some(HubLatency {
                    count: 1,
                    p50_us: 4,
                    p90_us: 4,
                    p95_us: 4,
                    p99_us: 4,
                    max_us: 4,
                }),
                store_commit_latency: None,
                wake_latency: None,
                agent_start_latency: None,
            }
        );
    }

    #[test]
    fn rejects_invalid_stats() {
        for json in [
            r#"[null,null,null,null,null,null,null,null]"#,
            r#"{"control_latency":null,"store_commit_latency":null}"#,
            r#"{"rss_bytes":null,"store_commit_latency":null}"#,
            r#"{"rss_bytes":null,"control_latency":null}"#,
            r#"{"rss_bytes":null,"control_latency":null,"store_commit_latency":null"#,
            r#"{"rss_bytes":null,"control_latency":null,"store_commit_latency":null,"tasks":null,"tasks":0}"#,
            r#"{"rss_bytes":null,"control_latency":[1,2,3,4,5,6],"store_commit_latency":null}"#,
            r#"{"rss_bytes":null,"control_latency":{"count":0,"p50_us":1,"p90_us":2,"p95_us":3,"p99_us":4,"max_us":5},"store_commit_latency":null}"#,
            r#"{"rss_bytes":null,"control_latency":{"count":1,"p50_us":2,"p90_us":1,"p95_us":3,"p99_us":4,"max_us":5},"store_commit_latency":null}"#,
            r#"{"rss_bytes":null,"control_latency":{"count":1,"count":1,"p50_us":1,"p90_us":2,"p95_us":3,"p99_us":4,"max_us":5},"store_commit_latency":null}"#,
        ] {
            assert!(
                matches!(parse(json.as_bytes()), Err(Fault::Protocol)),
                "{json}"
            );
        }
    }
}
