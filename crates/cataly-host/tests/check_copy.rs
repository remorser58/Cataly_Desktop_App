#![cfg(target_os = "linux")]

use std::fs::{self, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use tempfile::{TempDir, tempdir};

fn private_dir() -> TempDir {
    let dir = tempdir().unwrap();
    fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
    dir
}

#[test]
fn check_copy_rejects_piped_approval() {
    let project = private_dir();
    let private = private_dir();
    let receipt = private.path().canonicalize().unwrap().join("receipt");
    let canary = "check-copy cat execution canary";
    fs::write(project.path().join("relativeFile"), canary).unwrap();

    let (reader, mut writer) = io::pipe().unwrap();
    writer.write_all(b"yes\napprove\n").unwrap();
    drop(writer);

    let output = Command::new(env!("CARGO_BIN_EXE_cataly-host"))
        .arg("check-copy")
        .arg(project.path().canonicalize().unwrap())
        .arg("/bin/cat")
        .arg(&receipt)
        .args(["relativeFile", "--", "relativeFile"])
        .stdin(Stdio::from(reader))
        .output()
        .unwrap();

    assert!(output.status.code().is_some_and(|code| code != 0));
    let error = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    assert!(
        error.contains("tty") || error.contains("terminal"),
        "{error}"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains(canary));
    assert_eq!(
        fs::symlink_metadata(receipt).unwrap_err().kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn snapshot_worker_rejects_direct_invocation() {
    let cwd = private_dir();
    let input = private_dir();
    let path = input.path().canonicalize().unwrap().join("canary");
    fs::write(&path, b"snapshot-worker cat execution canary").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_cataly-host"))
        .args(["snapshot-worker", "/bin/cat"])
        .arg(&path)
        .current_dir(cwd.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert!(output.status.code().is_some_and(|code| code != 0));
    assert!(output.stdout.is_empty());
    assert!(fs::read_dir(cwd.path()).unwrap().next().is_none());
    assert_eq!(
        fs::read(path).unwrap(),
        b"snapshot-worker cat execution canary"
    );
}
