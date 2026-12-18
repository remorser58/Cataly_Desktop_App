#![cfg(target_os = "linux")]

use cataly_protocol::{Fault, Reply, Request, call};
use std::{
    fs::{self, Permissions},
    os::{
        fd::OwnedFd,
        unix::{
            fs::{PermissionsExt, symlink},
            net::UnixStream,
        },
    },
    path::Path,
    process::{Child, Command},
    time::Duration,
};

const HOST: &str = env!("CARGO_BIN_EXE_cataly-host");
const LIMIT: Duration = Duration::from_secs(5);

struct Reap(Child);
impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn private_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap()
}

fn decide(path: &Path, consent: bool) -> (Reply, String, String) {
    let existed = path.symlink_metadata().is_ok();
    let (mut stream, peer) = UnixStream::pair().unwrap();
    stream.set_read_timeout(Some(LIMIT)).unwrap();
    stream.set_write_timeout(Some(LIMIT)).unwrap();
    let mut host = Reap(
        Command::new(HOST)
            .arg("engine")
            .arg(path.with_file_name("omp"))
            .arg(path)
            .stdin(OwnedFd::from(peer))
            .spawn()
            .unwrap(),
    );
    let Reply::Confirm { session, phrase } = call(&mut stream, 1, Request::PrepareCancel).unwrap()
    else {
        panic!("expected a confirmation");
    };
    assert_eq!(path.symlink_metadata().is_ok(), existed);
    assert!(!session.is_empty() && !phrase.is_empty());
    if !consent {
        inspect(path, None);
    }
    let input = if consent {
        phrase.clone()
    } else {
        format!("{phrase}x")
    };
    let reply = call(&mut stream, 2, Request::Decide { input }).unwrap();
    assert!(host.0.wait().unwrap().success());
    (reply, session, phrase)
}

fn inspect(path: &Path, session: Option<&str>) {
    let output = Command::new(HOST)
        .arg("inspect-cancel")
        .arg(path)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(if session.is_some() { 0 } else { 2 })
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        stdout.contains("state=not-sent"),
        session.is_some(),
        "{stdout}"
    );
    if let Some(session) = session {
        assert!(stdout.contains(session), "{stdout}");
    }
}

#[test]
fn denied_decision_creates_nothing() {
    let dir = private_dir();
    let path = dir.path().join("receipt");
    assert!(matches!(
        decide(&path, false).0,
        Reply::Error(Fault::NotSent)
    ));
    assert!(dir.path().read_dir().unwrap().next().is_none());
}

#[test]
fn confirmed_missing_engine_leaves_a_private_receipt_and_refuses_reuse() {
    let dir = private_dir();
    let path = dir.path().join("receipt");
    let (reply, session, phrase) = decide(&path, true);
    assert!(matches!(reply, Reply::Error(Fault::Missing)));
    assert_eq!(
        path.symlink_metadata().unwrap().permissions().mode() & 0o7777,
        0o600
    );
    let bytes = fs::read(&path).unwrap();
    let engine = path.with_file_name("omp");
    for secret in [
        phrase.as_bytes(),
        engine.as_os_str().as_encoded_bytes(),
        path.as_os_str().as_encoded_bytes(),
    ] {
        assert!(!bytes.windows(secret.len()).any(|window| window == secret));
    }
    inspect(&path, Some(&session));
    assert!(matches!(
        decide(&path, true).0,
        Reply::Error(Fault::Storage)
    ));
    assert_eq!(fs::read(&path).unwrap(), bytes);
    fs::write(&path, b"invalid receipt").unwrap();
    inspect(&path, None);
}

#[test]
fn refuses_dangling_symlink_and_insecure_directory() {
    let dir = private_dir();
    let link = dir.path().join("receipt");
    let target = dir.path().join("missing-target");
    symlink(&target, &link).unwrap();
    assert!(matches!(
        decide(&link, true).0,
        Reply::Error(Fault::Storage)
    ));
    assert_eq!(fs::read_link(&link).unwrap(), target);
    assert!(!target.exists());
    let insecure = dir.path().join("insecure");
    fs::create_dir(&insecure).unwrap();
    fs::set_permissions(&insecure, Permissions::from_mode(0o755)).unwrap();
    let path = insecure.join("receipt");
    assert!(matches!(
        decide(&path, true).0,
        Reply::Error(Fault::Storage)
    ));
    assert!(insecure.read_dir().unwrap().next().is_none());
}
