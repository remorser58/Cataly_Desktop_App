use super::*;
use cataly_core::Execution;
use std::io::BufReader;

// OMP 19.7.1 rpc-ui, isolated HOME, no model calls. Project paths, IDs and
// the command catalog are redacted. Mutations below are synthetic faults.
const SUCCESS: &str = include_str!("../tests/fixtures/success.jsonl");
const CANCEL: &str = include_str!("../tests/fixtures/cancel.jsonl");
const PERSISTENCE_ERROR: &str = "{\"type\":\"notice\",\"level\":\"error\",\"source\":\"session-persistence\",\"message\":\"EACCES\"}\n";

fn observe(bytes: &[u8]) -> Snapshot {
    replay(BufReader::with_capacity(17, bytes), "sid", "job")
}

#[test]
fn no_cut_before_the_target_response_proves_termination() {
    for (trace, expected) in [(SUCCESS, Outcome::Succeeded), (CANCEL, Outcome::Cancelled)] {
        let bytes = trace.as_bytes();
        // Includes splits within UTF-8, isSettled=true, and the abort_bash ACK.
        for end in 0..bytes.len() {
            let s = observe(&bytes[..end]);
            assert_eq!(s.execution, Execution::Unconfirmed, "cut at {end}");
            assert_eq!(s.outcome, Outcome::Unknown, "cut at {end}");
        }
        assert_eq!(
            observe(bytes),
            Snapshot {
                connection: Connection::Disconnected,
                execution: Execution::Ended,
                outcome: expected,
                storage: Storage::Unconfirmed,
            }
        );
    }
}

#[test]
fn command_result_and_storage_are_independent() {
    let s = observe(format!("{SUCCESS}{PERSISTENCE_ERROR}").as_bytes());
    assert_eq!(
        (s.outcome, s.storage),
        (Outcome::Succeeded, Storage::Failed)
    );
    let partial = format!("{CANCEL}{{\"type\":");
    assert_eq!(observe(partial.as_bytes()).outcome, Outcome::Cancelled);
}

#[test]
fn invalid_identity_or_framing_cannot_attribute_a_result() {
    let result = SUCCESS.lines().last().unwrap();
    let state = SUCCESS
        .lines()
        .find(|line| line.contains("get_state"))
        .unwrap();
    for trace in [
        format!("{SUCCESS}{result}\n"),
        format!("{SUCCESS}{}\n", state.replace("sid", "other")),
        format!("{SUCCESS}{CANCEL}"),
        format!("{result}\n{SUCCESS}"),
        SUCCESS.replace("\"job\"", "\"other\""),
        SUCCESS.replace("\"state\"", "\"job\""),
        SUCCESS.replace("\"protocolVersion\":1", "\"protocolVersion\":2"),
        SUCCESS.replace("available_commands_update", "unknown_control"),
        SUCCESS.replace("\"cancelled\":false,", ""),
        SUCCESS.replace("\"cancelled\":false", "\"cancelled\":null"),
        SUCCESS.replace("\"exitCode\":0", "\"exitCode\":0,\"exitCode\":1"),
        SUCCESS.replace("\"output\":\"한글\"", "\"output\":[]"),
    ] {
        let s = observe(trace.as_bytes());
        assert_eq!(s.connection, Connection::NeedsReview, "{trace}");
        assert_eq!(s.outcome, Outcome::Unknown);
    }
}

#[test]
fn incomplete_or_failed_work_is_not_success() {
    for (fields, execution, outcome) in [
        ("", Execution::Unconfirmed, Outcome::Unknown),
        ("\"exitCode\":1,", Execution::Ended, Outcome::Failed),
        (
            "\"exitCode\":0,\"timedOut\":true,",
            Execution::Ended,
            Outcome::Failed,
        ),
        (
            "\"exitCode\":0,\"outputIncomplete\":true,",
            Execution::Ended,
            Outcome::Unknown,
        ),
        (
            "\"exitCode\":0,\"backgroundJobs\":[{}],",
            Execution::Unconfirmed,
            Outcome::Unknown,
        ),
    ] {
        let trace = SUCCESS.replace("\"exitCode\":0,", fields);
        let s = observe(trace.as_bytes());
        assert_eq!((s.execution, s.outcome), (execution, outcome), "{fields}");
    }
}

#[test]
fn physical_frame_limit_includes_newline() {
    let result = SUCCESS.lines().last().unwrap();
    let mut trace = SUCCESS.trim_end().to_owned();
    trace.extend(std::iter::repeat_n(
        ' ',
        MAX_FRAME_BYTES as usize - result.len() - 1,
    ));
    trace.push('\n');
    assert_eq!(observe(trace.as_bytes()).outcome, Outcome::Succeeded);
    trace.insert(trace.len() - 1, ' ');
    assert_eq!(
        observe(trace.as_bytes()).connection,
        Connection::NeedsReview
    );
}
