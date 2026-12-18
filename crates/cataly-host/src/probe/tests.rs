use super::*;

pub(super) const READY: &str = r#"{"type":"ready","protocolVersion":1,"maxFrameBytes":1048576}"#;
pub(super) const STATE: &str = r#"{"type":"response","command":"get_state","success":true,"id":"probe","data":{"sessionId":"sid","isSettled":true,"isCompacting":false,"isStreaming":false,"hasPendingAsyncWork":false,"queuedMessageCount":0,"messageCount":0,"model":{"provider":"cataly-local","id":"offline"}}}"#;

// A local pipe peer, not a model. Require exactly one request and EOF before
// replying; a host that waits for the reply before closing stdin will stall.
fn peer(script: &str, budget: Duration) -> Result<(), Failure> {
    let mut command = Command::new("/bin/sh");
    command.env_clear().args(["-ec", script]);
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .unwrap()
        .block_on(supervise::run(command, "sid", budget, None))
}

fn exchange(after: &str) -> Result<(), Failure> {
    peer(
        &format!(
            r#"
        printf '%s\n' '{READY}'
        IFS= read -r request
        test "$request" = '{{"type":"get_state","id":"probe"}}'
        if IFS= read -r another; then exit 3; fi
        printf '%s\n' '{STATE}'
        {after}
    "#
        ),
        Duration::from_secs(2),
    )
}

#[test]
fn one_shot_stage_prefers_unconfirmed_cleanup() {
    for (stage, name) in [
        (Stage::Prepare, "prepare"),
        (Stage::Confinement, "confinement"),
        (Stage::Ready, "ready"),
        (Stage::State, "state"),
        (Stage::Shutdown, "shutdown"),
    ] {
        assert_eq!(stage.evidence(Fault::Deadline), (Fault::Deadline, name));
        assert_eq!(
            stage.evidence(Failure::Cleanup.fault()),
            (Fault::Cleanup, "cleanup")
        );
    }
}

