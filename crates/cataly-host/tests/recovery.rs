#![cfg(any(target_os = "linux", target_os = "macos"))]

use cataly_protocol::{
    ApplyResult, ApplyStep, Connection, Fault, HostLaunch, RecordDetail, RecordEvidence,
    RecordKind, RecordState, RecoveryRecord, Reply, Request,
};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Child, time::SystemTime};

const HOST: &str = env!("CARGO_BIN_EXE_cataly-host");
const PENDING: &str = "11111111-1111-4111-8111-111111111111";
const CONFIRMED: &str = "22222222-2222-4222-8222-222222222222";

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn private_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(std::env::temp_dir().canonicalize().unwrap())
        .unwrap()
}

fn put(path: &Path, bytes: &str) {
    fs::write(path, bytes).unwrap();
    chmod(path, 0o600);
}

fn receipt(session: &str) -> Value {
    json!({"session": session, "revision": 1, "bundle": vec![0; 32], "target": vec![1; 32]})
}

fn connect(records: &Path) -> (Connection, Child) {
    let host = HostLaunch::Recovery { records }
        .spawn(Path::new(HOST))
        .unwrap();
    (host.connection, host.child)
}

fn detail(conn: &mut Connection, session: &str, kind: RecordKind) -> Result<RecordDetail, Fault> {
    let request = Request::RecordDetail {
        session: session.into(),
        kind,
    };
    match conn.call(request).unwrap() {
        Reply::RecordDetail(detail) => Ok(detail),
        Reply::Error(fault) => Err(fault),
        other => panic!("unexpected detail reply: {other:?}"),
    }
}

fn assert_status(conn: &mut Connection) -> Vec<RecoveryRecord> {
    let Reply::Recovery(mut records) = conn.call(Request::Recovery).unwrap() else {
        panic!("expected recovery status");
    };
    records.sort_by(|a, b| a.session.cmp(&b.session));
    assert!(matches!(records.as_slice(), [
        RecoveryRecord { session: pending, kind: RecordKind::Review, state: RecordState::Pending, archived: false },
        RecoveryRecord { session: confirmed, kind: RecordKind::Review, state: RecordState::Confirmed, archived: true },
    ] if pending.as_str() == PENDING && confirmed.as_str() == CONFIRMED));
    records
}

