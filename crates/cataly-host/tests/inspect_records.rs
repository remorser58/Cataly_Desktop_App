#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

const A: &str = "0b9f6c1e-3d2a-4f5b-8c7d-1e2f3a4b5c6d";
const B: &str = "5e4d3c2b-1a09-4f8e-9d7c-6b5a4f3e2d1c";
const ATTEMPT: &str = "7a1d2c3b-4e5f-4a6b-9c8d-0f1e2d3c4b5a";
const PRIVATE: &str = "sensitive-test-data";

fn private_dir() -> TempDir {
    let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
    dir
}

fn put(dir: &Path, name: &str, bytes: &str) -> File {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(name))
        .unwrap();
    f.write_all(bytes.as_bytes()).unwrap();
    f
}

fn review(id: &str, end: Option<(bool, bool)>) -> String {
    let digest = [42u8; 32];
    let mut text = serde_json::json!({
        "session": id, "revision": 1, "bundle": digest, "target": digest,
    })
    .to_string();
    text.push('\n');
    if let Some((started, confirmed)) = end {
        text += &serde_json::json!({
            "session": id, "started": started, "confirmed": confirmed,
            "cause": (!confirmed).then_some("Exited"),
        })
        .to_string();
        text.push('\n');
    }
    text
}

fn apply(id: &str, end: &str) -> String {
    serde_json::to_string(&("apply-v1", id, ATTEMPT, [42u8; 32], [0, 4])).unwrap() + "\n" + end
}

fn inspect(dir: &Path, code: i32) -> String {
    let result = Command::new(env!("CARGO_BIN_EXE_cataly-host"))
        .env_clear()
        .arg("inspect-records")
        .arg(dir)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(code));
    let stdout = String::from_utf8(result.stdout).unwrap();
    let stderr = String::from_utf8(result.stderr).unwrap();
    for secret in [PRIVATE, ATTEMPT, dir.to_str().unwrap()] {
        assert!(!stdout.contains(secret) && !stderr.contains(secret));
    }
    stdout
}

#[test]
fn known_terminal_outcomes_are_resolved_without_printing_contents() {
    let records = private_dir();
    let dir = records.path();
    put(
        dir,
        &format!("{B}.review"),
        &review(B, Some((false, false))),
    );
    put(dir, &format!("{A}.review"), &review(A, Some((true, true))));
    put(dir, &format!("{A}.jsonl"), PRIVATE);
    let bytes = apply(A, "{\"Ok\":[\"applied\",\"failed\"]}\n");
    let file = put(dir, &format!("{A}.apply"), &bytes);
    let before = file.metadata().unwrap().modified().unwrap();
    let dir_before = dir.metadata().unwrap().modified().unwrap();
    assert_eq!(
        inspect(dir, 0),
        format!(
            "session={A} kind=apply state=failed retry=never\n\
             session={A} kind=review state=confirmed retry=never\n\
             session={B} kind=review state=not-sent retry=never\n"
        )
    );
    assert_eq!(dir.metadata().unwrap().modified().unwrap(), dir_before);
    assert_eq!(file.metadata().unwrap().modified().unwrap(), before);
    assert_eq!(
        fs::read_to_string(dir.join(format!("{A}.apply"))).unwrap(),
        bytes
    );
}

#[test]
fn pending_unknown_and_busy_never_permit_a_clean_exit() {
    for (kind, body, state) in [
        ("review", review(A, None), "pending"),
        ("review", review(A, Some((true, false))), "unknown"),
        (
            "review",
            review(A, Some((false, false))).replace("Exited", "Storage"),
            "storage-failed",
        ),
        (
            "review",
            review(A, Some((false, false))).replace("Exited", "Cleanup"),
            "cleanup-failed",
        ),
        ("apply", apply(A, ""), "pending"),
        (
            "apply",
            apply(A, "{\"Ok\":[\"unknown\",\"not-applied\"]}\n"),
            "unknown",
        ),
        (
            "apply",
            apply(A, "{\"Ok\":[\"applied\",\"applied\"]}\n"),
            "busy",
        ),
    ] {
        let dir = private_dir();
        let file = put(dir.path(), &format!("{A}.{kind}"), &body);
        if state == "busy" {
            file.lock().unwrap();
        }
        assert_eq!(
            inspect(dir.path(), 2),
            format!("session={A} kind={kind} state={state} retry=never\n")
        );
    }
}

#[test]
fn a_bad_entry_prevents_partial_conclusions() {
    for (name, bytes) in [
        (format!("{PRIVATE}.review"), review(B, None)),
        (format!("{B}.review"), review(A, None)),
        (format!("{B}.review"), review(B, None) + PRIVATE),
        (format!("{B}.apply"), apply(B, "{\"Err\":\"Changed\"}")),
        (
            format!("{B}.apply"),
            apply(B, "").replace("apply-v1", PRIVATE),
        ),
        (format!("{B}.apply"), PRIVATE.repeat(128)),
    ] {
        let dir = private_dir();
        put(
            dir.path(),
            &format!("{A}.review"),
            &review(A, Some((true, true))),
        );
        put(dir.path(), &name, &bytes);
        assert!(inspect(dir.path(), 2).is_empty());
    }
}

#[test]
fn missing_public_symlinked_and_aliased_evidence_is_not_clean() {
    let root = private_dir();
    let dir = root.path().join(PRIVATE);
    assert!(inspect(&dir, 2).is_empty());
    assert!(!dir.exists());
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
    assert!(inspect(&dir, 2).is_empty());
    fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
    let link = root.path().join("alias");
    symlink(&dir, &link).unwrap();
    assert!(inspect(&link, 2).is_empty());
    put(root.path(), "source", &review(A, Some((true, true))));
    let path = dir.join(format!("{A}.review"));
    fs::hard_link(root.path().join("source"), &path).unwrap();
    assert!(inspect(&dir, 2).is_empty());
    fs::remove_file(&path).unwrap();
    symlink(root.path().join("source"), &path).unwrap();
    assert!(inspect(&dir, 2).is_empty());
}

#[test]
fn ignored_history_names_cannot_bypass_the_scan_limit() {
    let dir = private_dir();
    for i in 0..1025 {
        File::create(dir.path().join(format!("{i}.jsonl"))).unwrap();
    }
    assert!(inspect(dir.path(), 2).is_empty());
}
