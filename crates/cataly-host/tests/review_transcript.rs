#![cfg(any(target_os = "linux", target_os = "macos"))]

use cataly_protocol::{
    Connection, Coverage, Fault, HostLaunch, PieceKind, Reply, Request, SpawnedHost, TextQuery,
    TextSource, review_digest,
};
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::fs::{self, Permissions};
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const HOST: &str = env!("CARGO_BIN_EXE_cataly-host");
const FIRST: &str = "11111111-1111-4111-8111-111111111111";
const NEXT: &str = "22222222-2222-4222-8222-222222222222";
const QUESTION: &str = "질문\r\n";
const ANSWER: &str = "🙂 답";
const META: &str = "PRIVATE_METADATA";
const TIP: &str = "00000007";
const TARGET: [u8; 32] = [1; 32];

fn lines(rows: &[Value]) -> String {
    let mut out = String::new();
    for row in rows {
        writeln!(&mut out, "{row}").unwrap();
    }
    out
}

// These rows also satisfy the more precise continued-review grammar. The
// first archive's exit is its tip; the appended turn starts from that exit.
fn turn(start: u32, question: &str, content: Value) -> String {
    const CWD: &str = "/tmp/cataly-review-fixture/workspace";
    const MODEL: &str = "synthetic";
    const KEY: &str = "cataly-local\0synthetic\0";
    let mut rows = Vec::new();
    if start == 0 {
        rows.extend([
            json!({"type":"title","v":1,"title":"","updatedAt":"t","pad":""}),
            json!({"type":"session","version":3,"id":FIRST,"cwd":CWD,"timestamp":"t"}),
            json!({"type":"model_change","model":"cataly-local/synthetic","resolvedModelIsFallback":false}),
            json!({"type":"thinking_level_change","thinkingLevel":null,"configured":null}),
        ]);
    }
    let timestamp = 42 + start;
    let mut reminder = json!({"conversation":"user:42:user","turn":format!("user:{timestamp}:user"),
        "placement":"prefix","reminder":format!("<system-reminder>\nToday: 2026-01-01; current working directory: '{CWD}'. Do not repeat this information in your reply.\n</system-reminder>")});
    if start == 0 {
        reminder["firstTurn"] = json!("abcde01234567890");
    }
    rows.extend([
        json!({"type":"custom","customType":"session_activation"}),
        json!({"type":"custom","customType":"date-cwd-reminder","data":reminder}),
    ]);
    if start == 0 {
        rows.push(json!({"type":"custom","customType":"committed-head","data":{
            "version":"19.8.1","modelKey":KEY,"parameterHashes":{},
            "systemPrompt":["You are omp's trusted coding assistant.",format!("<project-context>{META}</project-context>")],
            "wire":{"modelKey":KEY,"tools":[],"standby":[],"dialect":"glm","intentTracing":false,"pruned":false}
        }}));
    }
    rows.extend([
        json!({"type":"message","message":{"role":"user","attribution":"user","timestamp":timestamp,
            "content":[{"type":"text","text":question}]}}),
        json!({"type":"message","message":{"role":"assistant","model":MODEL,"api":"openai-completions",
            "provider":"cataly-local","content":content,"timestamp":timestamp+1,"duration":2,"ttft":1,
            "completedAt":timestamp+2,"stopReason":"stop",
            "usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,
                "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
            "contextSnapshot":{"promptTokens":0,"nonMessageTokens":0,"toolSchemaTokens":0,"compactionEpoch":0}
        }}),
        json!({"type":"custom","customType":"session_exit","data":{"reason":"dispose","kind":"normal","recordedAt":"t"}}),
    ]);
    for (offset, row) in rows
        .iter_mut()
        .skip(if start == 0 { 2 } else { 0 })
        .enumerate()
    {
        let id = start + offset as u32;
        row["id"] = json!(format!("{id:08x}"));
        row["parentId"] = json!(id.checked_sub(1).map(|p| format!("{p:08x}")));
        row["timestamp"] = json!("t");
        row["runtime"] = json!({"version":"19.8.1"});
    }
    lines(&rows)
}

fn first(answer: &str) -> String {
    turn(0, QUESTION, json!([{"type":"text","text":answer}]))
}

fn receipt(session: &str, question: &str, body: &str) -> [Value; 2] {
    [
        json!({"session":session,"revision":1,"bundle":review_digest(question.as_bytes()),"target":TARGET}),
        json!({"session":session,"started":true,"confirmed":true,"cause":null,"history":review_digest(body.as_bytes())}),
    ]
}

