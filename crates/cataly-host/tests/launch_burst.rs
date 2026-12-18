#![cfg(target_os = "linux")]

use cataly_protocol::{
    Connection, Fault, HostRole, RecordKind, RecordState, Reply, Request, TurnPhase,
    read_session_change,
};
use std::fs::Permissions;
use std::os::fd::OwnedFd;
use std::os::unix::{fs::PermissionsExt, net::UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const JOBS: u32 = 6;
const TIMEOUT: Duration = Duration::from_secs(10);

struct Host(Child);

impl Drop for Host {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        } else {
            assert!(self.0.wait().unwrap().success());
        }
    }
}

fn connect(records: &Path, role: HostRole, stdout: Stdio) -> (Host, Connection) {
    let (control, peer) = UnixStream::pair().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cataly-host"));
    cmd.env_clear()
        .current_dir(records)
        .args(["connect", role.argument()]);
    if role == HostRole::Local {
        cmd.args(["/bin/false", "/bin/false", "11434", "synthetic"]);
    }
    let child = cmd
        .arg(records)
        .stdin(Stdio::from(OwnedFd::from(peer)))
        .stdout(stdout)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    (Host(child), Connection::new(control, role, TIMEOUT))
}

struct Offer {
    window: u64,
    session: String,
    phrase: String,
}

impl Offer {
    fn new(client: &mut Connection) -> Self {
        let Reply::Window { window } = client.call(Request::OpenWindow).unwrap() else {
            panic!("expected a new window");
        };
        let offer = Request::InWindow {
            window,
            request: Box::new(Request::OfferChat {
                previous: None,
                message: format!("Synthetic question for window {window}"),
            }),
        };
        let Reply::ChatOffer {
            session, phrase, ..
        } = client.call(offer).unwrap()
        else {
            panic!("expected a fresh chat offer");
        };
        Self {
            window,
            session,
            phrase,
        }
    }

    fn approve(&self, client: &mut Connection) -> Reply {
        client
            .call(Request::InWindow {
                window: self.window,
                request: Box::new(Request::DecideTurn {
                    session: self.session.clone(),
                    input: self.phrase.clone(),
                }),
            })
            .unwrap()
    }
}

