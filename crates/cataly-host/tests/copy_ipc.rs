#![cfg(target_os = "linux")]

use cataly_protocol::{
    self as wire, CheckInfo, CheckPhase, Connection, Fault, HostRole, RecordKind, RecordState,
    Reply, Request,
};
use serde_json::{Value, json};
use std::{
    fs,
    os::fd::OwnedFd,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use tokio::process::{Child, Command};

const TIMEOUT: Duration = Duration::from_secs(5);
const FILE: &str = "selected.txt";
const TEXT: &str = "사본\t\"private-copy-6521\"\r\n";

fn private_dir() -> TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap()
}

struct Host {
    conn: Connection,
    hints: Option<UnixStream>,
    child: Child,
}

struct Approval {
    session: String,
    phrase: String,
    sha256: [u8; 32],
    receipt: PathBuf,
}

impl Approval {
    fn decide(&self) -> Request {
        Request::DecideCheck {
            session: self.session.clone(),
            input: self.phrase.clone(),
            sha256: self.sha256,
        }
    }
}

fn offer(tool: &str, args: &[&str]) -> Request {
    Request::OfferCheck {
        tool: tool.into(),
        paths: vec![FILE.into()],
        args: args.iter().map(|&arg| arg.into()).collect(),
    }
}

fn read(session: &str, offset: u64) -> Request {
    Request::ReadCheck {
        session: session.into(),
        offset,
    }
}

impl Host {
    fn spawn(role: HostRole, records: &Path) -> Self {
        let (socket, peer) = UnixStream::pair().unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cataly-host"));
        cmd.kill_on_drop(true)
            .env_clear()
            .args(["connect", role.argument()])
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let hints = (role == HostRole::Local).then(|| {
            let (hints, notify) = UnixStream::pair().unwrap();
            cmd.args(["/bin/false", "/bin/false", "11434", "synthetic"])
                .stdout(Stdio::from(OwnedFd::from(notify)));
            hints
        });
        Self {
            conn: Connection::new(socket, role, TIMEOUT),
            hints,
            child: cmd.arg(records).spawn().unwrap(),
        }
    }

    fn call(&mut self, request: Request) -> Reply {
        self.conn.call(request).unwrap()
    }

    fn approve(&mut self, tool: &str, args: &[&str]) -> Approval {
        let reply = self.call(offer(tool, args));
        let Reply::CheckOffer {
            session,
            phrase,
            sha256,
            manifest,
        } = reply
        else {
            panic!("check offer: {reply:?}");
        };
        assert_eq!(sha256, wire::review_digest(manifest.as_bytes()));
        let fields: Value = serde_json::from_str(&manifest).unwrap();
        assert_eq!(fields[0], "check-copy-v1");
        assert_eq!(fields[2], json!(fs::canonicalize(tool).unwrap()));
        assert_eq!(fields[4], json!(args));
        assert_eq!(
            fields[5],
            json!([{"path": FILE, "bytes": TEXT.len(), "sha256": wire::review_digest(TEXT.as_bytes())}])
        );
        let approval = Approval {
            session,
            phrase,
            sha256,
            receipt: fields[6].as_str().unwrap().into(),
        };
        let reply = self.call(approval.decide());
        assert!(
            matches!(&reply, Reply::CheckStatus(info) if info.session == approval.session),
            "check decision: {reply:?}"
        );
        approval
    }

    fn wait(&mut self, session: &str, phase: CheckPhase) -> CheckInfo {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let reply = self.call(Request::WatchCheck {
                session: session.into(),
            });
            let Reply::CheckStatus(info) = reply else {
                panic!("watch check: {reply:?}");
            };
            assert_eq!(info.session, session);
            if info.phase == phase && (phase != CheckPhase::Running || info.started) {
                return info;
            }
            assert_ne!(info.phase, CheckPhase::Finished, "{info:?}");
            let mut hints = wire::Deadline::new(self.hints.as_ref().unwrap(), deadline);
            wire::read_session_change(&mut hints).expect("check change before deadline");
        }
    }

    fn output(&mut self, session: &str, exit: i32, expected: &str) {
        let info = self.wait(session, CheckPhase::Finished);
        assert!(info.started && !info.storage_failed, "{info:?}");
        assert_eq!(info.exit, Some(exit), "{info:?}");
        assert_eq!(info.bytes, expected.len() as u64);
        let mut from = 0;
        while from < info.bytes {
            let Reply::Preview {
                path,
                offset,
                total,
                text,
                ..
            } = self.call(read(session, from))
            else {
                panic!("missing output at byte {from}");
            };
            assert_eq!(path, session);
            assert_eq!((offset, total), (from, info.bytes));
            assert!(!text.is_empty() && text.len() <= wire::TURN_PAGE);
            assert!(expected[from as usize..].starts_with(&text));
            from += text.len() as u64;
        }
        assert!(matches!(self.call(read(session, from)), Reply::Error(_)));
    }

    async fn close(mut self) {
        drop(self.conn);
        let status = tokio::time::timeout(TIMEOUT, self.child.wait())
            .await
            .expect("host did not shut down")
            .unwrap();
        assert!(status.success(), "{status}");
    }
}

