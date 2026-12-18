//! One untrusted public `cataly status [area] --json` export. No discovery,
//! socket, session control, config lookup, or assumption that this is live.
mod lists;
mod stats;
mod work;

use super::receipt::storage;
use cataly_protocol::{Fault, HubArea, HubReport, HubSummary};
use serde::{
    Deserialize, Deserializer,
    de::{self, SeqAccess, Visitor},
};
use serde_json::value::RawValue;
use std::{
    fmt,
    io::{self, Write},
    path::Path,
    process::ExitCode,
    time::{Duration, Instant},
};

const LIMIT: usize = 1 << 20;

fn key(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= 256 && !name.contains(char::is_control)
}

/// Bound collection before allocating an index. Each row borrows the input;
/// titles, messages, credentials and paths are not part of the projection.
fn rows(bytes: &[u8]) -> Result<Vec<&RawValue>, Fault> {
    struct Rows;
    impl<'de> Visitor<'de> for Rows {
        type Value = Vec<&'de RawValue>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("bounded object array")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut result = Vec::new();
            while let Some(item) = seq.next_element::<&RawValue>()? {
                if result.len() == 1024 || !item.get().starts_with('{') {
                    return Err(de::Error::custom("invalid status row"));
                }
                result.push(item);
            }
            Ok(result)
        }
    }
    let mut input = serde_json::Deserializer::from_slice(bytes);
    let items = input.deserialize_seq(Rows).map_err(|_| Fault::Protocol)?;
    input.end().map_err(|_| Fault::Protocol)?;
    Ok(items)
}

// Do not deserialize or pass through the actual string, including an error
// message that may contain credentials. Require explicit null for absence.
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    match <&RawValue>::deserialize(d)?.get().as_bytes().first() {
        Some(b'"') => Ok(true),
        Some(b'n') => Ok(false),
        _ => Err(de::Error::custom("expected nullable text")),
    }
}

#[derive(Deserialize)]
struct Status<'a> {
    version: &'a str,
    protocol: u32,
    uptime_s: u64,
    jobs: u32,
    jobs_running: u32,
    task_restarts: u64,
    panics: u64,
    #[serde(deserialize_with = "present")]
    config_error: bool,
    #[serde(deserialize_with = "present")]
    sessions_refused: bool,
    #[serde(deserialize_with = "present")]
    lead: bool,
    #[serde(borrow)]
    omp: &'a RawValue,
    #[serde(borrow)]
    resumed: &'a RawValue,
    #[serde(borrow)]
    workers: Option<&'a RawValue>,
}

fn nullable<'a, T: Deserialize<'a>>(raw: &'a RawValue) -> Result<Option<T>, Fault> {
    match raw.get() {
        "null" => Ok(None),
        text if text.starts_with('{') => serde_json::from_str(text)
            .map(Some)
            .map_err(|_| Fault::Protocol),
        _ => Err(Fault::Protocol),
    }
}

fn hub(bytes: &[u8]) -> Result<HubSummary, Fault> {
    #[derive(Deserialize)]
    struct Probe {
        meets_minimum: bool,
        #[serde(deserialize_with = "present")]
        error: bool,
    }
    #[derive(Deserialize)]
    struct Resumed {
        lanes: u32,
    }
    let status: Status = serde_json::from_slice(bytes).map_err(|_| Fault::Protocol)?;
    if status.protocol != 1 {
        return Err(Fault::Unsupported);
    }
    if status.version.len() > 32 {
        return Err(Fault::Protocol);
    }
    let omp = nullable::<Probe>(status.omp)?;
    Ok(HubSummary {
        version: status.version.into(),
        protocol: status.protocol,
        uptime_s: status.uptime_s,
        jobs: status.jobs,
        jobs_running: status.jobs_running,
        task_restarts: status.task_restarts,
        panics: status.panics,
        config_error: status.config_error,
        sessions_refused: status.sessions_refused,
        lead_configured: status.lead,
        omp_meets_minimum: omp.as_ref().map(|o| o.meets_minimum),
        omp_probe_error: omp.map(|o| o.error),
        resumed_lanes: nullable::<Resumed>(status.resumed)?.map(|r| r.lanes),
        workers: status
            .workers
            .map(lists::worker_rows)
            .transpose()?
            .unwrap_or_default(),
    })
}

