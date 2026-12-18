#![cfg(any(target_os = "linux", target_os = "macos"))]

use cataly_protocol::{
    Connection, Fault, HostRole, HubArea, HubReport, JobSummary, Reply, Request,
};
use serde_json::{Value, json};
use std::fs::{self, Permissions};
use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const HOST: &str = env!("CARGO_BIN_EXE_cataly-host");
const WORK: &str = r#"[
    {"key":"private-lane", "state":"running", "live":true, "approvals":2,
     "dialogs":[{"id":"private-first","kind":"confirm","title":"private-title"},
                {"id":"private-second","kind":"confirm","title":null}],
     "delivery_doubt":null, "report_error":"private-report-error"},
    {"key":"private-broken", "state":"damaged"}
]"#;

fn inspect_work(input: &[u8], code: i32) -> String {
    let mut child = Command::new(HOST)
        .env_clear()
        .args(["inspect-hub", "work"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(code));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("private-"));
    assert!(
        !String::from_utf8(output.stderr)
            .unwrap()
            .contains("private-")
    );
    stdout
}

#[test]
fn work_exports_only_counts_in_one_json_line() {
    let stdout = inspect_work(WORK.as_bytes(), 0);
    assert!(stdout.ends_with('\n') && stdout.lines().count() == 1);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap(),
        json!({"work": {
            "total":2, "starting":0, "running":1, "held":0, "claimed":0, "rejected":0,
            "closing":0, "closed":0, "damaged":1, "live":1, "approvals":2,
            "delivery_doubts":0, "report_errors":1, "queue_errors":0
        }})
    );
}

#[test]
fn invalid_or_oversized_work_never_returns_a_partial_report() {
    assert!(inspect_work(WORK.strip_suffix(']').unwrap().as_bytes(), 2).is_empty());
    assert!(inspect_work(format!("{WORK}[]").as_bytes(), 2).is_empty());
    // The first MiB is valid JSON: silently truncating the input would accept it.
    let mut oversized = WORK.as_bytes().to_vec();
    oversized.resize(1024 * 1024 + 1, b' ');
    assert!(inspect_work(&oversized, 2).is_empty());
}

fn with_host(role: HostRole, records: &Path, check: impl FnOnce(&mut Connection)) {
    let (socket, peer) = UnixStream::pair().unwrap();
    let mut cmd = Command::new(HOST);
    cmd.env_clear().args(["connect", role.argument()]);
    if role == HostRole::Recovery {
        cmd.arg(records);
    }
    let child = cmd
        .stdin(Stdio::from(OwnedFd::from(peer)))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    check(&mut Connection::new(socket, role, Duration::from_secs(3)));
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    for bytes in [output.stdout, output.stderr] {
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains("private-") && !text.contains(records.to_str().unwrap()));
    }
}

fn jobs(path: &Path) -> Request {
    Request::HubSnapshot {
        area: HubArea::Jobs,
        path: path.to_str().unwrap().into(),
    }
}

#[test]
fn only_files_can_summarize_jobs_and_it_rechecks_privacy_on_each_read() {
    let dir = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(fs::canonicalize("/tmp").unwrap())
        .unwrap();
    let path = dir.path().join("private-jobs.json");
    fs::write(
        &path,
        r#"{"jobs":[
            {"name":"private-backup", "enabled":true, "dry_run":false, "held":true,
             "needs_ack":true, "error_streak":3, "last_error":"private-failure"},
            {"name":"private-check", "enabled":true, "dry_run":true, "held":false,
             "needs_ack":false, "error_streak":0, "last_error":null}
        ]}"#,
    )
    .unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
    with_host(HostRole::Recovery, dir.path(), |conn| {
        assert!(matches!(
            conn.call(jobs(&path)).unwrap(),
            Reply::Error(Fault::Denied)
        ));
    });
    with_host(HostRole::Files, dir.path(), |conn| {
        let Reply::HubSnapshot(report) = conn.call(jobs(&path)).unwrap() else {
            panic!("expected jobs snapshot");
        };
        assert_eq!(
            report,
            HubReport::Jobs(JobSummary {
                total: 2,
                enabled: 2,
                dry_run: 1,
                held: 1,
                needs_ack: 1,
                errors: 1,
            })
        );
        let link = dir.path().join("private-link.json");
        symlink(&path, &link).unwrap();
        assert!(matches!(conn.call(jobs(&link)).unwrap(), Reply::Error(_)));
        fs::set_permissions(&path, Permissions::from_mode(0o640)).unwrap();
        assert!(matches!(conn.call(jobs(&path)).unwrap(), Reply::Error(_)));
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(dir.path(), Permissions::from_mode(0o750)).unwrap();
        assert!(matches!(conn.call(jobs(&path)).unwrap(), Reply::Error(_)));
    });
}