#[test]
fn drain_after_stdin_close_includes_late_errors_and_exit_status() {
    assert_eq!(exchange("/usr/bin/head -c 131072 /dev/zero >&2"), Ok(()));
    assert_eq!(exchange("exit 13"), Err(Failure::Exit));
    assert_eq!(exchange("printf '{'"), Err(Failure::Truncated));
    assert_eq!(exchange(&format!("echo '{STATE}'")), Err(Failure::Protocol));
    assert_eq!(
        exchange(r#"echo '{"type":"notice","level":"error","source":"session-persistence"}'"#),
        Err(Failure::Storage)
    );
}

#[test]
fn only_the_requested_empty_ephemeral_session_is_verified() {
    use crate::rpc::{Expected, Signal, decode};
    for invalid in [
        STATE.replace("sid", "other"),
        STATE.replace("probe", "stale"),
        STATE.replace("get_state", "abort_bash"),
        STATE.replace("cataly-local", "other"),
        STATE.replace("\"messageCount\":0", "\"messageCount\":1"),
        STATE.replace("\"queuedMessageCount\":0", "\"queuedMessageCount\":1"),
        STATE.replace("\"isSettled\":true,", ""),
        STATE.replace("\"isSettled\":true", "\"isSettled\":false"),
        STATE.replace("\"isStreaming\":false", "\"isStreaming\":true"),
        STATE.replace(
            "\"hasPendingAsyncWork\":false",
            "\"hasPendingAsyncWork\":true",
        ),
        STATE.replace("\"isCompacting\":false", "\"isCompacting\":null"),
        STATE.replace("\"sessionId\"", "\"sessionFile\":\"saved\",\"sessionId\""),
    ] {
        assert!(
            !matches!(
                decode(invalid.as_bytes(), "sid", Expected::Probe("probe")),
                Ok(Signal::Session)
            ),
            "{invalid}"
        );
    }
}

#[test]
fn missing_ready_and_unterminated_oversized_frames_stop_the_probe() {
    assert_eq!(
        peer("exit 0", Duration::from_secs(1)),
        Err(Failure::Protocol)
    );
    assert_eq!(
        peer("/usr/bin/head -c 1048576 /dev/zero", Duration::from_secs(2)),
        Err(Failure::Oversize)
    );
}

#[test]
fn deadline_also_covers_the_last_pipe_holder_and_process_exit() {
    let budget = Duration::from_millis(250);
    // Keep stdout open after the leader exits, then test the opposite case.
    assert_eq!(
        peer("/bin/sleep 5 & exit 0", budget),
        Err(Failure::Deadline)
    );
    let script =
        format!("echo '{READY}'; read -r req; echo '{STATE}'; exec 1>&-; exec /bin/sleep 5");
    assert_eq!(peer(&script, budget), Err(Failure::Deadline));
}

#[test]
fn cancellation_requires_both_replies_and_a_clean_drain() {
    use cataly_core::{CancelCheck, Outcome};
    use std::time::Instant;

    let session = "0123abcd-4567-489a-8def-0123456789ab";
    let state = STATE.replace("sid", session);
    let trace = include_str!("../../tests/fixtures/cancel.jsonl");
    let mut replies = trace.lines().rev();
    let bash = replies.next().unwrap();
    let abort = replies.next().unwrap();
    let storage = r#"{"type":"notice","level":"error","source":"session-persistence"}"#;

    let run = |state: &str, requests: &str, replies: &str| {
        let script = format!(
            r#"
            printf '%s\n' '{READY}'
            IFS= read -r req
            test "$req" = '{{"type":"get_state","id":"probe"}}'
            printf '%s\n' '{state}'
            {requests}
            if IFS= read -r extra || [ -n "$extra" ]; then exit 5; fi
            {replies}
            "#
        );
        let mut command = Command::new("/bin/sh");
        command.env_clear().args(["-ec", &script]);
        let now = Instant::now();
        let mut check = CancelCheck::new(session, "0123abcd", now + Duration::from_secs(10));
        assert!(check.decide("RUN-ONCE 0123abcd", now));
        let (channel, _controller) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut review = Review {
            check,
            channel: channel.into(),
            receipt: None,
        };
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap()
            .block_on(supervise::run(
                command,
                session,
                Duration::from_secs(2),
                Some(&mut review),
            ));
        (result, review.check)
    };
    let exchange = |replies: &str| {
        run(
            &state,
            r#"
            IFS= read -r job
            IFS= read -r cancel
            test "$job" = '{"type":"bash","id":"job","command":"sleep 2"}'
            test "$cancel" = '{"type":"abort_bash","id":"cancel"}'
            "#,
            replies,
        )
    };
    let lines = |frames: &[&str]| format!("printf '%s\\n' '{}'", frames.join("' '"));

    for frames in [[abort, bash], [bash, abort]] {
        let (result, check) = exchange(&lines(&frames));
        assert!(result.is_ok());
        assert!(check.verified());
        assert!(matches!(check.snapshot().outcome, Outcome::Cancelled));
    }

    let (result, check) = exchange(&lines(&[abort]));
    assert!(result.is_err());
    assert!(check.started());
    assert!(check.snapshot().outcome == Outcome::Unknown);
    assert!(!check.verified());

    let completed = bash
        .replace(r#""cancelled":true"#, r#""cancelled":false,"exitCode":0"#)
        .replace(r#"[cancelled]\n"#, "");
    let (_, check) = exchange(&lines(&[&completed, abort]));
    assert!(matches!(check.snapshot().outcome, Outcome::Succeeded));
    assert!(!check.verified());

    let (_, check) = exchange(&lines(&[bash]));
    assert!(matches!(check.snapshot().outcome, Outcome::Cancelled));
    assert!(!check.verified());

    let (result, check) = exchange(&lines(&[abort, bash, bash]));
    assert!(result.is_err());
    assert!(check.snapshot().outcome == Outcome::Unknown);
    assert!(!check.verified());

    for frames in [[storage, abort, bash], [bash, storage, abort]] {
        let (result, check) = exchange(&lines(&frames));
        assert_eq!(result, Err(Failure::Storage));
        assert!(matches!(
            diagnostic_reply(result, Some(&check)),
            Reply::Incomplete {
                outcome: wire::CommandOutcome::Cancelled,
                storage_failed: true,
                cleanup_failed: false
            }
        ));
        assert!(matches!(
            diagnostic_reply(Err(Failure::Cleanup), Some(&check)),
            Reply::Incomplete {
                outcome: wire::CommandOutcome::Cancelled,
                storage_failed: true,
                cleanup_failed: true
            }
        ));
    }

    let wrong_id = abort.replace(r#""id":"cancel""#, r#""id":"other""#);
    let partial = format!(
        "{}\nprintf '%s' '{}'",
        lines(&[abort]),
        &bash[..bash.len() - 1]
    );
    for replies in [
        lines(&[bash, &wrong_id]),
        partial,
        lines(&[abort, bash, storage]),
    ] {
        let (result, check) = exchange(&replies);
        assert!(result.is_err(), "{replies}");
        assert!(!check.verified(), "{replies}");
    }

    let stale = STATE.replace("sid", "fedcba98-7654-4321-8fed-cba987654321");
    let (result, mut check) = run(&stale, "", "");
    assert!(result.is_err());
    assert!(!check.started());
    assert!(!check.begin(session, Instant::now()));
}

#[test]
fn withdrawn_or_disconnected_terminal_revokes_the_pending_grant() {
    use std::io::Write;
    use std::time::Instant;
    let session = "0123abcd-4567-489a-8def-0123456789ab";
    enum Withdrawal {
        Input,
        Shutdown,
        Eof,
    }
    for withdrawal in [Withdrawal::Input, Withdrawal::Shutdown, Withdrawal::Eof] {
        let (mut channel, mut sender) = std::os::unix::net::UnixStream::pair().unwrap();
        let now = Instant::now();
        let mut check =
            cataly_core::CancelCheck::new(session, "0123abcd", now + Duration::from_secs(10));
        assert!(check.decide("RUN-ONCE 0123abcd", now));
        match withdrawal {
            Withdrawal::Input => sender.write_all(b"deny\n").unwrap(),
            // Connection::drop explicitly shuts down even if another process
            // is between fork and exec with an inherited copy of this fd.
            Withdrawal::Shutdown => sender.shutdown(std::net::Shutdown::Both).unwrap(),
            Withdrawal::Eof => {
                use std::io::Read;
                drop(sender);
                // A raw close isn't a disconnect until the last fd closes.
                // Prove EOF, not elapsed time, before testing the pending grant.
                channel
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                assert_eq!(channel.read(&mut [0]).unwrap(), 0);
            }
        }
        let mut review = Review {
            check,
            channel: channel.into(),
            receipt: None,
        };
        assert!(!review.begin(session));
        assert!(!review.check.started());
        assert!(!review.check.begin(session, now));
    }
}