fn observe_and_release(client: &mut Connection, hints: &mut UnixStream, admitted: &[Offer]) {
    let deadline = Instant::now() + TIMEOUT;
    let turns = loop {
        let Reply::Turns(turns) = client.call(Request::WatchTurns).unwrap() else {
            panic!("expected a turn snapshot after revocation");
        };
        assert_eq!(turns.len(), admitted.len());
        for turn in &turns {
            assert!(matches!(
                turn.phase,
                TurnPhase::Stopping | TurnPhase::Finished
            ));
            assert!(
                !turn.started && !turn.success && !turn.storage_failed,
                "{turn:?}"
            );
        }
        if turns.iter().all(|turn| turn.phase == TurnPhase::Finished) {
            break turns;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "unfinished burst: {turns:?}");
        hints.set_read_timeout(Some(remaining)).unwrap();
        read_session_change(hints).unwrap();
    };
    for offer in admitted {
        let session = &offer.session;
        let turn = turns.iter().find(|t| t.session == *session).unwrap();
        assert!(
            turn.cause.is_some() && turn.cause != Some(Fault::Deadline),
            "{turn:?}"
        );
        let version = turn.version;
        let usage = Request::TurnUsage {
            session: session.clone(),
            version,
        };
        assert!(matches!(
            client.call(usage).unwrap(),
            Reply::TurnUsage {
                attempted_body_bytes: None,
                tokens: None,
                ..
            }
        ));
        let forget = Request::ForgetTurn {
            session: session.clone(),
            version,
        };
        assert!(matches!(
            client.call(forget).unwrap(), Reply::Acknowledged { id } if id == *session
        ));
    }

    // A terminal snapshot can precede owner exit; resources have no change hint.
    loop {
        let resources = client.call(Request::Resources).unwrap();
        if matches!(
            resources,
            Reply::Resources {
                occupied: 0,
                conversations: 0,
                reserved: 0,
                revoked: true,
                ..
            }
        ) {
            break;
        }
        assert!(Instant::now() < deadline, "not released: {resources:?}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn last_receipt_slot_cannot_be_spent_twice_across_windows() {
    let records = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    for i in 0..1023 {
        std::fs::File::create(records.path().join(i.to_string())).unwrap();
    }
    let (_read, write) = UnixStream::pair().unwrap();
    let (_host, mut client) = connect(
        records.path(),
        HostRole::Local,
        Stdio::from(OwnedFd::from(write)),
    );
    let first = Offer::new(&mut client);
    let next = Offer::new(&mut client);
    match first.approve(&mut client) {
        Reply::Turn(_) => (),
        Reply::Error(Fault::MemoryPressure | Fault::MemoryUnknown) => return,
        other => panic!("last available slot: {other:?}"),
    }
    assert!(matches!(
        next.approve(&mut client),
        Reply::Error(Fault::Capacity)
    ));
    assert!(matches!(
        next.approve(&mut client),
        Reply::Error(Fault::Denied)
    ));
    assert_eq!(std::fs::read_dir(records.path()).unwrap().count(), 1024);
    assert!(
        !records
            .path()
            .join(format!("{}.review", next.session))
            .exists()
    );
}

#[test]
fn revoked_launch_burst_leaves_one_not_sent_receipt_per_admission() {
    let records = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let (mut hints, notify) = UnixStream::pair().unwrap();
    let output = Stdio::from(OwnedFd::from(notify));
    let (host, mut client) = connect(records.path(), HostRole::Local, output);
    assert!(matches!(
        client.call(Request::SetCapacity { jobs: JOBS }).unwrap(),
        Reply::Capacity { jobs: JOBS }
    ));

    // Prepare independent approvals first so the decisions run back to back.
    let pending = Offer::new(&mut client);
    let offers: Vec<_> = (0..JOBS).map(|_| Offer::new(&mut client)).collect();
    let mut admitted = Vec::new();
    for offer in offers {
        match offer.approve(&mut client) {
            Reply::Turn(turn) => {
                assert_eq!(turn.session, offer.session);
                admitted.push(offer);
            }
            Reply::Error(fault @ (Fault::MemoryPressure | Fault::MemoryUnknown)) => {
                eprintln!("memory gate refused {}: {fault:?}", offer.session);
            }
            reply => panic!("unexpected admission result: {reply:?}"),
        }
    }
    if let Some(last) = admitted.last() {
        let stop = Request::StopTurn {
            session: last.session.clone(),
        };
        let Reply::Turn(turn) = client.call(stop).unwrap() else {
            panic!("could not stop the last admitted turn");
        };
        assert_eq!(turn.session, last.session);
        assert!(matches!(
            turn.phase,
            TurnPhase::Stopping | TurnPhase::Finished
        ));
        // Check consumption before revocation could mask a reusable grant.
        assert!(matches!(
            last.approve(&mut client),
            Reply::Error(Fault::Denied)
        ));
    }
    assert!(matches!(
        client.call(Request::Revoke).unwrap(),
        Reply::Revoked
    ));
    assert!(matches!(
        pending.approve(&mut client),
        Reply::Error(Fault::Denied)
    ));
    observe_and_release(&mut client, &mut hints, &admitted);
    drop(client);
    drop(host);

    // A fresh reader sees durable outcomes, not the writer's startup snapshot.
    let (reader, mut recovery) = connect(records.path(), HostRole::Recovery, Stdio::null());
    let Reply::Recovery(rows) = recovery.call(Request::Recovery).unwrap() else {
        panic!("expected durable receipts");
    };
    assert_eq!(rows.len(), admitted.len());
    for offer in admitted {
        let row = rows.iter().find(|r| r.session == offer.session).unwrap();
        assert_eq!(row.kind, RecordKind::Review);
        assert_eq!(row.state, RecordState::NotSent);
        assert!(!row.archived);
    }
    drop(recovery);
    drop(reader);
}
