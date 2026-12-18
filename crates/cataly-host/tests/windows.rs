#![cfg(any(target_os = "linux", target_os = "macos"))]

use cataly_protocol::{self as wire, Connection, Fault, HostLaunch, Reply, Request, ReviewSide};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Child;
use tempfile::tempdir;

struct Host {
    control: Connection,
    _hints: Option<UnixStream>,
    // Fields drop in declaration order: close both channels before waiting.
    _child: Reap,
}

struct Reap(Child);

impl Host {
    fn spawn(launch: HostLaunch<'_>) -> Self {
        let host = launch
            .spawn(Path::new(env!("CARGO_BIN_EXE_cataly-host")))
            .unwrap();
        Self {
            control: host.connection,
            _hints: host.hints,
            _child: Reap(host.child),
        }
    }

    fn call(&mut self, window: u64, request: Request) -> Reply {
        let request = if window == 0 {
            request
        } else {
            Request::InWindow {
                window,
                request: Box::new(request),
            }
        };
        self.control.call(request).unwrap()
    }

    fn window(&mut self) -> u64 {
        match self.call(0, Request::OpenWindow) {
            Reply::Window { window } => window,
            other => panic!("expected a new window, got {other:?}"),
        }
    }

    fn open(&mut self, window: u64, root: &Path) {
        let path = root.canonicalize().unwrap();
        let request = Request::Open {
            path: path.to_str().unwrap().into(),
        };
        assert!(
            matches!(self.call(window, request), Reply::Listing { root, .. } if Path::new(&root) == path)
        );
    }
}

impl Drop for Reap {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        } else {
            assert!(self.0.wait().unwrap().success());
        }
    }
}

fn preview() -> Request {
    Request::Preview {
        path: "note.txt".into(),
    }
}

#[test]
fn cursors_and_reviews_belong_to_their_root_and_generation() {
    let left = tempdir().unwrap();
    let right = tempdir().unwrap();
    let mut host = Host::spawn(HostLaunch::Files);
    let second = host.window();
    let roots = [
        (0, left.path(), "left\n"),
        (second, right.path(), "right\n"),
    ];
    for (window, root, line) in roots {
        fs::write(root.join("note.txt"), line).unwrap();
        fs::write(
            root.join("pages.txt"),
            line.repeat(wire::MAX_TEXT / line.len() + 2),
        )
        .unwrap();
        host.open(window, root);
    }

    let pages = || Request::Preview {
        path: "pages.txt".into(),
    };
    let next = |cursor| Request::Page {
        cursor,
        forward: true,
    };
    let Reply::Preview { cursor, text, .. } = host.call(0, pages()) else {
        panic!()
    };
    assert!(text.starts_with("left\n"));
    assert!(
        matches!(host.call(second, pages()), Reply::Preview { text, .. } if text.starts_with("right\n"))
    );
    assert!(matches!(
        host.call(second, next(cursor)),
        Reply::Error(Fault::Changed)
    ));
    assert!(
        matches!(host.call(0, next(cursor)), Reply::Preview { text, .. } if text.starts_with("left\n"))
    );
    assert!(matches!(
        host.call(0, next(cursor)),
        Reply::Error(Fault::Changed)
    ));

    let [a, b] = roots.map(|(window, _, _)| {
        let request = Request::Baseline {
            paths: vec!["note.txt".into()],
        };
        let Reply::Review { baseline, .. } = host.call(window, request) else {
            panic!()
        };
        baseline
    });
    assert!(matches!(
        host.call(second, Request::Compare { baseline: a }),
        Reply::Error(Fault::Changed)
    ));
    let read = |revision, side| Request::ReadReview {
        revision,
        index: 0,
        side,
    };
    for ((window, root, original), baseline) in roots.into_iter().zip([a, b]) {
        let updated = format!("updated {original}");
        fs::write(root.join("note.txt"), &updated).unwrap();
        let Reply::Review { revision, .. } = host.call(window, Request::Compare { baseline })
        else {
            panic!()
        };
        assert!(matches!(
            host.call(window, read(baseline, ReviewSide::Before)),
            Reply::Error(Fault::Changed)
        ));
        let other = if window == 0 { second } else { 0 };
        assert!(matches!(
            host.call(other, read(revision, ReviewSide::Before)),
            Reply::Error(Fault::Changed)
        ));
        assert!(
            matches!(host.call(window, read(revision, ReviewSide::Before)), Reply::Preview { text, .. } if text == original)
        );
        assert!(
            matches!(host.call(window, read(revision, ReviewSide::After)), Reply::Preview { text, .. } if text == updated)
        );
    }
}

