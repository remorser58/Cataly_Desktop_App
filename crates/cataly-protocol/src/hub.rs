//! Closed projections of saved public hub exports. The only text is a release version.

use serde::{Deserialize, Serialize};

const MAX_ITEMS: u32 = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum HubArea {
    Hub,
    Work,
    Workers,
    Jobs,
    Stats,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum HubReport {
    Hub(HubSummary),
    Work(WorkSummary),
    Workers(WorkerSummary),
    Jobs(JobSummary),
    Stats(HubStats),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubSummary {
    pub version: String,
    pub protocol: u32,
    pub uptime_s: u64,
    pub jobs: u32,
    pub jobs_running: u32,
    pub task_restarts: u64,
    pub panics: u64,
    pub config_error: bool,
    pub sessions_refused: bool,
    pub lead_configured: bool,
    pub omp_meets_minimum: Option<bool>,
    pub omp_probe_error: Option<bool>,
    pub resumed_lanes: Option<u32>,
    pub workers: WorkerSummary,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkSummary {
    pub total: u32,
    pub starting: u32,
    pub running: u32,
    pub held: u32,
    pub claimed: u32,
    pub rejected: u32,
    pub closing: u32,
    pub closed: u32,
    pub damaged: u32,
    pub live: u32,
    pub approvals: u32,
    pub delivery_doubts: u32,
    pub report_errors: u32,
    pub queue_errors: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerSummary {
    pub total: u32,
    pub idle: u32,
    pub online: u32,
    pub offline: u32,
    pub refused: u32,
    pub incompatible: u32,
    pub lanes: u32,
    pub lanes_max: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobSummary {
    pub total: u32,
    pub enabled: u32,
    pub dry_run: u32,
    pub held: u32,
    pub needs_ack: u32,
    pub errors: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubStats {
    pub rss_bytes: Option<u64>,
    pub anon_bytes: Option<u64>,
    pub private_commit_bytes: Option<u64>,
    pub tasks: Option<u64>,
    pub control_latency: Option<HubLatency>,
    pub store_commit_latency: Option<HubLatency>,
    pub wake_latency: Option<HubLatency>,
    pub agent_start_latency: Option<HubLatency>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubLatency {
    pub count: u64,
    pub p50_us: u64,
    pub p90_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
}

impl HubLatency {
    pub fn valid(&self) -> bool {
        self.count != 0
            && self.p50_us <= self.p90_us
            && self.p90_us <= self.p95_us
            && self.p95_us <= self.p99_us
            && self.p99_us <= self.max_us
    }
}

fn release_version(version: &str) -> bool {
    let mut parts = version.split('.');
    version.len() <= 32
        && (0..3).all(|_| {
            parts.next().is_some_and(|part| {
                !part.is_empty()
                    && (part.len() == 1 || !part.starts_with('0'))
                    && part.bytes().all(|b| b.is_ascii_digit())
            })
        })
        && parts.next().is_none()
}

fn valid_states(total: u32, states: &[u32]) -> bool {
    total <= MAX_ITEMS && states.iter().copied().try_fold(0, u32::checked_add) == Some(total)
}

impl WorkerSummary {
    fn valid(&self) -> bool {
        valid_states(
            self.total,
            &[
                self.idle,
                self.online,
                self.offline,
                self.refused,
                self.incompatible,
            ],
        ) && (self.total..=8 * self.total).contains(&self.lanes_max)
            && self.lanes <= self.lanes_max
    }
}

impl WorkSummary {
    fn valid(&self) -> bool {
        if !valid_states(
            self.total,
            &[
                self.starting,
                self.running,
                self.held,
                self.claimed,
                self.rejected,
                self.closing,
                self.closed,
                self.damaged,
            ],
        ) {
            return false;
        }
        // Damaged rows have only a state. Each other row can have a list of dialogs.
        let intact = self.total - self.damaged;
        self.live <= intact
            && self.approvals <= intact * MAX_ITEMS
            && self.delivery_doubts <= intact
            && self.report_errors <= intact
            && self.queue_errors <= intact
    }
}

impl HubReport {
    pub fn valid(&self, area: HubArea) -> bool {
        match (area, self) {
            (HubArea::Hub, Self::Hub(h)) => {
                h.protocol == 1
                    && release_version(&h.version)
                    && h.jobs <= MAX_ITEMS
                    && h.jobs_running <= h.jobs
                    && h.omp_meets_minimum.is_some() == h.omp_probe_error.is_some()
                    && h.resumed_lanes.is_none_or(|n| n <= MAX_ITEMS)
                    && h.workers.valid()
            }
            (HubArea::Work, Self::Work(w)) => w.valid(),
            (HubArea::Workers, Self::Workers(w)) => w.valid(),
            (HubArea::Jobs, Self::Jobs(j)) => {
                j.total <= MAX_ITEMS
                    && j.enabled <= j.total
                    && j.dry_run <= j.total
                    && j.held <= j.total
                    && j.needs_ack <= j.total
                    && j.errors <= j.total
            }
            (HubArea::Stats, Self::Stats(s)) => {
                s.control_latency.as_ref().is_none_or(HubLatency::valid)
                    && s.store_commit_latency
                        .as_ref()
                        .is_none_or(HubLatency::valid)
                    && s.wake_latency.as_ref().is_none_or(HubLatency::valid)
                    && s.agent_start_latency.as_ref().is_none_or(HubLatency::valid)
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_disallows_metadata_and_inconsistent_nested_reports() {
        let hub = HubSummary {
            version: "0.2.25".into(),
            protocol: 1,
            uptime_s: 60,
            jobs: 3,
            jobs_running: 1,
            task_restarts: 0,
            panics: 0,
            config_error: false,
            sessions_refused: false,
            lead_configured: true,
            omp_meets_minimum: Some(true),
            omp_probe_error: Some(false),
            resumed_lanes: None,
            workers: WorkerSummary::default(),
        };
        let valid = |h| HubReport::Hub(h).valid(HubArea::Hub);
        assert!(valid(hub.clone()));
        for version in [
            "0.2.25+private",
            "0.2.25-rc1",
            "0.02.25",
            "0..25",
            "0.2",
            "0.2.25.0",
            "0.2.12345678901234567890123456789",
        ] {
            assert!(!valid(HubSummary {
                version: version.into(),
                ..hub.clone()
            }));
        }
        assert!(!valid(HubSummary {
            protocol: 2,
            ..hub.clone()
        }));
        assert!(!valid(HubSummary {
            omp_probe_error: None,
            ..hub.clone()
        }));
        assert!(!valid(HubSummary {
            workers: WorkerSummary {
                idle: 1,
                ..WorkerSummary::default()
            },
            ..hub
        }));
    }

    #[test]
    fn state_partitions_and_per_row_limits_cannot_wrap() {
        let work = |w| HubReport::Work(w).valid(HubArea::Work);
        assert!(!work(WorkSummary {
            starting: u32::MAX,
            closed: 1,
            ..WorkSummary::default()
        }));
        let rows = WorkSummary {
            total: 2,
            running: 1,
            damaged: 1,
            live: 1,
            approvals: 1024,
            ..WorkSummary::default()
        };
        assert!(work(rows.clone()));
        assert!(!work(WorkSummary {
            approvals: 1025,
            ..rows.clone()
        }));
        assert!(!work(WorkSummary { live: 2, ..rows }));

        let workers = |lanes, lanes_max| {
            HubReport::Workers(WorkerSummary {
                total: 2,
                online: 2,
                lanes,
                lanes_max,
                ..WorkerSummary::default()
            })
            .valid(HubArea::Workers)
        };
        assert!(workers(16, 16));
        assert!(!workers(0, 1));
        assert!(!workers(0, 17));
        assert!(!workers(3, 2));
    }

    #[test]
    fn rejects_empty_or_unordered_latency_and_extra_wire_fields() {
        let sample = HubLatency {
            count: 100,
            p50_us: 1,
            p90_us: 2,
            p95_us: 3,
            p99_us: 4,
            max_us: 4,
        };
        let valid = |latency| {
            HubReport::Stats(HubStats {
                rss_bytes: None,
                anon_bytes: None,
                private_commit_bytes: None,
                tasks: None,
                control_latency: None,
                store_commit_latency: None,
                wake_latency: None,
                agent_start_latency: Some(latency),
            })
            .valid(HubArea::Stats)
        };
        assert!(valid(sample));
        assert!(!valid(HubLatency { count: 0, ..sample }));
        assert!(!valid(HubLatency {
            p95_us: 1,
            ..sample
        }));
        let mut wire = serde_json::json!({"stats": {"wake_latency": sample}});
        assert!(serde_json::from_value::<HubReport>(wire.clone()).is_ok());
        wire["stats"]["wake_latency"]["session"] = "private".into();
        assert!(serde_json::from_value::<HubReport>(wire).is_err());
    }
}