fn put(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, Permissions::from_mode(0o600)).unwrap();
}

struct Fixture {
    dir: tempfile::TempDir,
    review: PathBuf,
    history: PathBuf,
}

impl Fixture {
    fn new(body: &str) -> Self {
        let dir = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(std::env::temp_dir().canonicalize().unwrap())
            .unwrap();
        let review = dir.path().join(format!("{FIRST}.review"));
        let history = review.with_extension("jsonl");
        put(&history, body);
        put(&review, &lines(&receipt(FIRST, QUESTION, body)));
        Self {
            dir,
            review,
            history,
        }
    }
}

fn spawn(launch: HostLaunch<'_>) -> SpawnedHost {
    launch.spawn(Path::new(HOST)).unwrap()
}

fn open(path: &Path, excerpts: bool) -> Request {
    let path = path.to_str().unwrap().into();
    if excerpts {
        Request::OpenReviewExcerpts { path }
    } else {
        Request::OpenReviewTranscript { path }
    }
}

fn window(client: &mut Connection) -> u64 {
    match client.call(Request::OpenWindow).unwrap() {
        Reply::Window { window } => window,
        other => panic!("expected window, got {other:?}"),
    }
}

fn wrapped(window: u64, request: Request) -> Request {
    Request::InWindow {
        window,
        request: Box::new(request),
    }
}

fn page(document: u64) -> Request {
    Request::Text {
        source: TextSource::Transcript { document },
        query: TextQuery::Page { from: 0 },
    }
}

fn fault(client: &mut Connection, request: Request, expected: Fault) {
    let reply = client.call(request).unwrap();
    assert!(
        matches!(reply, Reply::Error(actual) if actual == expected),
        "expected {expected:?}, got {reply:?}"
    );
}

fn text(client: &mut Connection, request: Request, expected: &str) {
    let reply = client.call(request).unwrap();
    assert!(
        matches!(&reply, Reply::Preview { offset: 0, total, text, .. }
            if *total == expected.len() as u64 && text == expected),
        "expected {expected:?}, got {reply:?}"
    );
}

fn transcript(
    client: &mut Connection,
    request: Request,
    body: &str,
    tip: &str,
    blocks: u32,
) -> u64 {
    let reply = client.call(request).unwrap();
    let Reply::Transcript {
        document,
        session,
        leaf,
        digest,
        blocks: count,
        ..
    } = reply
    else {
        panic!("expected pinned transcript, got {reply:?}");
    };
    assert_eq!(session, FIRST);
    assert_eq!(leaf, tip);
    assert_eq!(digest, review_digest(body.as_bytes()));
    assert_eq!(count, blocks);
    document
}

#[test]
fn review_reopens_verify_before_using_warm_snapshots_and_keep_old_pins() {
    let body = first(ANSWER);
    let fixture = Fixture::new(&body);
    let mut host = spawn(HostLaunch::Files);
    let client = &mut host.connection;
    let other = window(client);
    let archive = fixture.history.to_str().unwrap();
    let review = &fixture.review;
    let original = format!("{QUESTION}{ANSWER}");
    let warm = transcript(
        client,
        wrapped(
            other,
            Request::OpenTranscript {
                path: archive.into(),
                leaf: None,
            },
        ),
        &body,
        TIP,
        2,
    );

    // Same archive bytes, but the receipt no longer certifies the user text.
    // An ordinary snapshot with the same digest must not satisfy either open.
    put(review, &lines(&receipt(FIRST, "wrong question", &body)));
    for excerpts in [false, true] {
        fault(client, open(review, excerpts), Fault::Protocol);
    }
    let record = lines(&receipt(FIRST, QUESTION, &body));
    put(review, &record);
    let pinned = transcript(client, open(review, false), &body, TIP, 2);
    text(client, page(pinned), &original);
    text(
        client,
        Request::RecoverReview {
            path: review.to_str().unwrap().into(),
        },
        ANSWER,
    );
    fault(client, wrapped(other, page(pinned)), Fault::Changed);
    fault(client, page(warm), Fault::Changed);
    assert_eq!(fs::read_to_string(review).unwrap(), record);
    assert_eq!(fs::read_to_string(&fixture.history).unwrap(), body);
    assert_eq!(fs::read_dir(fixture.dir.path()).unwrap().count(), 2);

    let replacement = first("다른 답");
    put(&fixture.history, &replacement);
    for excerpts in [false, true] {
        fault(client, open(review, excerpts), Fault::Changed);
    }
    put(review, &lines(&receipt(FIRST, QUESTION, &replacement)));
    text(client, page(pinned), &original);
    text(client, wrapped(other, page(warm)), &original);
    let new = transcript(client, open(review, false), &replacement, TIP, 2);
    text(client, page(new), &format!("{QUESTION}다른 답"));
    fault(client, page(pinned), Fault::Changed);
    text(client, wrapped(other, page(warm)), &original);
    assert!(host.shutdown().unwrap().success());
}

