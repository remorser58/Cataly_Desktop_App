#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs::{self, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::time::SystemTime;

const SESSION: &str = "0b9f6c1e-3d2a-4f5b-8c7d-1e2f3a4b5c6d";
const OTHER: &str = "5e4d3c2b-1a09-4f8e-9d7c-6b5a4f3e2d1c";
const ATTEMPT: &str = "7a1d2c3b-4e5f-4a6b-9c8d-0f1e2d3c4b5a";
const MARK: &str = "ZZ-USER-INPUT-ZZ";

fn header_for(session: &str, idx: &[u32]) -> String {
    serde_json::to_string(&("apply-v1", session, ATTEMPT, [7u8; 32], idx)).unwrap() + "\n"
}
fn header(idx: &[u32]) -> String {
    header_for(SESSION, idx)
}
fn ok(states: &[&str]) -> String {
    serde_json::to_string(&Ok::<_, ()>(states)).unwrap() + "\n"
}
const ERR: &str = "{\"Err\":\"Changed\"}\n";

fn snapshot(path: &Path) -> (SystemTime, SystemTime, u32, Vec<u8>) {
    let dir = path.parent().unwrap();
    assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    let file = fs::metadata(path).unwrap();
    (
        fs::metadata(dir).unwrap().modified().unwrap(),
        file.modified().unwrap(),
        file.permissions().mode(),
        fs::read(path).unwrap(),
    )
}

fn run_with(bytes: &str, relative: bool) -> (Option<i32>, String, String) {
    let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
    let name = format!("{SESSION}.apply");
    let path = dir.path().join(&name);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap()
        .write_all(bytes.as_bytes())
        .unwrap();
    let before = snapshot(&path);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cataly-host"));
    cmd.env_clear().arg("inspect-apply").current_dir(dir.path());
    if relative {
        cmd.arg(&name)
    } else {
        cmd.arg(&path)
    };
    let out = cmd.output().unwrap();
    assert_eq!(
        before,
        snapshot(&path),
        "inspect-apply must not mutate anything"
    );
    let s = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    (out.status.code(), s(&out.stdout), s(&out.stderr))
}
fn run(bytes: &str) -> (Option<i32>, String, String) {
    run_with(bytes, false)
}

#[test]
fn all_applied_is_final_exit_0() {
    for n in [1u32, 16] {
        let idx: Vec<u32> = (0..n).collect();
        let (code, out, _) = run(&(header(&idx) + &ok(&vec!["applied"; n as usize])));
        assert_eq!(code, Some(0), "{out}");
        assert!(
            out.contains("state=final")
                && out.contains("retry=never")
                && !out.contains("candidate=")
        );
    }
}

#[test]
fn unknown_uses_index_value_not_position() {
    let (code, out, _) = run(&(header(&[0, 4, 9]) + &ok(&["applied", "unknown", "not-applied"])));
    assert_eq!(code, Some(2));
    assert!(
        out.contains(&format!("candidate=.cataly-{ATTEMPT}-4")),
        "{out}"
    );
    assert!(!out.contains(&format!("candidate=.cataly-{ATTEMPT}-1")));
    assert!(out.contains("state=final") && out.contains("retry=never"));
}

#[test]
fn err_changed_is_final_exit_2() {
    let (code, out, _) = run(&(header(&[2, 3]) + ERR));
    assert_eq!(code, Some(2));
    assert!(
        out.contains("state=final")
            && out.contains("retry=never")
            && out.matches("outcome=rejected").count() == 2,
        "{out}"
    );
}

#[test]
fn pending_and_torn_are_not_final() {
    let full = header(&[0, 1]) + &ok(&["applied", "applied"]);
    for b in [
        header(&[0, 1]),
        header(&[0, 1]).trim_end().into(),
        full[..full.len() - 5].into(),
        full.trim_end().into(),
    ] {
        let (code, out, _) = run(&b);
        assert_eq!(code, Some(2), "{b:?}");
        assert!(!out.contains("state=final"), "{b:?}: {out}");
    }
}

#[test]
fn invalid_fails_without_echoing_input() {
    let h1 = header(&[0]);
    let cases: Vec<String> = vec![
        String::new(),
        format!("{MARK}\n"),
        header(&[]),                          // 0 indices
        header(&(0..17).collect::<Vec<_>>()), // 17 indices
        header(&[3, 3]),
        header(&[5, 2]),
        header(&[16]),
        h1.replace("apply-v1", MARK),
        h1.replacen(',', ", ", 1),                   // non-canonical
        header_for(OTHER, &[0]) + &ok(&["applied"]), // session/filename mismatch
        header(&[0, 1]) + &ok(&["applied"]),         // count mismatch
        header(&[2, 3]) + &ok(&["failed", "applied"]),
        header(&[2, 3]) + &ok(&["not-applied", "applied"]),
        header(&[2, 3]) + &ok(&["unknown", "failed"]),
        h1.clone() + &ok(&[MARK]),
        h1.clone() + &ok(&["applied"]) + &format!("{MARK}\n"),
        h1.clone() + ERR + "\n",
        format!("{MARK}\n") + &h1,
    ];
    for b in cases {
        let (code, out, err) = run(&b);
        assert_eq!(code, Some(2), "{b:?}");
        assert!(!out.contains("state=final"), "{b:?}: {out}");
        for leak in [MARK, OTHER] {
            assert!(!out.contains(leak) && !err.contains(leak), "{b:?} leaked");
        }
    }
    let (code, out, _) = run_with(&(header(&[0]) + &ok(&["applied"])), true);
    assert_eq!(code, Some(2), "relative path must be rejected");
    assert!(!out.contains("state=final"));
}

#[test]
fn no_recovery_conclusion_from_missing_locked_or_aliased_records() {
    let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
    let path = dir.path().join(format!("{SESSION}.apply"));
    let check = |expected: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_cataly-host"))
            .env_clear()
            .arg("inspect-apply")
            .arg(&path)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        assert_eq!(
            String::from_utf8(out.stderr).unwrap(),
            format!("state={expected} retry=never\n")
        );
    };
    check("record-missing");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    file.lock().unwrap();
    file.write_all((header(&[0]) + &ok(&["applied"])).as_bytes())
        .unwrap();
    check("busy");
    drop(file);
    let alias = dir.path().join("alias");
    fs::hard_link(&path, &alias).unwrap();
    check("unavailable");
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&alias, &path).unwrap();
    check("unavailable");
}