fn project(area: HubArea, bytes: &[u8]) -> Result<HubReport, Fault> {
    if bytes.len() > LIMIT {
        return Err(Fault::TooLarge);
    }
    if std::str::from_utf8(bytes).is_err()
        || (area != HubArea::Work && !bytes.trim_ascii_start().starts_with(b"{"))
    {
        return Err(Fault::Protocol);
    }
    let report = match area {
        HubArea::Hub => HubReport::Hub(hub(bytes)?),
        HubArea::Work => HubReport::Work(work::parse(bytes)?),
        HubArea::Workers => HubReport::Workers(lists::workers(bytes)?),
        HubArea::Jobs => HubReport::Jobs(lists::jobs(bytes)?),
        HubArea::Stats => HubReport::Stats(stats::parse(bytes)?),
    };
    if !report.valid(area) {
        return Err(Fault::Protocol);
    }
    Ok(report)
}

pub(crate) fn snapshot(area: HubArea, path: &Path) -> Result<HubReport, Fault> {
    if !path.is_absolute() || path.extension().is_none_or(|s| s != "json") {
        return Err(Fault::InvalidPath);
    }
    let bytes = storage::read(path, LIMIT).map_err(|e| match e.kind() {
        io::ErrorKind::WouldBlock => Fault::Busy,
        io::ErrorKind::FileTooLarge => Fault::TooLarge,
        io::ErrorKind::NotFound => Fault::Missing,
        _ => Fault::Denied,
    })?;
    project(area, &bytes)
}

fn input() -> Result<Vec<u8>, Fault> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let until = Instant::now() + Duration::from_secs(5);
    let stdin = io::stdin();
    let mut out = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        let left = until
            .checked_duration_since(Instant::now())
            .ok_or(Fault::Deadline)?;
        let timeout = Timespec::try_from(left).map_err(|_| Fault::Deadline)?;
        let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
        if poll(&mut fds, Some(&timeout)).map_err(|_| Fault::Unavailable)? == 0 {
            return Err(Fault::Deadline);
        }
        let n = rustix::io::read(&stdin, &mut buf).map_err(|_| Fault::Unavailable)?;
        if n == 0 {
            return Ok(out);
        }
        if n > LIMIT - out.len() {
            return Err(Fault::TooLarge);
        }
        out.extend_from_slice(&buf[..n]);
    }
}

pub(crate) fn cli(area: &str) -> ExitCode {
    let area = match area {
        "hub" => HubArea::Hub,
        "work" => HubArea::Work,
        "workers" => HubArea::Workers,
        "jobs" => HubArea::Jobs,
        "stats" => HubArea::Stats,
        _ => return ExitCode::from(2),
    };
    match input().and_then(|bytes| project(area, &bytes)) {
        Ok(report) => {
            let mut out = io::stdout().lock();
            if serde_json::to_writer(&mut out, &report).is_ok() && writeln!(out).is_ok() {
                return ExitCode::SUCCESS;
            }
        }
        Err(fault) => {
            let _ = writeln!(io::stderr().lock(), "inspect-hub: {fault:?} retry=never");
        }
    }
    ExitCode::from(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_probe_and_recovery_are_not_inferred_from_missing_evidence() {
        let mut status = serde_json::json!({
            "version": "0.2.25", "protocol": 1, "uptime_s": 30, "jobs": 2, "jobs_running": 1,
            "task_restarts": 0, "panics": 0, "config_error": "private", "sessions_refused": "private",
            "lead": "private", "resumed": null, "omp": null, "socket": "/private/hub.sock"
        });
        let read = |v: &serde_json::Value| project(HubArea::Hub, &serde_json::to_vec(v).unwrap());
        let report = read(&status).unwrap();
        assert!(!serde_json::to_string(&report).unwrap().contains("private"));
        let HubReport::Hub(first) = report else {
            panic!()
        };
        assert!(first.lead_configured && first.config_error && first.sessions_refused);
        assert_eq!(first.omp_probe_error, None);
        assert_eq!(first.resumed_lanes, None);

        status["omp"] = serde_json::json!({"meets_minimum":false,"error":"private"});
        status["resumed"] = serde_json::json!({"lanes":0,"lead":false});
        let HubReport::Hub(next) = read(&status).unwrap() else {
            panic!()
        };
        assert_eq!(next.omp_probe_error, Some(true));
        assert_eq!(next.resumed_lanes, Some(0));
        status["protocol"] = 2.into();
        assert_eq!(read(&status), Err(Fault::Unsupported));
        status["protocol"] = 1.into();
        status["omp"] = serde_json::json!([true, null]);
        assert_eq!(read(&status), Err(Fault::Protocol));
    }
}
