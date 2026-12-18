#![cfg(target_os = "linux")]

use cataly_protocol as wire;

use std::fs;
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::{TempDir, tempdir};
use wire::{Fault, Reply, Request, TurnInfo, TurnPhase};

const HOST: &str = env!("CARGO_BIN_EXE_cataly-host");
const TIMEOUT: Duration = Duration::from_secs(10);
const FILE: &str = "private-review-8c012b.txt";
const BEFORE: &str = "private-review-before-8c012b";
const AFTER: &str = "private-review-after-8c012b";
const LATER: &str = "private-review-later-8c012b";
const INSTRUCTION: &str = "Review the private change identified by 8c012b.";

#[test]
fn history_is_explicit_and_standby_cannot_reopen_the_project() {
    for role in [wire::HostRole::Local, wire::HostRole::LocalHistory] {
        let records = tempdir().unwrap();
        let (socket, peer) = UnixStream::pair().unwrap();
        let (_hints, notify) = UnixStream::pair().unwrap();
        let (backup, spare) = UnixStream::pair().unwrap();
        let mut child = Command::new(HOST)
            .env_clear()
            .args([
                "connect",
                role.argument(),
                "/bin/false",
                "/bin/false",
                "11434",
                "synthetic",
            ])
            .arg(records.path())
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .stdout(Stdio::from(OwnedFd::from(notify)))
            .stderr(Stdio::from(OwnedFd::from(spare)))
            .spawn()
            .unwrap();
        let mut client = wire::Connection::new(socket, role, TIMEOUT);
        let caps = client.negotiate().unwrap();
        assert_eq!(caps.role, role);
        assert!(caps.hints && caps.standby);
        assert_eq!(caps.turn_limit, wire::TURN_LIMIT);
        let open = || Request::Open {
            path: records.path().to_str().unwrap().into(),
        };
        assert!(matches!(
            client.call(open()).unwrap(),
            Reply::Listing { .. }
        ));
        let page = || Request::DirectoryPage {
            dir: String::new(),
            cursor: None,
        };
        assert!(matches!(
            client.call(page()).unwrap(),
            Reply::DirectoryPage { entries, next: None, skipped: false, .. } if entries.is_empty()
        ));
        drop(client);
        let (mut observer, snapshot) = wire::Connection::resume(backup, TIMEOUT).unwrap();
        assert!(matches!(snapshot, Reply::Turns(t) if t.is_empty()));
        assert_eq!(
            observer.negotiate().unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );
        assert!(matches!(
            observer.call(open()).unwrap(),
            Reply::Error(Fault::Denied)
        ));
        assert!(matches!(
            observer.call(page()).unwrap(),
            Reply::Error(Fault::Denied)
        ));
        assert!(
            matches!(observer.call(Request::WatchTurns).unwrap(), Reply::Turns(t) if t.is_empty())
        );
        drop(observer);
        assert!(child.wait().unwrap().success());
        assert!(fs::read_dir(records.path()).unwrap().next().is_none());
    }
}

struct Host {
    control: UnixStream,
    hints: UnixStream,
    child: Option<Child>,
    records: TempDir,
    next_id: u64,
}

impl Host {
    fn spawn() -> Self {
        Self::start(Stdio::null())
    }

    fn with_backup() -> (Self, UnixStream) {
        let (reserve, peer) = UnixStream::pair().unwrap();
        (Self::start(Stdio::from(OwnedFd::from(peer))), reserve)
    }

