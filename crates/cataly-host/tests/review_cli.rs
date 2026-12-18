#![cfg(any(target_os = "linux", target_os = "macos"))]

use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdout, Command, Stdio};

fn line(out: &mut impl BufRead) -> (String, Value) {
    let mut raw = String::new();
    out.read_line(&mut raw).unwrap();
    assert!(raw.ends_with('\n'), "expected a JSONL record, got {raw:?}");
    let value = serde_json::from_str(&raw).unwrap();
    (raw, value)
}

fn start(mode: &str) -> (tempfile::TempDir, Child, BufReader<ChildStdout>) {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    fs::write(root.path().join("file1"), "이전\n").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_cataly-host"))
        .arg(mode)
        .arg(root.path())
        .arg("file1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let (_, initial) = line(&mut out);
    let file = &initial["Review"]["files"][0];
    assert_eq!(file["path"], "file1");
    assert_eq!(file["before"]["Ok"], "이전\n".len());
    assert_eq!(file.get("after"), Some(&Value::Null));
    assert_eq!(file.get("changed"), Some(&Value::Null));
    (root, child, out)
}

fn finish(mut child: Child, out: &mut impl BufRead, code: i32) {
    assert!(out.fill_buf().unwrap().is_empty(), "unexpected stdout");
    assert_eq!(child.wait().unwrap().code(), Some(code));
}

#[test]
fn changed_korean_text_escapes_escape_in_json() {
    let (root, mut child, mut out) = start("review");
    fs::write(root.path().join("file1"), "이후\u{1b}\n").unwrap();
    child.stdin.take().unwrap().write_all(b"compare\n").unwrap();

    let (_, result) = line(&mut out);
    assert_eq!(result["Review"]["revision"], 2);
    assert_eq!(result["Review"]["files"][0]["changed"], true);
    let (raw, record) = line(&mut out);
    assert!(raw.contains(r"\u001b") && !raw.contains('\u{1b}'));
    assert_eq!(record[0], 0);
    let diff = record[1]["Ok"].as_str().unwrap();
    assert!(diff.contains("\n@@ "));
    assert!(diff.contains("-이전\n") && diff.contains("+이후\u{1b}\n"));
    finish(child, &mut out, 0);
}

#[test]
fn bundle_verifies_the_displayed_bytes_but_rejects_an_identical_replacement() {
    for replace in [false, true] {
        let (root, mut child, mut out) = start("review-bundle");
        let file = root.path().join("file1");
        fs::write(&file, "이후\n").unwrap();
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "compare").unwrap();
        let (_, comparison) = line(&mut out);
        assert_eq!(comparison["Review"]["files"][0]["changed"], true);
        writeln!(stdin, r#"{{"indices":[0],"instruction":"검토"}}"#).unwrap();
        let (_, header) = line(&mut out);
        let (raw, payload) = line(&mut out);
        let text = raw.strip_suffix('\n').unwrap();
        let bundle = &header["ReviewBundle"];
        assert_eq!(bundle["bytes"], text.len());
        let digest = cataly_protocol::review_digest(text.as_bytes());
        assert_eq!(bundle["sha256"], json!(digest));
        assert_eq!(payload["instruction"], "검토");
        let change = &payload["untrusted"][0];
        assert_eq!(change["path"], "file1");
        assert!(change["patch"].as_str().unwrap().contains("-이전\n+이후\n"));

        if replace {
            let other = root.path().join("other");
            fs::write(&other, "이후\n").unwrap();
            fs::rename(other, file).unwrap();
        }
        writeln!(stdin, "verify").unwrap();
        drop(stdin);
        if !replace {
            assert_eq!(line(&mut out).1, "Verified");
        }
        finish(child, &mut out, if replace { 2 } else { 0 });
    }
}

#[test]
fn missing_current_file_leaves_change_unknown() {
    let (root, mut child, mut out) = start("review");
    fs::remove_file(root.path().join("file1")).unwrap();
    child.stdin.take().unwrap().write_all(b"compare\n").unwrap();
    let (_, result) = line(&mut out);
    assert_eq!(result["Review"]["revision"], 2);
    let file = &result["Review"]["files"][0];
    assert_eq!(file["after"], json!({"Err": "Missing"}));
    assert_eq!(file.get("changed"), Some(&Value::Null));
    finish(child, &mut out, 2);
}

#[test]
fn other_input_and_eof_cancel_without_more_output() {
    for input in [b"cancel\n".as_slice(), b""] {
        let (_root, mut child, mut out) = start("review");
        child.stdin.take().unwrap().write_all(input).unwrap();
        finish(child, &mut out, 2);
    }
}