#[test]
fn only_explicit_excerpts_show_gaps_without_revealing_hidden_text() {
    const NOTICE: &str = "[Session persistence truncated large content]";
    let body = turn(
        0,
        QUESTION,
        json!([
            {"type":"text","text":format!("앞\n\n{NOTICE}")},
            {"type":"thinking","text":"PRIVATE_THINKING"},
            {"type":"text","text":"뒤"}
        ]),
    );
    let fixture = Fixture::new(&body);
    let mut host = spawn(HostLaunch::Files);
    let client = &mut host.connection;
    let other = window(client);
    let reply = client
        .call(wrapped(other, open(&fixture.review, true)))
        .unwrap();
    let Reply::Excerpts {
        document,
        session,
        leaf,
        digest,
        coverage: Coverage::Partial,
        pieces: 5,
        gaps: 2,
        bytes,
    } = reply
    else {
        panic!("expected explicit partial excerpts, got {reply:?}");
    };
    assert_eq!(
        (session.as_str(), leaf.as_str(), digest),
        (FIRST, TIP, review_digest(body.as_bytes()))
    );
    assert_eq!(bytes, (QUESTION.len() + "앞뒤".len()) as u64);
    fault(
        client,
        wrapped(other, open(&fixture.review, false)),
        Fault::Unsupported,
    );
    fault(client, wrapped(other, page(document)), Fault::Changed);
    let pieces = || Request::Pieces { document, first: 0 };
    fault(client, pieces(), Fault::Changed);
    let Reply::Pieces { entries, .. } = client.call(wrapped(other, pieces())).unwrap() else {
        panic!("expected pieces still pinned after the failed strict open");
    };
    assert!(entries.iter().map(|p| (p.kind, p.bytes)).eq([
        (PieceKind::User, QUESTION.len() as u64),
        (PieceKind::Assistant, 3),
        (PieceKind::Truncated, 0),
        (PieceKind::Thinking, 0),
        (PieceKind::Assistant, 3),
    ]));
    let piece = |index, query| {
        wrapped(
            other,
            Request::Text {
                source: TextSource::Piece { document, index },
                query,
            },
        )
    };
    for (index, visible) in [(0, QUESTION), (1, "앞"), (4, "뒤")] {
        text(client, piece(index, TextQuery::Page { from: 0 }), visible);
    }
    for (index, marker) in [(2, NOTICE), (3, "PRIVATE_THINKING")] {
        for query in [
            TextQuery::Page { from: 0 },
            TextQuery::Copy { from: 0, to: 1 },
            TextQuery::Find {
                from: 0,
                query: marker.into(),
            },
        ] {
            fault(client, piece(index, query), Fault::Denied);
        }
    }
    assert!(host.shutdown().unwrap().success());
}

#[test]
fn incomplete_and_invalid_receipts_never_open_either_view() {
    let body = first(ANSWER);
    let fixture = Fixture::new(&body);
    let [head, end] = receipt(FIRST, QUESTION, &body);
    let mut unconfirmed = end.clone();
    unconfirmed["confirmed"] = json!(false);
    unconfirmed["cause"] = json!("Cleanup");
    let mut no_archive = end.clone();
    no_archive.as_object_mut().unwrap().remove("history");
    let wrong_name = lines(&receipt(NEXT, QUESTION, &body));
    let fork = format!(
        "{body}{}",
        lines(&[json!({"type":"custom","id":"00000008","parentId":"00000005"})])
    );
    let mut host = spawn(HostLaunch::Files);
    for (record, bytes, expected) in [
        (
            lines(std::slice::from_ref(&head)),
            body.as_str(),
            Fault::Busy,
        ),
        (
            lines(&[head.clone(), unconfirmed]),
            &body,
            Fault::Unavailable,
        ),
        (
            lines(&[head.clone(), no_archive]),
            &body,
            Fault::Unsupported,
        ),
        (format!("{head}\ninvalid\n"), &body, Fault::Protocol),
        (wrong_name, &body, Fault::Denied),
        (
            lines(&receipt(FIRST, QUESTION, &fork)),
            &fork,
            Fault::Protocol,
        ),
    ] {
        put(&fixture.review, &record);
        put(&fixture.history, bytes);
        for excerpts in [false, true] {
            fault(
                &mut host.connection,
                open(&fixture.review, excerpts),
                expected,
            );
        }
    }
    assert!(host.shutdown().unwrap().success());
}

