//! A non-SDK client's view of v2. Replay the documented payloads against the
//! real host; don't generate expectations with the codec under test.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use serde::Deserialize;
#[cfg(any(target_os = "linux", feature = "macos-probe"))]
use serde_json::Value;
use serde_json::{json, value::RawValue};
use std::{
    fs,
    io::{Read, Write},
    net::Shutdown,
    os::{
        fd::OwnedFd,
        unix::{fs::PermissionsExt, net::UnixStream},
    },
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Step<'a> {
    Send(#[serde(borrow)] &'a RawValue),
    Receive(#[serde(borrow)] &'a RawValue),
    Utf8(String),
}

const BUDGET: Option<Duration> = Some(Duration::from_secs(5));

// A big-endian length prefix, split so the host must reassemble the header.
fn write_frame(client: &mut UnixStream, body: &[u8]) {
    let header = (body.len() as u32).to_be_bytes();
    client.write_all(&header[..1]).unwrap();
    client.write_all(&header[1..]).unwrap();
    client.write_all(body).unwrap();
}

fn frame_len(client: &mut UnixStream) -> usize {
    let mut size = [0; 4];
    client.read_exact(&mut size).unwrap();
    u32::from_be_bytes(size) as usize
}

// Check the declared length before allocating for the body.
fn expect_frame(client: &mut UnixStream, expected: &[u8], context: &str) {
    assert_eq!(frame_len(client), expected.len(), "{context}: frame size");
    let mut body = vec![0; expected.len()];
    client.read_exact(&mut body).unwrap();
    assert_eq!(body, expected, "{context}: payload");
}

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
fn read_frame(client: &mut UnixStream, limit: usize) -> Vec<u8> {
    let len = frame_len(client);
    assert!(len <= limit, "reply frame of {len} bytes exceeds {limit}");
    let mut body = vec![0; len];
    client.read_exact(&mut body).unwrap();
    body
}

fn control() -> (UnixStream, UnixStream) {
    let (client, peer) = UnixStream::pair().unwrap();
    client.set_read_timeout(BUDGET).unwrap();
    client.set_write_timeout(BUDGET).unwrap();
    (client, peer)
}

fn replay(role: &str, root: &Path, fixture: &str) {
    let (mut client, peer) = control();
    let mut host = Command::new(env!("CARGO_BIN_EXE_cataly-host"));
    host.env_clear().current_dir("/").args(["connect", role]);
    if matches!(role, "engine" | "recovery") {
        host.arg(root);
    } else if role == "workspace" {
        // No hint socket or usable engine. File operations must be independent.
        host.arg(root.join("missing-omp")).stdout(Stdio::null());
    }
    let child = host
        .stdin(Stdio::from(OwnedFd::from(peer)))
        .spawn()
        .unwrap();
    drop(host);
    let data = fixture.replace("\"$ROOT\"", &serde_json::to_string(root).unwrap());
    for (n, line) in data.lines().enumerate() {
        let step: Step = serde_json::from_str(line).unwrap();
        let bytes = match &step {
            Step::Send(raw) | Step::Receive(raw) => raw.get().as_bytes(),
            Step::Utf8(text) => text.as_bytes(),
        };
        if matches!(step, Step::Send(_)) {
            write_frame(&mut client, bytes);
        } else {
            expect_frame(&mut client, bytes, &format!("{role} line {}", n + 1));
        }
    }
    finish(client, child);
}

fn finish(mut client: UnixStream, mut child: std::process::Child) {
    client.shutdown(Shutdown::Write).unwrap();
    assert_eq!(client.read(&mut [0]).unwrap(), 0);
    assert!(child.wait().unwrap().success());
}

// One v2 envelope each way; returns the reply body. The handshake reply is
// small; later replies here stay well under the text preview cap.
#[cfg(any(target_os = "linux", feature = "macos-probe"))]
fn call(client: &mut UnixStream, id: &mut u64, body: Value) -> Value {
    let request = json!({"version": 2, "id": *id, "body": body});
    write_frame(client, request.to_string().as_bytes());
    let limit = if *id == 0 { 512 } else { 192 << 10 };
    let mut reply: Value = serde_json::from_slice(&read_frame(client, limit)).unwrap();
    assert_eq!((&reply["version"], &reply["id"]), (&json!(2), &json!(*id)));
    *id += 1;
    reply["body"].take()
}

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
fn hint(hints: &mut UnixStream) {
    let mut byte = [0];
    hints.read_exact(&mut byte).unwrap();
    assert_eq!(byte, [1], "session change hint");
}

#[test]
fn files_v2_native_client() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::write(root.join("note.txt"), "한글\r\n").unwrap();
    fs::write(root.join("empty.txt"), "").unwrap();
    replay("files", &root, include_str!("fixtures/files-v2.jsonl"));
}

#[test]
fn viewport_v2_native_client() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let path = root.join("session.jsonl");
    let source = r#"{"type":"title","v":1}
{"type":"session","version":3,"id":"native"}
{"type":"message","id":"00000001","parentId":null,"message":{"role":"user","content":"a한"}}
{"type":"message","id":"00000002","parentId":"00000001","message":{"role":"assistant","content":[{"type":"text","text":"답\r\n"}]}}
"#;
    fs::write(&path, source).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    replay("files", &path, include_str!("fixtures/viewport-v2.jsonl"));
}

