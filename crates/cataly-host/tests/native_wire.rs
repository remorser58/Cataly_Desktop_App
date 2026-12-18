//! A non-SDK client's view of v2. Replay the documented payloads against the
//! real host; don't generate expectations with the codec under test.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use serde::Deserialize;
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

fn replay(role: &str, root: &Path, fixture: &str) {
    let (mut client, peer) = UnixStream::pair().unwrap();
    let budget = Some(Duration::from_secs(5));
    client.set_read_timeout(budget).unwrap();
    client.set_write_timeout(budget).unwrap();
    let mut host = Command::new(env!("CARGO_BIN_EXE_cataly-host"));
    host.env_clear().current_dir("/").args(["connect", role]);
    if matches!(role, "engine" | "recovery") {
        host.arg(root);
    } else if role == "workspace" {
        // No hint socket or usable engine. File operations must be independent.
        host.arg(root.join("missing-omp")).stdout(Stdio::null());
    }
    let mut child = host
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
        let header = (bytes.len() as u32).to_be_bytes();
        if matches!(step, Step::Send(_)) {
            client.write_all(&header[..1]).unwrap();
            client.write_all(&header[1..]).unwrap();
            client.write_all(bytes).unwrap();
        } else {
            let mut size = [0; 4];
            client.read_exact(&mut size).unwrap();
            assert_eq!(size, header, "{role} line {}: frame size", n + 1);
            let mut body = vec![0; bytes.len()];
            client.read_exact(&mut body).unwrap();
            assert_eq!(body, bytes, "{role} line {}: payload", n + 1);
        }
    }
    client.shutdown(Shutdown::Write).unwrap();
    assert_eq!(client.read(&mut [0]).unwrap(), 0);
    assert!(child.wait().unwrap().success());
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

#[cfg(all(target_os = "macos", feature = "macos-probe"))]
#[test]
fn engine_v2_native_client() {
    replay(
        "engine",
        Path::new("/usr/bin/false"),
        include_str!("fixtures/engine-v2.jsonl"),
    );
}