#[test]
fn recovery_is_read_only_and_keeps_startup_status() {
    let dir = private_dir();
    let pending = dir.path().join(format!("{PENDING}.review"));
    let confirmed = dir.path().join(format!("{CONFIRMED}.review"));
    let pending_bytes = format!("{}\n", receipt(PENDING));
    let terminal = json!({"session": CONFIRMED, "started": true, "confirmed": true,
        "cause": null, "history": vec![2; 32]});
    let confirmed_bytes = format!("{}\n{terminal}\n", receipt(CONFIRMED));
    put(&pending, &pending_bytes);
    put(&confirmed, &confirmed_bytes);
    let source = dir.path().join(format!("{CONFIRMED}.jsonl"));
    let source_file = fs::File::create(&source).unwrap();
    source_file
        .set_times(fs::FileTimes::new().set_accessed(SystemTime::UNIX_EPOCH))
        .unwrap();
    chmod(&source, 0o000);

    let (mut conn, mut host) = connect(dir.path());
    let startup = assert_status(&mut conn);
    for request in [
        Request::OpenSession,
        Request::Memory,
        Request::DirectoryPage {
            dir: String::new(),
            cursor: None,
        },
        Request::CloseDirectory { cursor: 1 },
        Request::TurnUsage {
            session: CONFIRMED.into(),
            version: 1,
        },
        Request::ResumeTurns,
        Request::PinTurn {
            session: CONFIRMED.into(),
            version: 1,
            partial_copy: true,
        },
        Request::Text {
            source: cataly_protocol::TextSource::TurnPin { pin: 1, bytes: 1 },
            query: cataly_protocol::TextQuery::Copy { from: 0, to: 1 },
        },
        Request::StopTurn {
            session: PENDING.into(),
        },
        Request::DecideTurn {
            session: PENDING.into(),
            input: "old approval".into(),
        },
        Request::OfferChat {
            previous: None,
            message: "recovery test".into(),
        },
        Request::RecoverReview {
            path: pending.to_str().unwrap().into(),
        },
        Request::OpenTranscript {
            path: source.to_str().unwrap().into(),
            leaf: None,
        },
        Request::ListBranches {
            path: source.to_str().unwrap().into(),
        },
        Request::OpenExcerpts {
            path: source.to_str().unwrap().into(),
            leaf: None,
        },
        Request::OpenBranchExcerpts {
            catalog: 1,
            leaf: "00000001".into(),
            digest: [0; 32],
        },
        Request::Pieces {
            document: 1,
            first: 0,
        },
        Request::OpenBranch {
            catalog: 1,
            leaf: "00000001".into(),
            digest: [0; 32],
        },
    ] {
        assert!(matches!(
            conn.call(request).unwrap(),
            Reply::Error(Fault::Denied)
        ));
    }
    assert_eq!(fs::read_to_string(&pending).unwrap(), pending_bytes);
    assert_eq!(fs::read_to_string(&confirmed).unwrap(), confirmed_bytes);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    assert_eq!(
        fs::metadata(&source).unwrap().accessed().unwrap(),
        SystemTime::UNIX_EPOCH
    );

    // Change the directory before the first detail request. Neither lookup nor
    // listing may refresh even a single receipt from disk.
    fs::remove_file(&pending).unwrap();
    let mut replacement = receipt(CONFIRMED);
    replacement["revision"] = json!(9);
    put(&confirmed, &format!("{replacement}\n"));
    fs::File::open(&confirmed)
        .unwrap()
        .set_times(fs::FileTimes::new().set_accessed(SystemTime::UNIX_EPOCH))
        .unwrap();
    let late = "33333333-3333-4333-8333-333333333333";
    put(
        &dir.path().join(format!("{late}.review")),
        &format!("{}\n", receipt(late)),
    );
    assert_eq!(assert_status(&mut conn), startup);
    for record in startup {
        assert_eq!(
            detail(&mut conn, &record.session, record.kind),
            Ok(RecordDetail {
                record,
                evidence: RecordEvidence::Review {
                    revision: 1,
                    bundle: [0; 32],
                    target: [1; 32],
                    missing_from: None,
                },
            })
        );
    }
    assert_eq!(
        detail(&mut conn, late, RecordKind::Review),
        Err(Fault::Missing)
    );
    assert_eq!(
        fs::metadata(&confirmed).unwrap().accessed().unwrap(),
        SystemTime::UNIX_EPOCH
    );
    drop(conn);
    assert!(host.wait().unwrap().success());
}

#[test]
fn detail_distinguishes_receipts_by_session_and_kind() {
    let dir = private_dir();
    let session = "44444444-4444-4444-8444-444444444444";
    let attempt = "55555555-5555-4555-8555-555555555555";
    let check = "66666666-6666-4666-8666-666666666666";
    let bundle = [3u8; 32];
    let target = [4u8; 32];
    let header = json!({"session": session, "revision": 17, "bundle": bundle, "target": target});
    let end = json!({"session": session, "started": true, "confirmed": false,
        "cause": "Storage", "missing_from": 73});
    put(
        &dir.path().join(format!("{session}.review")),
        &format!("{header}\n{end}\n"),
    );
    let diff = [5u8; 32];
    let apply = json!(["apply-v1", session, attempt, diff, [1, 6, 12]]);
    let outcome = json!({"Ok": ["applied", "unknown", "not-applied"]});
    put(
        &dir.path().join(format!("{session}.apply")),
        &format!("{apply}\n{outcome}\n"),
    );
    // The check's identity comes from its contents, not its user-selected name.
    let manifest = [6u8; 32];
    let check_header = json!({"state": "OfflineCheckV1", "session": check, "digest": manifest});
    let observed = json!({"state": "Observed", "session": check, "exit": 7});
    let path = dir.path().join("offline.check");
    put(&path, &format!("{check_header}\n{observed}\n"));

    let (mut conn, mut host) = connect(dir.path());
    let Reply::Recovery(rows) = conn.call(Request::Recovery).unwrap() else {
        panic!("expected recovery status");
    };
    fs::remove_file(path).unwrap();
    assert_eq!(rows.len(), 3);
    for (id, kind, state, evidence) in [
        (
            session,
            RecordKind::Review,
            RecordState::StorageFailed,
            RecordEvidence::Review {
                revision: 17,
                bundle,
                target,
                missing_from: Some(73),
            },
        ),
        (
            session,
            RecordKind::Apply,
            RecordState::Unknown,
            RecordEvidence::Apply {
                attempt: attempt.into(),
                diff,
                indices: vec![1, 6, 12],
                outcome: ApplyResult::Finished(vec![
                    ApplyStep::Applied,
                    ApplyStep::Unknown,
                    ApplyStep::NotApplied,
                ]),
            },
        ),
        (
            check,
            RecordKind::Check,
            RecordState::Exited(7),
            RecordEvidence::Check { manifest },
        ),
    ] {
        let record = RecoveryRecord {
            session: id.into(),
            kind,
            state,
            archived: false,
        };
        assert!(rows.contains(&record));
        assert_eq!(
            detail(&mut conn, id, kind),
            Ok(RecordDetail { record, evidence })
        );
    }
    assert_eq!(
        detail(&mut conn, session, RecordKind::Check),
        Err(Fault::Missing)
    );
    drop(conn);
    assert!(host.wait().unwrap().success());
}

