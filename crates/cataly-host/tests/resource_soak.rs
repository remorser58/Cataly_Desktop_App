//! cargo test --offline --release -p cataly-host --test resource_soak -- --ignored --exact local_host_resource_soak --nocapture
//! Prefix with CATALY_SOAK_CYCLES=2 for a short run after warm-up.
#![cfg(target_os = "linux")]

use cataly_protocol::{Connection, Fault, HostRole, Reply, Request, TextQuery, TextSource};
use std::fs::{self, Permissions};
use std::io::Write;
use std::num::NonZeroUsize;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const NOTE: &str = "note.txt";
const TRANSCRIPT: &str = r#"{"type":"title","v":1}
{"type":"session","version":3,"id":"synthetic-session"}
{"type":"message","id":"00000001","parentId":null,"message":{"role":"user","content":"synthetic text"}}
"#;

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

fn entries(path: &Path) -> usize {
    let mut count = 0;
    for entry in fs::read_dir(path).unwrap() {
        entry.unwrap();
        count += 1;
    }
    count
}

// Sample only between completed requests. Check every thread's children, not
// just the leader's: an accidentally started worker can launch its own child.
fn sample(proc: &Path, cycle: usize) -> (usize, usize) {
    let fds = entries(&proc.join("fd"));
    let mut threads = 0;
    for task in fs::read_dir(proc.join("task")).unwrap() {
        let children = fs::read_to_string(task.unwrap().path().join("children")).unwrap();
        assert!(
            children.trim().is_empty(),
            "cycle {cycle}: children {children}"
        );
        threads += 1;
    }
    let status = fs::read_to_string(proc.join("status")).unwrap();
    let anon = status
        .lines()
        .find(|line| line.starts_with("RssAnon:"))
        .expect("Linux anonymous RSS accounting");
    eprintln!("cycle {cycle}: fds={fds} threads={threads} {anon}");
    (fds, threads)
}

fn resources(client: &mut Connection, pending: bool) {
    let reply = client.call(Request::Resources).unwrap();
    assert!(
        matches!(
            reply,
            Reply::Resources {
                occupied: 0,
                conversations: 0,
                reserved,
                revoked: false,
                ..
            } if (reserved > 0) == pending
        ),
        "pending check={pending}: {reply:?}"
    );
}

fn cycle(client: &mut Connection, project: &Path, transcript: &Path) {
    let Reply::Window { window } = client.call(Request::OpenWindow).unwrap() else {
        panic!("expected another window")
    };
    let in_window = |request| Request::InWindow {
        window,
        request: Box::new(request),
    };
    let open = Request::Open {
        path: project.to_str().unwrap().into(),
    };
    assert!(matches!(
        client.call(in_window(open)).unwrap(),
        Reply::Listing { .. }
    ));

    let note = project.join(NOTE);
    fs::write(&note, "before\n").unwrap();
    let capture = Request::Baseline {
        paths: vec![NOTE.into()],
    };
    let Reply::Review { baseline, .. } = client.call(in_window(capture)).unwrap() else {
        panic!("expected a review baseline")
    };
    fs::write(note, "after\n").unwrap();
    let compare = Request::Compare { baseline };
    let Reply::Review { revision, .. } = client.call(in_window(compare)).unwrap() else {
        panic!("expected a comparison")
    };
    let prepare = Request::PrepareReview {
        revision,
        indices: vec![0],
        instruction: "Review this synthetic change.".into(),
    };
    assert!(matches!(
        client.call(in_window(prepare)).unwrap(),
        Reply::ReviewBundle { .. }
    ));
    let release = Request::ReleaseReview { baseline };
    assert!(matches!(
        client.call(in_window(release)).unwrap(),
        Reply::Released
    ));

    // Pin the same snapshot twice. Release the primary pin explicitly, then
    // leave the surviving pin to be dropped by CloseWindow.
    let pin = || Request::OpenTranscript {
        path: transcript.to_str().unwrap().into(),
        leaf: None,
    };
    let Reply::Transcript { document, .. } = client.call(pin()).unwrap() else {
        panic!("expected a transcript")
    };
    let Reply::Branches {
        catalog,
        digest,
        mut entries,
        ..
    } = client
        .call(in_window(Request::ListBranches {
            path: transcript.to_str().unwrap().into(),
        }))
        .unwrap()
    else {
        panic!("expected a branch catalog")
    };
    let selected = Request::OpenBranch {
        catalog,
        digest,
        leaf: entries.pop().unwrap().leaf,
    };
    let Reply::Transcript {
        document: other, ..
    } = client.call(in_window(selected)).unwrap()
    else {
        panic!("expected a second pin")
    };
    assert!(matches!(
        client.call(Request::CloseTranscript { document }).unwrap(),
        Reply::Released
    ));
    let page = Request::Text {
        source: TextSource::Transcript { document: other },
        query: TextQuery::PreviousPage { before: 14 },
    };
    assert!(matches!(
        client.call(in_window(page)).unwrap(),
        Reply::Preview { text, .. } if text == "synthetic text"
    ));

    let offer = || {
        in_window(Request::OfferCheck {
            tool: "/bin/false".into(),
            paths: vec![NOTE.into()],
            args: vec![NOTE.into()],
        })
    };
    let Reply::CheckOffer {
        session, sha256, ..
    } = client.call(offer()).unwrap()
    else {
        panic!("expected a check offer")
    };
    resources(client, true);
    let reject = Request::DecideCheck {
        session,
        input: String::new(),
        sha256,
    };
    assert!(matches!(
        client.call(in_window(reject)).unwrap(),
        Reply::Error(Fault::Denied)
    ));
    resources(client, false);

    // Closing a window with an undecided offer must also release its lease.
    assert!(matches!(
        client.call(offer()).unwrap(),
        Reply::CheckOffer { .. }
    ));
    resources(client, true);
    assert!(matches!(
        client.call(Request::CloseWindow { window }).unwrap(),
        Reply::WindowClosed { window: closed } if closed == window
    ));
    resources(client, false);
}

