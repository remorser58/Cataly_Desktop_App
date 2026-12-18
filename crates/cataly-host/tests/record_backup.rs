#![cfg(target_os = "linux")]

use std::fs::{self, File, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::json;
use tempfile::{TempDir, tempdir};

const NAME: &str = "custom.check";
const SESSION: &str = "11111111-1111-4111-8111-111111111111";

fn receipt(byte: u8) -> String {
    format!(
        "{{\"state\":\"OfflineCheckV1\",\"session\":\"{SESSION}\",\"digest\":{}}}\n",
        json!(vec![byte; 32]),
    )
}

fn write_receipt(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, Permissions::from_mode(0o600)).unwrap();
}

fn fixture() -> (TempDir, PathBuf, String) {
    let parent = tempdir().unwrap();
    fs::set_permissions(parent.path(), Permissions::from_mode(0o700)).unwrap();
    let src = parent.path().join("receipts");
    fs::create_dir(&src).unwrap();
    fs::set_permissions(&src, Permissions::from_mode(0o700)).unwrap();
    let pending = receipt(0);
    write_receipt(&src.join(NAME), &pending);
    (parent, src, pending)
}

fn run(op: &str, src: &Path, sha: Option<&str>, new: Option<&Path>) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_cataly-host"))
        .env_clear()
        .arg(op)
        .arg(src)
        .args(sha)
        .args(new)
        .output()
        .unwrap();
    for stream in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(stream);
        for private in [NAME, SESSION, "OfflineCheckV1"] {
            assert!(!text.contains(private), "{op} disclosed receipt data");
        }
    }
    output
}

fn backup(src: &Path, new: &Path) -> String {
    let out = run("backup-records", src, None, Some(new));
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1, "{stdout:?}");
    assert!(
        stdout
            .split_ascii_whitespace()
            .any(|word| word == "unresolved=1")
    );
    let sha = stdout
        .split_ascii_whitespace()
        .find_map(|word| word.strip_prefix("sha256="))
        .unwrap();
    assert_eq!(sha.len(), 64);
    assert!(
        sha.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    );
    sha.to_owned()
}

fn assert_absent(path: &Path) {
    assert_eq!(
        path.symlink_metadata().unwrap_err().kind(),
        ErrorKind::NotFound
    );
}

fn reject_snapshot(snapshot: &Path, sha: &str, new: &Path) {
    assert!(
        !run("verify-records", snapshot, Some(sha), None)
            .status
            .success()
    );
    assert!(
        !run("restore-records", snapshot, Some(sha), Some(new))
            .status
            .success()
    );
    assert_absent(new);
}

#[test]
fn pending_receipt_round_trips_and_existing_targets_are_preserved() {
    let (parent, src, pending) = fixture();
    let snapshot = parent.path().join("snapshot");
    let restored = parent.path().join("restored");
    let sha = backup(&src, &snapshot);
    assert!(
        run("verify-records", &snapshot, Some(&sha), None)
            .status
            .success()
    );
    assert!(
        run("restore-records", &snapshot, Some(&sha), Some(&restored))
            .status
            .success()
    );
    for dir in [&snapshot, &restored] {
        assert!(dir.symlink_metadata().unwrap().is_dir());
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o7777, 0o700);
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        let path = dir.join(NAME);
        let meta = path.symlink_metadata().unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.permissions().mode() & 0o7777, 0o600);
        assert_eq!(fs::read(path).unwrap(), pending.as_bytes());
    }

    let existing = parent.path().join("existing");
    fs::create_dir(&existing).unwrap();
    fs::write(existing.join("sentinel"), b"keep").unwrap();
    for (op, from, digest) in [
        ("backup-records", &src, None),
        ("restore-records", &snapshot, Some(sha.as_str())),
    ] {
        assert!(!run(op, from, digest, Some(&existing)).status.success());
        assert_eq!(fs::read(existing.join("sentinel")).unwrap(), b"keep");
        assert_eq!(fs::read_dir(&existing).unwrap().count(), 1);
    }
}

#[test]
fn verify_and_restore_reject_changed_evidence_and_malformed_digests() {
    let (parent, src, pending) = fixture();
    let snapshot = parent.path().join("snapshot");
    let new = parent.path().join("restored");
    let sha = backup(&src, &snapshot);
    for malformed in ["0", &"g".repeat(64)] {
        reject_snapshot(&snapshot, malformed, &new);
    }

    let original = snapshot.join(NAME);
    let extra = snapshot.join("extra.check");
    write_receipt(&original, &receipt(1));
    reject_snapshot(&snapshot, &sha, &new);
    write_receipt(&original, &pending);
    fs::rename(&original, &extra).unwrap();
    reject_snapshot(&snapshot, &sha, &new);
    fs::rename(&extra, &original).unwrap();
    write_receipt(&extra, &pending);
    reject_snapshot(&snapshot, &sha, &new);
    fs::remove_file(&extra).unwrap();
    fs::remove_file(&original).unwrap();
    reject_snapshot(&snapshot, &sha, &new);
}

#[test]
fn backup_rejects_busy_linked_and_damaged_sources_without_partial_targets() {
    let (parent, src, _) = fixture();
    let new = parent.path().join("snapshot");
    let reject = || {
        assert!(
            !run("backup-records", &src, None, Some(&new))
                .status
                .success()
        );
        assert_absent(&new);
    };

    let writer = File::open(&src).unwrap();
    writer.try_lock().unwrap();
    reject();
    drop(writer);

    let entry = src.join(NAME);
    let outside = parent.path().join("outside.check");
    fs::rename(&entry, &outside).unwrap();
    symlink(&outside, &entry).unwrap();
    reject();
    fs::remove_file(&entry).unwrap();
    fs::hard_link(&outside, &entry).unwrap();
    reject();
    fs::remove_file(&entry).unwrap();
    write_receipt(&entry, "damaged\n");
    reject();
}
