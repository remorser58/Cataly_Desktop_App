#![cfg(any(target_os = "linux", target_os = "macos"))]

use serde_json::{Value, json};
use std::fs::{self, Permissions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

fn run(rows: &str, mode: &str, leaf: Option<&str>, input: &str, success: bool) -> Vec<Value> {
    let dir = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(fs::canonicalize("/tmp").unwrap())
        .unwrap();
    let path = dir.path().join("session.jsonl");
    let source = format!(
        r#"{{"type":"title","v":1}}
{{"type":"session","version":3,"id":"synthetic-session"}}
{rows}"#
    );
    fs::write(&path, &source).unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
    let before = fs::metadata(&path).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_cataly-host"))
        .env_clear()
        .current_dir("/")
        .arg(mode)
        .arg(&path)
        .args(leaf)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.success(), success, "{output:?}");
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("CANARY"));
    }
    let after = fs::metadata(&path).unwrap();
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
    assert_eq!(before.permissions(), after.permissions());
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn explicit_fork_and_catalog_selection_keep_tool_results_out_of_visible_text() {
    let rows = r#"{"type":"message","id":"00000001","parentId":null,"message":{"role":"user","content":"start"}}
{"type":"message","id":"00000004","parentId":"00000001","message":{"role":"toolResult","content":[{"type":"text","text":"TOOL_CANARY"}]}}
{"type":"message","id":"00000002","parentId":"00000004","message":{"role":"assistant","content":[{"type":"text","text":"a한b"}]}}
{"type":"message","id":"00000003","parentId":"00000001","message":{"role":"user","content":"SIBLING_CANARY"}}
"#;
    let commands = r#"{"Pieces":{"first":0}}
{"Read":{"index":0,"query":{"Page":{"from":0}}}}
{"Read":{"index":1,"query":{"Page":{"from":0}}}}
{"Read":{"index":2,"query":{"Copy":{"from":1,"to":4}}}}
{"Read":{"index":2,"query":{"Find":{"from":0,"query":"한"}}}}
"#;
    let direct = run(rows, "excerpts", Some("00000002"), commands, true);
    let select = format!("{{\"SelectExcerpts\":{{\"leaf\":\"00000002\"}}}}\n{commands}");
    let catalog = run(rows, "branches", None, &select, true);
    assert_eq!(catalog[0]["Branches"]["total"], 2);
    for replies in [direct.as_slice(), &catalog[1..]] {
        let [head, page, user, gap, selection, found] = replies else {
            panic!("unexpected replies: {replies:?}");
        };
        let header = &head["Excerpts"];
        assert_eq!(header["leaf"], "00000002");
        assert_eq!(header["coverage"], "Partial");
        assert_eq!(header["gaps"], 1);
        assert_eq!(header["bytes"], 10);
        assert_eq!(
            page["Pieces"]["entries"],
            json!([
                {"id":"00000001","kind":"User","bytes":5},
                {"id":"00000004","kind":"Tool","bytes":0},
                {"id":"00000002","kind":"Assistant","bytes":5}
            ])
        );
        assert_eq!(user, &json!([0, 5, "start"]));
        assert!(gap.get("Error").is_some());
        assert_eq!(selection, &json!([1, 5, "한"]));
        assert_eq!(found["TextMatch"]["range"], json!([1, 4]));
    }
}

#[test]
fn transcript_viewports_emit_matching_metadata_and_unmodified_text() {
    let rows = r#"{"type":"message","id":"00000001","parentId":null,"message":{"role":"user","content":"A한\r"}}
{"type":"message","id":"00000002","parentId":"00000001","message":{"role":"assistant","content":[{"type":"text","text":"\n답"}]}}
"#;
    let commands = r#"{"Viewport":{"at":2}}
{"PreviousViewport":{"before":5}}
{"PreviousViewport":{"before":3}}
{"Utf16Range":{"offset":1,"bytes":8,"location":1,"length":2}}
{"Page":{"from":0}}
"#;
    let replies = run(rows, "transcript", None, commands, true);
    let [_, forward, back, invalid, range, legacy] = replies.as_slice() else {
        panic!("unexpected transcript replies");
    };
    assert_eq!(forward[0]["Viewport"]["offset"], 1);
    assert_eq!(forward[0]["Viewport"]["blocks"][1]["start"], 5);
    assert_eq!(forward[1], "한\r\n답");
    assert_eq!(back[0]["Viewport"]["blocks"].as_array().unwrap().len(), 1);
    assert_eq!(back[1], "A한\r");
    assert_eq!(invalid, &json!({"Error":"InvalidPath"}));
    assert_eq!(range, &json!({"TextRange":{"from":4,"to":6}}));
    assert_eq!(legacy, &json!([0, 9, "A한\r\n답"]));
}

#[test]
fn all_gap_history_opens_but_cannot_be_read() {
    let replies = run(
        r#"{"type":"message","id":"00000001","parentId":null,"message":{"role":"assistant","content":[{"type":"thinking","thinking":"HIDDEN_CANARY"}]}}
"#,
        "excerpts",
        None,
        r#"{"Read":{"index":0,"query":{"Page":{"from":0}}}}
"#,
        true,
    );
    let header = &replies[0]["Excerpts"];
    assert_eq!(header["pieces"], 1);
    assert_eq!(header["gaps"], 1);
    assert_eq!(header["bytes"], 0);
    assert!(replies[1].get("Error").is_some());
}

#[test]
fn forward_parent_reference_refuses_even_an_explicit_leaf() {
    let rows = r#"{"type":"message","id":"00000002","parentId":"00000001","message":{"role":"user","content":"CHILD_CANARY"}}
{"type":"message","id":"00000001","parentId":null,"message":{"role":"user","content":"PARENT_CANARY"}}
"#;
    assert!(run(rows, "excerpts", Some("00000002"), "", false).is_empty());
}
