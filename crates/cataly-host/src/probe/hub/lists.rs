use super::{key, rows};
use cataly_protocol::{Fault, JobSummary, WorkerSummary};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::collections::HashSet;

#[derive(Deserialize)]
struct Workers<'a> {
    #[serde(borrow)]
    workers: &'a RawValue,
}

#[derive(Deserialize)]
struct Jobs<'a> {
    #[serde(borrow)]
    jobs: &'a RawValue,
}

#[derive(Deserialize)]
struct Worker<'a> {
    #[serde(borrow)]
    name: Cow<'a, str>,
    #[serde(borrow)]
    state: Cow<'a, str>,
    lanes: u32,
    lanes_max: u32,
}

#[derive(Deserialize)]
struct Job<'a> {
    #[serde(borrow)]
    name: Cow<'a, str>,
    enabled: bool,
    dry_run: bool,
    held: bool,
    needs_ack: bool,
    error_streak: i64,
    #[serde(borrow)]
    last_error: Option<&'a RawValue>,
}

fn wrapper<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, Fault> {
    // Serde also accepts positional arrays for structs.
    if bytes.trim_ascii_start().first() != Some(&b'{') {
        return Err(Fault::Protocol);
    }
    serde_json::from_slice(bytes).map_err(|_| Fault::Protocol)
}

pub(super) fn workers(bytes: &[u8]) -> Result<WorkerSummary, Fault> {
    worker_rows(wrapper::<Workers>(bytes)?.workers)
}

pub(super) fn worker_rows(raw: &RawValue) -> Result<WorkerSummary, Fault> {
    let entries = rows(raw.get().as_bytes())?;
    let mut names = HashSet::with_capacity(entries.len());
    let mut summary = WorkerSummary::default();
    for entry in entries {
        let worker: Worker = serde_json::from_str(entry.get()).map_err(|_| Fault::Protocol)?;
        if !key(&worker.name)
            || !names.insert(worker.name)
            || worker.lanes_max == 0
            || worker.lanes > worker.lanes_max
        {
            return Err(Fault::Protocol);
        }
        match worker.state.as_ref() {
            "idle" => summary.idle += 1,
            "online" => summary.online += 1,
            "offline" => summary.offline += 1,
            "refused" => summary.refused += 1,
            "incompatible" => summary.incompatible += 1,
            _ => return Err(Fault::Protocol),
        }
        summary.total += 1;
        summary.lanes_max = summary
            .lanes_max
            .checked_add(worker.lanes_max)
            .ok_or(Fault::Protocol)?;
        // Each contribution is bounded by its checked capacity.
        summary.lanes += worker.lanes;
    }
    Ok(summary)
}

pub(super) fn jobs(bytes: &[u8]) -> Result<JobSummary, Fault> {
    let entries = rows(wrapper::<Jobs>(bytes)?.jobs.get().as_bytes())?;
    let mut names = HashSet::with_capacity(entries.len());
    let mut summary = JobSummary::default();
    for entry in entries {
        let job: Job = serde_json::from_str(entry.get()).map_err(|_| Fault::Protocol)?;
        if !key(&job.name)
            || !names.insert(job.name)
            || job.error_streak < 0
            || job.last_error.is_some_and(|e| !e.get().starts_with('"'))
        {
            return Err(Fault::Protocol);
        }
        summary.total += 1;
        summary.enabled += u32::from(job.enabled);
        summary.dry_run += u32::from(job.dry_run);
        summary.held += u32::from(job.held);
        summary.needs_ack += u32::from(job.needs_ack);
        summary.errors += u32::from(job.error_streak > 0 || job.last_error.is_some());
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_positional_wrappers_and_invalid_workers() {
        assert!(workers(b"[[]]").is_err());
        assert!(jobs(b"[[]]").is_err());
        for input in [
            r#"{"workers":[{"name":"a","state":"unknown","lanes":0,"lanes_max":1}]}"#,
            r#"{"workers":[{"name":"a","state":"online","lanes":2,"lanes_max":1}]}"#,
            r#"{"workers":[{"name":"a","state":"idle","lanes":0,"lanes_max":1},
                           {"name":"\u0061","state":"online","lanes":1,"lanes_max":1}]}"#,
            r#"{"workers":[{"name":"a","state":"online","lanes":4294967295,"lanes_max":4294967295},
                           {"name":"b","state":"online","lanes":1,"lanes_max":1}]}"#,
        ] {
            assert!(workers(input.as_bytes()).is_err());
        }
    }

    #[test]
    fn counts_each_failing_job_once_and_rejects_malformed_errors() {
        let input = br#"{"jobs":[
            {"name":"a","enabled":true,"dry_run":false,"held":false,"needs_ack":false,
             "error_streak":1,"last_error":"first\nsecond"},
            {"name":"b","enabled":false,"dry_run":true,"held":true,"needs_ack":true,
             "error_streak":0,"last_error":"reason"},
            {"name":"c","enabled":true,"dry_run":false,"held":false,"needs_ack":false,
             "error_streak":1,"last_error":null}
        ]}"#;
        assert_eq!(jobs(input).unwrap().errors, 3);
        for fields in [
            r#""error_streak":-1"#,
            r#""error_streak":0,"last_error":{}"#,
        ] {
            let input = format!(
                r#"{{"jobs":[{{"name":"a","enabled":true,"dry_run":false,
                   "held":false,"needs_ack":false,{fields}}}]}}"#
            );
            assert!(jobs(input.as_bytes()).is_err());
        }
    }
}