#[test]
fn recovery_v2_native_client() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let session = "11111111-1111-4111-8111-111111111111";
    let digest = [0u8; 32];
    let header = json!({"state":"OfflineCheckV1", "session":session, "digest":digest});
    let end = json!({"state":"Observed", "session":session, "exit":7});
    let receipt = root.join("offline.check");
    fs::write(&receipt, format!("{header}\n{end}\n")).unwrap();
    fs::set_permissions(receipt, fs::Permissions::from_mode(0o600)).unwrap();
    replay(
        "recovery",
        &root,
        include_str!("fixtures/recovery-v2.jsonl"),
    );
}

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
#[test]
fn workspace_v2_native_client_without_hints() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::write(root.join("note.txt"), "한글\r\n").unwrap();
    replay(
        "workspace",
        &root,
        include_str!("fixtures/workspace-v2.jsonl"),
    );
}

// A trusted executable that exits before RPC. The session must end Lost,
// never Ready or Closed, while the host's file views stay usable.
#[cfg(any(target_os = "linux", feature = "macos-probe"))]
#[test]
fn workspace_v2_native_client_failed_session_with_hints() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::write(root.join("note.txt"), "한글\r\n").unwrap();
    let engine = if cfg!(target_os = "macos") {
        "/usr/bin/false"
    } else {
        "/bin/false"
    };
    let (mut client, peer) = control();
    let (mut hints, output) = UnixStream::pair().unwrap();
    hints.set_read_timeout(BUDGET).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_cataly-host"))
        .env_clear()
        .current_dir("/")
        .args(["connect", "workspace", engine])
        .stdin(Stdio::from(OwnedFd::from(peer)))
        .stdout(Stdio::from(OwnedFd::from(output)))
        .spawn()
        .unwrap();
    let mut id = 0;
    let accepted = call(&mut client, &mut id, json!({"Connect": "Workspace"}));
    assert_eq!(
        (&accepted["role"], &accepted["hints"]),
        (&json!("Workspace"), &json!(true))
    );
    let watch = |client: &mut UnixStream, id: &mut u64| {
        let mut reply = call(client, id, json!("WatchSessions"));
        match reply["Sessions"].take() {
            Value::Array(rows) => rows,
            other => panic!("expected sessions, got {other}"),
        }
    };
    assert!(watch(&mut client, &mut id).is_empty());

    let mut opened = call(&mut client, &mut id, json!("OpenSession"));
    let opening = opened["Session"].take();
    assert_eq!(
        (&opening["phase"], &opening["revision"]),
        (&json!("Opening"), &json!(0))
    );
    let session = opening["id"].as_str().unwrap().to_owned();

    // Each wakeup is consumed before re-arming; only the snapshot is state.
    let lost = (0..4)
        .find_map(|_| {
            hint(&mut hints);
            let rows = watch(&mut client, &mut id);
            let [row] = &rows[..] else {
                panic!("one session: {rows:?}")
            };
            assert_eq!(row["id"], json!(session));
            match row["phase"].as_str() {
                Some("Lost") => Some(row.clone()),
                Some("Opening") => None,
                _ => panic!("unconfirmed work reported as {row}"),
            }
        })
        .expect("session never reached Lost");
    assert_eq!(lost["revision"], json!(0));
    assert!(!lost["cause"].is_null(), "{lost}");
    assert_eq!(lost["cleanup_failed"], json!(false));

    let mut terminal = lost.clone();
    terminal["cause"] = Value::Null;
    for stale in [opening, terminal] {
        assert_eq!(
            call(&mut client, &mut id, json!({"AcknowledgeSession": stale})),
            json!({"Error": "Changed"})
        );
    }

    let listing = call(&mut client, &mut id, json!({"Open": {"path": root}}));
    assert_eq!(
        listing["Listing"]["entries"],
        json!([{"name": "note.txt", "directory": false}])
    );
    let preview = call(
        &mut client,
        &mut id,
        json!({"Preview": {"path": "note.txt"}}),
    );
    assert_eq!(preview["Preview"]["total"], json!(8));
    expect_frame(&mut client, "한글\r\n".as_bytes(), "preview text");

    assert_eq!(
        call(&mut client, &mut id, json!({"AcknowledgeSession": lost})),
        json!({"Acknowledged": {"id": session}})
    );
    // The last arm is spent by either the worker's exit or the removal.
    hint(&mut hints);
    assert_eq!(
        call(&mut client, &mut id, json!("Sessions")),
        json!({"Sessions": []})
    );
    finish(client, child);
}

#[cfg(all(target_os = "macos", feature = "macos-probe"))]
#[test]
fn engine_v2_native_client() {
    replay(
        "engine",
        Path::new("/usr/bin/false"),
        include_str!("fixtures/engine-v2.jsonl"),
    );
}