#[test]
#[ignore = "opt-in release soak of a private local host"]
fn local_host_resource_soak() {
    let cycles = std::env::var_os("CATALY_SOAK_CYCLES").map_or(100, |value| {
        value
            .to_str()
            .unwrap()
            .parse::<NonZeroUsize>()
            .expect("CATALY_SOAK_CYCLES must be a positive integer")
            .get()
    });
    let dir = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let records = dir.path().join("records");
    let project = dir.path().join("project");
    for path in [&records, &project] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let transcript = dir.path().join("session.jsonl");
    for (path, text) in [(&transcript, TRANSCRIPT), (&project.join(NOTE), "after\n")] {
        fs::File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    let (control, peer) = UnixStream::pair().unwrap();
    let (_hints, notify) = UnixStream::pair().unwrap();
    let role = HostRole::Local;
    let child = Command::new(env!("CARGO_BIN_EXE_cataly-host"))
        .env_clear()
        .current_dir(dir.path())
        .args([
            "connect",
            role.argument(),
            "/bin/false",
            "/bin/false",
            "11434",
            "synthetic",
        ])
        .arg(&records)
        .stdin(Stdio::from(OwnedFd::from(peer)))
        .stdout(Stdio::from(OwnedFd::from(notify)))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let host = Host(child);
    let proc = Path::new("/proc").join(host.0.id().to_string());
    let mut client = Connection::new(control, role, Duration::from_secs(10));
    assert!(client.negotiate().unwrap().hints);
    for _ in 0..3 {
        cycle(&mut client, &project, &transcript);
    }
    let baseline = sample(&proc, 0);
    let interval = cycles.div_ceil(4);
    for index in 1..=cycles {
        cycle(&mut client, &project, &transcript);
        if index.is_multiple_of(interval) || index == cycles {
            assert_eq!(
                sample(&proc, index),
                baseline,
                "cycle {index}: (fds, threads)"
            );
        }
    }
    drop(client);
    drop(host);
    assert_eq!(entries(dir.path()), 3);
    assert_eq!(entries(&records), 0);
    assert_eq!(entries(&project), 1);
    assert_eq!(fs::read_to_string(project.join(NOTE)).unwrap(), "after\n");
    assert_eq!(fs::read_to_string(transcript).unwrap(), TRANSCRIPT);
}