    fn start(backup: Stdio) -> Self {
        let records = tempdir().unwrap();
        fs::set_permissions(records.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let records_path = records.path().canonicalize().unwrap();
        let (control, child_control) = UnixStream::pair().unwrap();
        let (hints, child_hints) = UnixStream::pair().unwrap();
        control.set_read_timeout(Some(TIMEOUT)).unwrap();
        control.set_write_timeout(Some(TIMEOUT)).unwrap();
        hints.set_read_timeout(Some(TIMEOUT)).unwrap();

        let child = Command::new(HOST)
            .args(["local", "/bin/false", "/bin/false", "11434", "synthetic"])
            .arg(records_path)
            .env_clear()
            .stdin(Stdio::from(OwnedFd::from(child_control)))
            .stdout(Stdio::from(OwnedFd::from(child_hints)))
            .stderr(backup)
            .spawn()
            .unwrap();

        Self {
            control,
            hints,
            child: Some(child),
            records,
            next_id: 1,
        }
    }

    fn call(&mut self, request: Request) -> Reply {
        let id = self.next_id;
        self.next_id += 1;
        wire::call(&mut self.control, id, request)
            .unwrap_or_else(|error| panic!("control request {id} failed: {error}"))
    }

    fn open(&mut self, root: &Path) {
        let root = root.canonicalize().unwrap();
        let path = root.to_str().unwrap().to_owned();
        match self.call(Request::Open { path: path.clone() }) {
            Reply::Listing { root, .. } => assert_eq!(root, path),
            reply => panic!("expected project listing, got {reply:?}"),
        }
    }

    fn watch_until_finished(&mut self, session: &str) -> TurnInfo {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let Reply::Turns(turns) = self.call(Request::WatchTurns) else {
                panic!("expected a turn snapshot");
            };
            let turn = turns
                .into_iter()
                .find(|turn| turn.session == session)
                .expect("approved turn missing from snapshot");
            if turn.phase == TurnPhase::Finished {
                return turn;
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "turn did not finish before deadline");
            self.hints.set_read_timeout(Some(remaining)).unwrap();
            wire::read_session_change(&mut self.hints).expect("expected a turn change hint");
        }
    }

    fn finish(&mut self) {
        self.control.shutdown(Shutdown::Both).unwrap();
        assert!(self.child.take().unwrap().wait().unwrap().success());
        let _ = self.hints.shutdown(Shutdown::Both);
    }

    fn assert_no_receipt(mut self) {
        self.finish();
        assert!(fs::read_dir(self.records.path()).unwrap().next().is_none());
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = self.control.shutdown(Shutdown::Both);
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn changed_review(host: &mut Host, root: &Path) -> u64 {
    fs::write(root.join(FILE), BEFORE).unwrap();
    host.open(root);
    let Reply::Review { baseline, .. } = host.call(Request::Baseline {
        paths: vec![FILE.to_owned()],
    }) else {
        panic!("expected a review baseline");
    };

    fs::write(root.join(FILE), AFTER).unwrap();
    let Reply::Review {
        revision, files, ..
    } = host.call(Request::Compare { baseline })
    else {
        panic!("expected a review comparison");
    };
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, FILE);
    assert_eq!(files[0].changed, Some(true));
    revision
}

fn offer(host: &mut Host, root: &Path) -> (String, String) {
    let revision = changed_review(host, root);
    let Reply::ReviewBundle {
        revision: prepared,
        sha256,
        ..
    } = host.call(Request::PrepareReview {
        revision,
        indices: vec![0],
        instruction: INSTRUCTION.to_owned(),
    })
    else {
        panic!("expected a prepared review bundle");
    };
    assert_eq!(prepared, revision);

    let Reply::TurnOffer {
        session,
        phrase,
        revision: offered,
        sha256: offered_hash,
        ..
    } = host.call(Request::OfferTurn { revision, sha256 })
    else {
        panic!("expected a turn offer");
    };
    assert_eq!(offered, revision);
    assert_eq!(offered_hash, sha256);
    assert!(!phrase.is_empty());
    (session, phrase)
}

#[test]
fn check_offers_are_bound_to_their_windows() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("sample.txt"), "sample\n").unwrap();
    let mut host = Host::spawn();
    host.open(root.path());

    let call = |host: &mut Host, window, request| match window {
        Some(window) => host.call(Request::InWindow {
            window,
            request: Box::new(request),
        }),
        None => host.call(request),
    };
    let mut windows = vec![None];
    for _ in 0..7 {
        let Reply::Window { window } = host.call(Request::OpenWindow) else {
            panic!("expected a window");
        };
        assert!(!windows.contains(&Some(window)));
        let request = Request::Open {
            path: root.path().to_str().unwrap().into(),
        };
        assert!(matches!(
            call(&mut host, Some(window), request),
            Reply::Listing { .. }
        ));
        windows.push(Some(window));
    }

    let mut offers = Vec::new();
    for &window in &windows {
        let request = Request::OfferCheck {
            tool: "/bin/cat".into(),
            paths: vec!["sample.txt".into()],
            args: vec!["sample.txt".into()],
        };
        let Reply::CheckOffer {
            session,
            phrase,
            sha256,
            ..
        } = call(&mut host, window, request)
        else {
            panic!("expected a check offer in window {window:?}")
        };
        offers.push((session, phrase, sha256));
    }

    for (index, (session, input, sha256)) in offers.into_iter().enumerate() {
        let other = windows[(index + 1) % windows.len()];
        let request = Request::DecideCheck {
            session,
            input,
            sha256,
        };
        assert!(
            matches!(call(&mut host, other, request), Reply::Error(Fault::Denied)),
            "view {index}'s offer was not denied in window {other:?}"
        );
    }
    host.assert_no_receipt();
}

