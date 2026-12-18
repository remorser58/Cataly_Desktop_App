//! Inspect synthetic recovery receipts without opening a project or resuming work.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "the recovery host requires Linux or macOS",
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() -> std::io::Result<()> {
    use cataly_protocol::{
        ApplyResult, ApplyStep, Connection, Fault, HostLaunch, HostRole, RecordDetail,
        RecordEvidence, RecordKind, RecordState, RecoveryRecord, Reply, Request,
    };
    use serde_json::{Value, json};
    use std::fs::{self, OpenOptions, Permissions};
    use std::io::{self, Write};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::path::Path;

    fn put(path: &Path, rows: &[Value]) -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        for row in rows {
            writeln!(file, "{row}")?;
        }
        Ok(())
    }

    fn list(connection: &mut Connection) -> io::Result<Vec<RecoveryRecord>> {
        match connection.call(Request::Recovery)? {
            Reply::Recovery(rows) => Ok(rows),
            reply => Err(io::Error::other(format!("recovery listing: {reply:?}"))),
        }
    }

    const SESSION: &str = "11111111-1111-4111-8111-111111111111";
    const ATTEMPT: &str = "22222222-2222-4222-8222-222222222222";
    const LATE: &str = "33333333-3333-4333-8333-333333333333";
    const BUNDLE: [u8; 32] = [1; 32];
    const TARGET: [u8; 32] = [2; 32];
    const DIFF: [u8; 32] = [3; 32];
    const INDICES: [u32; 3] = [1, 6, 12];

    let mut args = std::env::args_os().skip(1);
    let (Some(host), None) = (args.next(), args.next()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: offline_recovery /absolute/path/to/cataly-host",
        ));
    };

    let dir = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(std::env::temp_dir().canonicalize()?)?;
    let records = dir.path();
    let review = records.join(format!("{SESSION}.review"));
    let apply = records.join(format!("{SESSION}.apply"));
    let review_header = |session, revision| json!({"session": session, "revision": revision, "bundle": BUNDLE, "target": TARGET});
    put(&review, &[review_header(SESSION, 17)])?;
    put(
        &apply,
        &[
            json!(["apply-v1", SESSION, ATTEMPT, DIFF, INDICES]),
            json!({"Ok": [ApplyStep::Applied, ApplyStep::Unknown, ApplyStep::NotApplied]}),
        ],
    )?;

    let expected = [
        RecordDetail {
            record: RecoveryRecord {
                session: SESSION.into(),
                kind: RecordKind::Review,
                state: RecordState::Pending,
                archived: false,
            },
            evidence: RecordEvidence::Review {
                revision: 17,
                bundle: BUNDLE,
                target: TARGET,
                missing_from: None,
            },
        },
        RecordDetail {
            record: RecoveryRecord {
                session: SESSION.into(),
                kind: RecordKind::Apply,
                state: RecordState::Unknown,
                archived: false,
            },
            evidence: RecordEvidence::Apply {
                attempt: ATTEMPT.into(),
                diff: DIFF,
                indices: INDICES.into(),
                outcome: ApplyResult::Finished(vec![
                    ApplyStep::Applied,
                    ApplyStep::Unknown,
                    ApplyStep::NotApplied,
                ]),
            },
        },
    ];

    let mut app = HostLaunch::Recovery { records }.spawn(Path::new(&host))?;
    let demo = (|| -> io::Result<()> {
        let connection = &mut app.connection;
        if connection.negotiate()?.role != HostRole::Recovery {
            return Err(io::Error::other("expected a dedicated recovery connection"));
        }
        // Negotiation can complete before scanning; the first listing is the barrier.
        let startup = list(connection)?;
        if startup.len() != expected.len()
            || !expected.iter().all(|row| startup.contains(&row.record))
        {
            return Err(io::Error::other(format!("unexpected startup: {startup:?}")));
        }

        fs::remove_file(&apply)?;
        fs::remove_file(&review)?;
        put(&review, &[review_header(SESSION, 18)])?;
        put(
            &records.join(format!("{LATE}.review")),
            &[review_header(LATE, 1)],
        )?;
        if list(connection)? != startup {
            return Err(io::Error::other("recovery listing changed after startup"));
        }
        // Fetch each detail for the first time after those on-disk mutations.
        for detail in &expected {
            let reply = connection.call(Request::RecordDetail {
                session: detail.record.session.clone(),
                kind: detail.record.kind,
            })?;
            match reply {
                Reply::RecordDetail(observed) if observed == *detail => {}
                other => return Err(io::Error::other(format!("unexpected detail: {other:?}"))),
            }
        }
        let late = connection.call(Request::RecordDetail {
            session: LATE.into(),
            kind: RecordKind::Review,
        })?;
        if !matches!(late, Reply::Error(Fault::Missing)) {
            return Err(io::Error::other(format!(
                "unexpected late detail: {late:?}"
            )));
        }
        Ok(())
    })();
    let waited = app.shutdown();
    demo?;
    let status = waited?;
    if !status.success() {
        return Err(io::Error::other(format!("host exited with {status}")));
    }
    dir.close()?;
    writeln!(
        io::stdout().lock(),
        "Review: pending (revision 17). Apply: unknown (applied, unknown, not applied).\nStartup listing and typed details stayed frozen after receipt changes."
    )
}