#[test]
fn busy_at_startup_has_no_detail_even_after_unlock() {
    let dir = private_dir();
    let path = dir.path().join(format!("{PENDING}.review"));
    put(&path, &format!("{}\n", receipt(PENDING)));
    let locked = fs::File::open(path).unwrap();
    locked.lock().unwrap();
    let (mut conn, mut host) = connect(dir.path());
    let Reply::Recovery(rows) = conn.call(Request::Recovery).unwrap() else {
        panic!("expected recovery status");
    };
    assert_eq!(
        rows,
        [RecoveryRecord {
            session: PENDING.into(),
            kind: RecordKind::Review,
            state: RecordState::Busy,
            archived: false,
        }]
    );
    drop(locked);
    assert_eq!(
        detail(&mut conn, PENDING, RecordKind::Review),
        Err(Fault::Busy)
    );
    drop(conn);
    assert!(host.wait().unwrap().success());
}

#[test]
fn files_role_denies_record_details() {
    let mut host = HostLaunch::Files.spawn(Path::new(HOST)).unwrap();
    assert_eq!(
        detail(&mut host.connection, PENDING, RecordKind::Review),
        Err(Fault::Denied)
    );
    drop(host.connection);
    assert!(host.child.wait().unwrap().success());
}

#[test]
fn confirmed_response_with_failed_archive_is_never_a_clean_restart() {
    let dir = private_dir();
    let path = dir.path().join(format!("{CONFIRMED}.review"));
    let end = json!({"session":CONFIRMED,"started":true,"confirmed":true,"cause":null,"archive_failed":true});
    put(&path, &format!("{}\n{end}\n", receipt(CONFIRMED)));
    let (mut conn, mut host) = connect(dir.path());
    let Reply::Recovery(rows) = conn.call(Request::Recovery).unwrap() else {
        panic!("missing evidence")
    };
    assert!(matches!(
        rows.as_slice(),
        [RecoveryRecord {
            state: RecordState::ConfirmedStorageFailed,
            archived: false,
            ..
        }]
    ));
    assert!(rows[0].state.unresolved());
    drop(conn);
    assert!(host.wait().unwrap().success());
}

#[test]
fn recovery_rejects_receipt_with_extra_content() {
    let dir = private_dir();
    let path = dir.path().join(format!("{PENDING}.review"));
    let mut record = receipt(PENDING);
    record["content"] = json!("injected content");
    put(&path, &format!("{record}\n"));
    put(
        &dir.path().join(format!("{CONFIRMED}.review")),
        &format!("{}\n", receipt(CONFIRMED)),
    );
    let (mut conn, mut host) = connect(dir.path());
    assert!(matches!(
        conn.call(Request::Recovery).unwrap(),
        Reply::Error(Fault::Storage)
    ));
    // Repairing the bad file cannot make even its valid sibling available.
    put(&path, &format!("{}\n", receipt(PENDING)));
    for session in [CONFIRMED, PENDING] {
        assert_eq!(
            detail(&mut conn, session, RecordKind::Review),
            Err(Fault::Storage)
        );
    }
    drop(conn);
    assert!(host.wait().unwrap().success());
}