#[test]
fn check_offers_reject_tampering_replay_reopen_and_stale_files() {
    let root = tempdir().unwrap();
    let sample = root.path().join("sample.txt");
    fs::write(&sample, "sample\n").unwrap();
    let start = || {
        let mut host = Host::spawn();
        host.open(root.path());
        let Reply::CheckOffer {
            session,
            phrase,
            sha256,
            ..
        } = host.call(Request::OfferCheck {
            tool: "/bin/cat".into(),
            paths: vec!["sample.txt".into()],
            args: vec!["sample.txt".into()],
        })
        else {
            panic!("expected a check offer")
        };
        (host, session, phrase, sha256)
    };
    let decide = |host: &mut Host, session, input, sha256| {
        host.call(Request::DecideCheck {
            session,
            input,
            sha256,
        })
    };

    let (mut host, session, phrase, mut sha256) = start();
    sha256[0] ^= 1;
    assert!(
        matches!(
            decide(&mut host, session, phrase, sha256),
            Reply::Error(Fault::Denied)
        ),
        "tampered digest"
    );
    host.assert_no_receipt();

    let (mut host, session, phrase, sha256) = start();
    let wrong_phrase = format!("{phrase} extra");
    let reply = decide(&mut host, session.clone(), wrong_phrase, sha256);
    assert!(matches!(reply, Reply::Error(Fault::Denied)), "wrong phrase");
    assert!(
        matches!(
            decide(&mut host, session, phrase, sha256),
            Reply::Error(Fault::Denied)
        ),
        "replay with the original phrase"
    );
    host.assert_no_receipt();

    let (mut host, session, phrase, sha256) = start();
    host.open(root.path());
    let reply = decide(&mut host, session, phrase, sha256);
    assert!(
        matches!(reply, Reply::Error(Fault::Denied | Fault::Changed)),
        "reopened project"
    );
    host.assert_no_receipt();

    let (mut host, session, phrase, sha256) = start();
    fs::write(&sample, "changed after the check offer\n").unwrap();
    let reply = decide(&mut host, session, phrase, sha256);
    assert!(
        matches!(reply, Reply::Error(Fault::Denied | Fault::Changed)),
        "stale file"
    );
    host.assert_no_receipt();
}
#[test]
fn configured_slots_do_not_allocate_bodies_and_revocation_is_sticky() {
    let mut host = Host::spawn();
    assert!(matches!(
        host.call(Request::Memory),
        Reply::Memory { starting: 0, .. }
    ));
    assert!(matches!(
        host.call(Request::SetCapacity { jobs: 32 }),
        Reply::Capacity { jobs: 32 }
    ));
    assert!(
        matches!(host.call(Request::Resources),Reply::Resources{reserved:0,jobs:32,control,revoked:false,..} if control>0)
    );
    assert!(matches!(host.call(Request::Revoke), Reply::Revoked));
    assert!(matches!(
        host.call(Request::Resources),
        Reply::Resources { revoked: true, .. }
    ));
    assert!(matches!(
        host.call(Request::OfferChat {
            previous: None,
            message: "test".into()
        }),
        Reply::Error(Fault::Denied)
    ));
    host.assert_no_receipt();
}