#[test]
fn continued_review_pins_original_session_and_needs_the_exact_ancestor() {
    let ancestor = first(ANSWER);
    let fixture = Fixture::new(&ancestor);
    let parent = fs::read_to_string(&fixture.review).unwrap();
    let next = fixture.dir.path().join(format!("{NEXT}.review"));
    let question = "다음 질문";
    let answer = "다음 답";
    let suffix = turn(8, question, json!([{"type":"text","text":answer}]));
    let body = format!("{ancestor}{suffix}");
    let write_next = |body: &str| {
        let mut record = receipt(NEXT, question, body);
        record[0]["source"] = json!({"session":FIRST,"receipt":review_digest(parent.as_bytes())});
        put(&next, &lines(&record));
        put(&next.with_extension("jsonl"), body);
    };
    write_next(&body);
    let mut host = spawn(HostLaunch::Files);
    let client = &mut host.connection;
    let pinned = transcript(client, open(&next, false), &body, "0000000c", 4);
    let visible = format!("{QUESTION}{ANSWER}{question}{answer}");
    text(client, page(pinned), &visible);
    text(
        client,
        Request::RecoverReview {
            path: next.to_str().unwrap().into(),
        },
        answer,
    );

    let mut changed_parent = receipt(FIRST, QUESTION, &ancestor);
    changed_parent[0]["revision"] = json!(2);
    put(&fixture.review, &lines(&changed_parent));
    fault(client, open(&next, false), Fault::Changed);
    put(&fixture.review, &parent);
    // Even a matching new tip digest cannot authenticate different earlier text.
    write_next(&format!("{}{suffix}", first("incorrect ancestor")));
    for excerpts in [false, true] {
        fault(client, open(&next, excerpts), Fault::Changed);
    }
    text(client, page(pinned), &visible);
    assert!(host.shutdown().unwrap().success());
}

#[test]
fn only_files_role_can_open_review_views_even_inside_a_window() {
    let fixture = Fixture::new(&first(ANSWER));
    let records = fixture.dir.path();
    let assert_denied = |launch, supports_windows| {
        let mut host = spawn(launch);
        let client = &mut host.connection;
        let other = if supports_windows { window(client) } else { 1 };
        for excerpts in [false, true] {
            fault(client, open(&fixture.review, excerpts), Fault::Denied);
            fault(
                client,
                wrapped(other, open(&fixture.review, excerpts)),
                Fault::Denied,
            );
        }
        assert!(host.shutdown().unwrap().success());
    };
    assert_denied(HostLaunch::Recovery { records }, false);
    #[cfg(target_os = "linux")]
    {
        let inert = Path::new("/bin/false");
        assert_denied(HostLaunch::Workspace { engine: inert }, true);
        for keep_history in [false, true] {
            assert_denied(
                HostLaunch::Local {
                    guard: inert,
                    engine: inert,
                    port: "11434",
                    model: "synthetic",
                    records,
                    keep_history,
                    standby: false,
                },
                true,
            );
        }
    }
}

#[test]
fn review_cli_reads_the_pinned_view_and_rejects_leaf_arguments() {
    let fixture = Fixture::new(&first(ANSWER));
    let visible = format!("{QUESTION}{ANSWER}");
    for (action, kind, input, expected) in [
        (
            "review-transcript",
            "Transcript",
            "{\"Page\":{\"from\":0}}\n",
            visible.as_str(),
        ),
        (
            "review-excerpts",
            "Excerpts",
            "{\"Read\":{\"index\":1,\"query\":{\"Page\":{\"from\":0}}}}\n",
            ANSWER,
        ),
    ] {
        let mut cmd = Command::new(HOST);
        cmd.env_clear()
            .current_dir("/")
            .arg(action)
            .arg(&fixture.review);
        let mut child = cmd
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
        assert!(output.status.success(), "{output:?}");
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        assert!(!stdout.contains(META));
        let replies: Vec<Value> = stdout
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let [header, page] = replies.as_slice() else {
            panic!("unexpected replies: {replies:?}");
        };
        assert_eq!(header[kind]["session"], FIRST);
        assert_eq!(page, &json!([0, expected.len(), expected]));
        let rejected = cmd.arg(TIP).output().unwrap();
        assert_eq!(rejected.status.code(), Some(2));
        assert!(rejected.stdout.is_empty());
    }
}