fn setup() -> (TempDir, TempDir, Host) {
    let project = private_dir();
    let records = private_dir();
    fs::write(project.path().join(FILE), TEXT).unwrap();
    let mut host = Host::spawn(HostRole::Local, records.path());
    let path = project.path().to_str().unwrap().into();
    assert!(matches!(
        host.call(Request::Open { path }),
        Reply::Listing { .. }
    ));
    (project, records, host)
}

async fn recovery(records: &Path, expected: &[(&Approval, RecordState)]) {
    let mut host = Host::spawn(HostRole::Recovery, records);
    let Reply::Recovery(rows) = host.call(Request::Recovery) else {
        panic!("missing recovery inventory");
    };
    assert_eq!(rows.len(), expected.len());
    assert_eq!(fs::read_dir(records).unwrap().count(), expected.len());
    for &(approval, state) in expected {
        let session = &approval.session;
        let row = rows.iter().find(|r| r.session == *session).unwrap();
        assert_eq!(
            (row.kind, row.state, row.archived),
            (RecordKind::Check, state, false)
        );
        assert_eq!(approval.receipt.parent(), Some(records));
        let receipt = fs::read_to_string(&approval.receipt).unwrap();
        let mut lines = receipt
            .lines()
            .map(|s| serde_json::from_str::<Value>(s).unwrap());
        assert_eq!(
            lines.next().unwrap(),
            json!({"state":"OfflineCheckV1", "session":session, "digest":approval.sha256})
        );
        let terminal = match state {
            RecordState::Exited(exit) => {
                json!({"state":"Observed", "session":session, "exit":exit})
            }
            RecordState::Unknown => json!({"state":"Unknown", "session":session}),
            _ => unreachable!(),
        };
        assert_eq!(lines.next(), Some(terminal));
        assert_eq!(lines.next(), None);
        for request in [read(session, 0), approval.decide()] {
            assert!(matches!(host.call(request), Reply::Error(Fault::Denied)));
        }
    }
    host.close().await;
}

#[tokio::test]
async fn only_owner_can_read_and_release_the_slot_even_after_exit() {
    let (project, records, mut host) = setup();
    let Reply::Window { window } = host.call(Request::OpenWindow) else {
        panic!("missing sibling window");
    };
    let sibling = |request| Request::InWindow {
        window,
        request: Box::new(request),
    };
    let path = project.path().to_str().unwrap().into();
    assert!(matches!(
        host.call(sibling(Request::Open { path })),
        Reply::Listing { .. }
    ));
    let cat = host.approve("/bin/cat", &[FILE]);
    let session = &cat.session;
    host.output(session, 0, TEXT);
    let forget = || Request::ForgetCheck {
        session: session.clone(),
    };
    for request in [
        cat.decide(),
        sibling(read(session, 0)),
        sibling(forget()),
        sibling(offer("/bin/cat", &[FILE])),
        offer("/bin/cat", &[FILE]),
    ] {
        assert!(matches!(host.call(request), Reply::Error(_)));
    }
    assert!(matches!(host.call(forget()), Reply::Acknowledged { id } if id == *session));
    assert!(matches!(host.call(read(session, 0)), Reply::Error(_)));
    assert!(matches!(host.call(cat.decide()), Reply::Error(_)));

    // Split a multibyte character across the nominal page boundary. Even a
    // nonzero exit must retain the exact bytes, without permitting a write.
    let padding = wire::TURN_PAGE - 1;
    let script = format!(
        "import sys
p = sys.argv[1]
try: open(p, 'w')
except PermissionError: pass
else: sys.exit(9)
sys.stdout.buffer.write(b'x' * {padding} + open(p, 'rb').read())
sys.exit(23)"
    );
    let python = host.approve("/usr/bin/python3", &["-I", "-S", "-B", "-c", &script, FILE]);
    host.output(&python.session, 23, &("x".repeat(padding) + TEXT));
    host.close().await;
    assert_eq!(fs::read_to_string(project.path().join(FILE)).unwrap(), TEXT);
    recovery(
        records.path(),
        &[
            (&cat, RecordState::Exited(0)),
            (&python, RecordState::Exited(23)),
        ],
    )
    .await;
}

#[tokio::test]
async fn stopping_a_running_copy_finishes_without_claiming_an_exit() {
    let (project, records, mut host) = setup();
    let sleep = host.approve("/bin/sleep", &["60"]);
    let session = &sleep.session;
    host.wait(session, CheckPhase::Running);
    assert!(matches!(host.call(read(session, 0)), Reply::Error(_)));
    let stop = host.call(Request::StopCheck {
        session: session.clone(),
    });
    assert!(matches!(stop, Reply::CheckStatus(info) if info.session == *session));
    let done = host.wait(session, CheckPhase::Finished);
    assert!(done.started && !done.storage_failed, "{done:?}");
    assert_eq!((done.exit, done.bytes), (None, 0));
    assert!(matches!(host.call(read(session, 0)), Reply::Error(_)));
    host.close().await;
    assert_eq!(fs::read_to_string(project.path().join(FILE)).unwrap(), TEXT);
    recovery(records.path(), &[(&sleep, RecordState::Unknown)]).await;
}