#[test]
fn chat_requires_a_fresh_owner_and_an_explicit_per_message_decision() {
    let mut host = Host::spawn();
    for message in ["", "   ", "/login", " !echo", "a\0b"] {
        assert!(matches!(
            host.call(Request::OfferChat {
                previous: None,
                message: message.into()
            }),
            Reply::Error(Fault::Denied)
        ));
    }
    let request = || Request::OfferChat {
        previous: None,
        message: "질문".into(),
    };
    let Reply::ChatOffer {
        session, phrase, ..
    } = host.call(request())
    else {
        panic!()
    };
    assert!(matches!(
        host.call(Request::OfferChat {
            previous: Some(session.clone()),
            message: "reply".into()
        }),
        Reply::Error(Fault::UnknownSession)
    ));
    assert!(matches!(
        host.call(Request::DecideTurn {
            session,
            input: phrase
        }),
        Reply::Error(Fault::Denied)
    ));
    let Reply::ChatOffer {
        session, phrase, ..
    } = host.call(request())
    else {
        panic!()
    };
    assert!(matches!(
        host.call(Request::DecideTurn {
            session: session.clone(),
            input: String::new()
        }),
        Reply::Error(Fault::Denied)
    ));
    assert!(matches!(
        host.call(Request::DecideTurn {
            session,
            input: phrase
        }),
        Reply::Error(Fault::Denied)
    ));
    host.assert_no_receipt();
}

#[test]
fn standby_resume_discards_unapproved_offer() {
    let project = tempdir().unwrap();
    let other_project = tempdir().unwrap();
    let (mut host, mut reserve) = Host::with_backup();
    let (session, input) = offer(&mut host, project.path());

    let timeout = Duration::from_secs(3);
    reserve.set_read_timeout(Some(timeout)).unwrap();
    reserve.set_write_timeout(Some(timeout)).unwrap();

    host.control.shutdown(Shutdown::Both).unwrap();
    let resumed =
        wire::call(&mut reserve, 1, Request::ResumeTurns).expect("standby resume request failed");

    assert!(
        matches!(&resumed, Reply::Turns(turns) if turns.is_empty()),
        "expected an empty resumed turn snapshot, got {resumed:?}"
    );

    let decision = wire::call(&mut reserve, 2, Request::DecideTurn { session, input })
        .expect("standby decision request failed");
    assert!(
        matches!(&decision, Reply::Error(Fault::Denied)),
        "expected the old offer to be denied, got {decision:?}"
    );

    let path = other_project.path().canonicalize().unwrap();
    let opened = wire::call(
        &mut reserve,
        3,
        Request::Open {
            path: path.to_str().unwrap().to_owned(),
        },
    )
    .expect("standby open request failed");
    assert!(
        matches!(&opened, Reply::Error(_)),
        "expected standby to reject opening a new project, got {opened:?}"
    );

    let watched =
        wire::call(&mut reserve, 4, Request::WatchTurns).expect("standby watch request failed");
    assert!(
        matches!(&watched, Reply::Turns(turns) if turns.is_empty()),
        "expected an empty standby turn snapshot, got {watched:?}"
    );

    drop(reserve);
    host.assert_no_receipt();
}

#[test]
fn detach_turns_rejects_unknown_and_unapproved_sessions() {
    let project = tempdir().unwrap();
    let mut host = Host::spawn();
    let (offered_session, _) = offer(&mut host, project.path());

    for session in ["unknown-session".to_owned(), offered_session] {
        let reply = host.call(Request::DetachTurns {
            sessions: vec![session.clone()],
        });
        assert!(
            matches!(&reply, Reply::Error(_)),
            "expected detaching session {session:?} to fail, got {reply:?}"
        );
    }

    host.assert_no_receipt();
}
#[test]
fn change_after_offer_rejects_approval_without_receipt() {
    let project = tempdir().unwrap();
    let mut host = Host::spawn();
    let (session, input) = offer(&mut host, project.path());

    fs::write(project.path().join(FILE), LATER).unwrap();
    assert!(matches!(
        host.call(Request::DecideTurn { session, input }),
        Reply::Error(Fault::Changed)
    ));
    host.assert_no_receipt();
}

#[test]
fn wrong_phrase_consumes_offer() {
    let project = tempdir().unwrap();
    let mut host = Host::spawn();
    let (session, phrase) = offer(&mut host, project.path());

    assert!(matches!(
        host.call(Request::DecideTurn {
            session: session.clone(),
            input: format!("{phrase}!"),
        }),
        Reply::Error(Fault::Denied)
    ));
    assert!(matches!(
        host.call(Request::DecideTurn {
            session,
            input: phrase,
        }),
        Reply::Error(Fault::Denied)
    ));
    host.assert_no_receipt();
}