#[test]
fn closing_primary_frees_capacity_without_rerouting_implicit_requests() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("note.txt"), "survivor").unwrap();
    let mut host = Host::spawn(HostLaunch::Files);
    let second = host.window();
    host.open(second, root.path());
    for _ in 2..8 {
        host.window();
    }
    assert!(matches!(
        host.call(0, Request::OpenWindow),
        Reply::Error(Fault::Capacity)
    ));
    let nested = Request::InWindow {
        window: second,
        request: Box::new(preview()),
    };
    assert!(matches!(
        host.call(second, nested),
        Reply::Error(Fault::Denied)
    ));
    assert!(matches!(
        host.call(0, Request::CloseWindow { window: 0 }),
        Reply::WindowClosed { .. }
    ));
    assert!(matches!(
        host.call(0, preview()),
        Reply::Error(Fault::Changed)
    ));
    assert!(
        matches!(host.call(second, preview()), Reply::Preview { text, .. } if text == "survivor")
    );
    let replacement = host.window();
    assert!(matches!(
        host.call(replacement, preview()),
        Reply::Error(Fault::Denied)
    ));
    let close = || Request::CloseWindow { window: second };
    assert!(matches!(host.call(0, close()), Reply::WindowClosed { .. }));
    host.window();
    assert!(matches!(
        host.call(second, preview()),
        Reply::Error(Fault::Changed)
    ));
    assert!(matches!(
        host.call(0, close()),
        Reply::Error(Fault::Changed)
    ));
}

#[test]
fn oversized_requests_keep_review_state_and_request_ids() {
    let left = tempdir().unwrap();
    let right = tempdir().unwrap();
    let mut host = Host::spawn(HostLaunch::Files);
    // Locally rejected before any frame: the host never sees it.
    let huge = |path: &str, count| Request::Baseline {
        paths: vec![path.repeat(count)],
    };
    assert!(matches!(
        host.call(0, huge("x", wire::MAX_TEXT)),
        Reply::Error(Fault::TooLarge)
    ));
    // `Host::window` checks the host's window ID against the request ID.
    let second = host.window();
    let roots = [(0, left.path()), (second, right.path())];
    let revisions = roots.map(|(window, root)| {
        fs::write(root.join("note.txt"), "before\n").unwrap();
        host.open(window, root);
        let request = Request::Baseline {
            paths: vec!["note.txt".into()],
        };
        let Reply::Review { baseline, .. } = host.call(window, request) else {
            panic!()
        };
        fs::write(root.join("note.txt"), format!("after {window}\n")).unwrap();
        let Reply::Review { revision, .. } = host.call(window, Request::Compare { baseline })
        else {
            panic!()
        };
        revision
    });

    for (window, _) in roots {
        // 8 KiB of raw text that JSON escaping inflates sixfold.
        assert!(matches!(
            host.call(window, huge("\u{1}", wire::MAX_TEXT / 16)),
            Reply::Error(Fault::TooLarge)
        ));
    }
    for ((window, _), revision) in roots.into_iter().zip(revisions) {
        let read = |side| Request::ReadReview {
            revision,
            index: 0,
            side,
        };
        assert!(
            matches!(host.call(window, read(ReviewSide::Before)), Reply::Preview { text, .. } if text == "before\n")
        );
        assert!(
            matches!(host.call(window, read(ReviewSide::After)), Reply::Preview { text, .. } if text == format!("after {window}\n"))
        );
    }
    host.window();
}

#[cfg(target_os = "linux")]
fn edit_offer(host: &mut Host, window: u64) -> Request {
    let prepare = Request::PrepareEdit {
        paths: vec!["note.txt".into()],
        instruction: "Capitalize the first word.".into(),
    };
    let Reply::ReviewBundle {
        revision, sha256, ..
    } = host.call(window, prepare)
    else {
        panic!()
    };
    let Reply::TurnOffer {
        session, phrase, ..
    } = host.call(window, Request::OfferTurn { revision, sha256 })
    else {
        panic!()
    };
    Request::DecideTurn {
        session,
        input: phrase,
    }
}

#[cfg(target_os = "linux")]
#[test]
fn edit_approval_cannot_cross_windows_or_survive_revocation() {
    use std::os::unix::fs::PermissionsExt;

    let records = tempdir().unwrap();
    fs::set_permissions(records.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let left = tempdir().unwrap();
    let right = tempdir().unwrap();
    let inert = Path::new("/bin/false");
    let mut host = Host::spawn(HostLaunch::Local {
        guard: inert,
        engine: inert,
        port: "11434",
        model: "synthetic",
        records: &records.path().canonicalize().unwrap(),
        keep_history: false,
        standby: false,
    });
    let second = host.window();
    fs::write(left.path().join("note.txt"), "left").unwrap();
    fs::write(right.path().join("note.txt"), "right").unwrap();
    host.open(0, left.path());
    host.open(second, right.path());
    let injected = edit_offer(&mut host, 0);
    assert!(matches!(
        host.call(second, injected),
        Reply::Error(Fault::Denied)
    ));
    let stale = edit_offer(&mut host, second);
    assert!(matches!(host.call(0, Request::Revoke), Reply::Revoked));
    assert!(matches!(
        host.call(second, stale),
        Reply::Error(Fault::Denied)
    ));
    for (window, expected) in [(0, "left"), (second, "right")] {
        assert!(
            matches!(host.call(window, preview()), Reply::Preview { text, .. } if text == expected)
        );
    }
    assert!(matches!(host.call(0, Request::WatchTurns), Reply::Turns(turns) if turns.is_empty()));
    drop(host);
    assert!(fs::read_dir(records.path()).unwrap().next().is_none());
}