#[test]
fn offer_before_prepare_is_denied() {
    let project = tempdir().unwrap();
    let mut host = Host::spawn();
    let revision = changed_review(&mut host, project.path());

    assert!(matches!(
        host.call(Request::OfferTurn {
            revision,
            sha256: [0; 32],
        }),
        Reply::Error(Fault::Changed)
    ));
    host.assert_no_receipt();
}

#[test]
fn opening_a_replacement_project_invalidates_the_offer() {
    for reuse_path in [false, true] {
        let workspace = tempdir().unwrap();
        let root = workspace.path().join("project");
        fs::create_dir(&root).unwrap();
        let mut host = Host::spawn();
        let (session, input) = offer(&mut host, &root);

        let replacement = if reuse_path {
            fs::rename(&root, workspace.path().join("previous")).unwrap();
            root
        } else {
            workspace.path().join("replacement")
        };
        fs::create_dir(&replacement).unwrap();
        fs::write(replacement.join(FILE), AFTER).unwrap();
        host.open(&replacement);

        assert!(matches!(
            host.call(Request::DecideTurn { session, input }),
            Reply::Error(Fault::Denied)
        ));
        host.assert_no_receipt();
    }
}

#[test]
fn approved_guard_failure_is_forgettable_and_leaves_a_private_receipt() {
    let project = tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    let mut host = Host::spawn();
    let (session, phrase) = offer(&mut host, &root);

    match host.call(Request::DecideTurn {
        session: session.clone(),
        input: phrase.clone(),
    }) {
        Reply::Turn(turn) => assert_eq!(turn.session, session),
        Reply::Error(fault @ (Fault::MemoryPressure | Fault::MemoryUnknown)) => {
            eprintln!("host memory check rejected the approved turn: {fault:?}");
            host.assert_no_receipt();
            return;
        }
        _ => panic!("expected the approved turn"),
    }

    let terminal = host.watch_until_finished(&session);
    assert!(!terminal.started);
    assert!(!terminal.success);
    assert_eq!(terminal.bytes, 0);
    let cause = terminal.cause.expect("failed turn must report a cause");
    let version = terminal.version;
    assert!(matches!(
        host.call(Request::TurnUsage {
            session: session.clone(),
            version
        }),
        Reply::TurnUsage {
            attempted_body_bytes: None,
            tokens: None,
            ..
        }
    ));
    assert!(matches!(
        host.call(Request::TurnUsage {
            session: session.clone(),
            version: version - 1
        }),
        Reply::Error(Fault::Changed)
    ));

    assert!(matches!(
        host.call(Request::ForgetTurn {
            session: session.clone(),
            version: version - 1
        }),
        Reply::Error(Fault::Busy)
    ));
    assert!(matches!(
        host.call(Request::ForgetTurn {
            session: session.clone(),
            version,
        }),
        Reply::Acknowledged { .. }
    ));
    assert!(matches!(
        host.call(Request::ReadTurn {
            session,
            version,
            offset: 0,
        }),
        Reply::Error(Fault::UnknownSession)
    ));
    host.finish();

    assert_eq!(cause, Fault::Isolation);
    assert!(!terminal.storage_failed);

    let mut entries = fs::read_dir(host.records.path()).unwrap();
    let receipt = entries
        .next()
        .expect("missing durable receipt")
        .unwrap()
        .path();
    assert!(receipt.is_file());
    assert!(entries.next().is_none());

    let stored = fs::read(&receipt).unwrap();
    assert!(!stored.is_empty());
    let inspected = Command::new(HOST)
        .arg("inspect-review")
        .arg(receipt.canonicalize().unwrap())
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(inspected.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&inspected.stdout).contains("state=not-sent"));

    for (label, private_value) in [
        ("approval phrase", phrase.as_str()),
        ("instruction", INSTRUCTION),
        ("project directory", root.to_str().unwrap()),
        ("review file path", FILE),
        ("baseline content", BEFORE),
        ("changed content", AFTER),
    ] {
        for bytes in [&stored[..], &inspected.stdout[..]] {
            assert!(
                !bytes
                    .windows(private_value.len())
                    .any(|window| window == private_value.as_bytes()),
                "review receipt exposed {label}"
            );
        }
    }
}
