//! CATALY_OMP=/abs/omp CATALY_SANDLOCK=/abs/sandlock CATALY_LIVE_CYCLES=2 cargo test --offline --release -p cataly-host --test live_soak -- --ignored --exact local_chat_live_soak --nocapture
#![cfg(target_os = "linux")]

use cataly_protocol::{
    CheckPhase, Connection, ContextSource, Fault, HostRole, MAX_RELAY_BODY, Reply, Request,
    TextQuery, TextSource, TurnOutcome, TurnPhase, read_session_change, review_digest,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::fs::{self, Permissions};
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::num::NonZeroUsize;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);
const MODEL: &str = "synthetic";

fn executable(name: &str) -> PathBuf {
    let path = PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("set {name}")));
    assert!(path.is_absolute(), "{name} must be an absolute path");
    let meta = path.metadata().unwrap();
    assert!(meta.is_file() && meta.permissions().mode() & 0o111 != 0);
    path
}

struct Host(Child);

impl Drop for Host {
    fn drop(&mut self) {
        // The control connection drops first, including when a turn fails.
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            match self.0.try_wait() {
                Ok(Some(status)) => {
                    assert!(
                        thread::panicking() || status.success(),
                        "host exit: {status}"
                    );
                    return;
                }
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
        assert!(thread::panicking(), "host failed to shut down");
    }
}

fn call(client: &mut Connection, request: Request) -> Reply {
    match client.call(request).unwrap() {
        Reply::Error(fault) => panic!("host rejected request: {fault:?}"),
        reply => reply,
    }
}

fn no_post(listener: &TcpListener) {
    assert!(
        matches!(listener.accept(), Err(e) if e.kind() == ErrorKind::WouldBlock),
        "duplicate or unapproved connection"
    );
}

struct ScratchWrite<'a> {
    call: &'a str,
    index: u32,
    text: &'a str,
}

struct Response<'a> {
    step: usize,
    text: &'a str,
    events: String,
    previous: Option<(&'a str, &'a str)>,
    writes: &'a [ScratchWrite<'a>],
    reject_second: bool,
}

impl<'a> Response<'a> {
    fn new(step: usize, text: &'a str) -> Self {
        Self::stream(step, text, &[])
    }

    fn stream(step: usize, text: &'a str, writes: &'a [ScratchWrite<'a>]) -> Self {
        let chunk = |delta: serde_json::Value, finish: Option<&str>| {
            serde_json::json!({
                "id": format!("chatcmpl-{step}"),
                "object": "chat.completion.chunk",
                "created": 1,
                "model": MODEL,
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]
            })
        };
        let draft = !writes.is_empty();
        let delta = if draft {
            let calls: Vec<_> = writes
                .iter()
                .enumerate()
                .map(|(position, write)| {
                    let path =
                        cataly_protocol::draft_name(writes.len() as u32, write.index).unwrap();
                    let args = serde_json::json!({"path":path,"content":write.text});
                    serde_json::json!({
                        "index":position, "type":"function", "id":write.call,
                        "function":{"name":"write","arguments":args.to_string()}
                    })
                })
                .collect();
            serde_json::json!({"role":"assistant","tool_calls":calls})
        } else {
            serde_json::json!({"role": "assistant", "content": text})
        };
        let content = chunk(delta, None);
        let stop = chunk(
            serde_json::json!({}),
            Some(if draft { "tool_calls" } else { "stop" }),
        );
        let events = format!("data: {content}\n\ndata: {stop}\n\ndata: [DONE]\n\n");
        Self {
            step,
            text,
            events,
            previous: None,
            writes,
            reject_second: false,
        }
    }
}

#[derive(Default)]
struct DraftReviews {
    digests: Vec<[u8; 32]>,
    replay: Option<Request>,
}

impl DraftReviews {
    fn reject_replay(&mut self, client: &mut Connection) {
        if let Some(request) = self.replay.take() {
            assert!(matches!(
                client.call(request).unwrap(),
                Reply::Error(Fault::Denied)
            ));
        }
    }

    fn review(&mut self, client: &mut Connection, session: &str, response: &Response<'_>) {
        let status = Request::DraftStatus {
            session: session.into(),
        };
        let reply = client.call(status).unwrap();
        if matches!(reply, Reply::Error(Fault::Busy)) {
            return;
        }
        let Reply::DraftApproval {
            call,
            phrase,
            text,
            sha256,
            part,
            ..
        } = reply
        else {
            panic!("unexpected draft status {reply:?}");
        };
        assert!(
            !response.reject_second || self.digests.len() < 2,
            "another write was offered after denial"
        );
        let write = response.writes.iter().find(|w| w.call == call).unwrap();
        let count = response.writes.len() as u32;
        assert_eq!(
            part,
            (count > 1).then_some(cataly_protocol::DraftPart {
                index: write.index,
                count,
            })
        );
        assert_eq!(text, write.text);
        assert_eq!(sha256, review_digest(text.as_bytes()));
        assert!(!self.digests.contains(&sha256), "repeated draft approval");

        // A stale call must not consume the pending decision for another file.
        self.reject_replay(client);
        let decide = |sha256| match part {
            Some(part) => Request::DecideDraftPart {
                session: session.into(),
                call: call.clone(),
                sha256,
                input: phrase.clone(),
                part,
            },
            None => Request::DecideDraft {
                session: session.into(),
                call: call.clone(),
                sha256,
                input: phrase.clone(),
            },
        };
        if response.reject_second && self.digests.len() == 1 {
            // The correct call, part and phrase cannot authorize the first file's digest.
            assert!(matches!(
                client.call(decide(self.digests[0])).unwrap(),
                Reply::Error(Fault::Denied)
            ));
        } else {
            assert!(matches!(
                client.call(decide(sha256)).unwrap(),
                Reply::Acknowledged { id } if id == session
            ));
        }
        self.digests.push(sha256);
        self.replay = Some(decide(sha256));
    }
}

fn message_text(message: &serde_json::Value) -> &serde_json::Value {
    let content = &message["content"];
    match content.as_array() {
        Some(parts) => &parts.last().unwrap()["text"],
        None => content,
    }
}

fn serve_post(mut stream: TcpStream, prompt: &str, response: &Response<'_>) -> u64 {
    let deadline = Instant::now() + TIMEOUT;
    let mut buf = vec![0; 16 * 1024];
    let mut filled = 0;
    let (head, length) = loop {
        stream
            .set_read_timeout(Some(deadline - Instant::now()))
            .unwrap();
        let n = stream.read(&mut buf[filled..]).unwrap();
        assert!(n > 0, "missing or oversize HTTP headers");
        filled += n;
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut req = httparse::Request::new(&mut headers);
        if let httparse::Status::Complete(head) = req.parse(&buf[..filled]).unwrap() {
            assert!(req.method == Some("POST") && req.path == Some("/v1/chat/completions"));
            let mut length = None;
            for header in req.headers.iter() {
                assert!(!header.name.eq_ignore_ascii_case("authorization"));
                if header.name.eq_ignore_ascii_case("content-length") {
                    assert!(length.is_none());
                    let value = std::str::from_utf8(header.value).unwrap();
                    length = Some(value.parse::<usize>().unwrap());
                }
            }
            break (head, length.expect("missing content length"));
        }
    };
    assert!((1..=MAX_RELAY_BODY).contains(&length) && filled <= head + length);
    buf.resize(head + length, 0);
    while filled < buf.len() {
        stream
            .set_read_timeout(Some(deadline - Instant::now()))
            .unwrap();
        let n = stream.read(&mut buf[filled..]).unwrap();
        assert!(n > 0, "truncated POST");
        filled += n;
    }
    let body: serde_json::Value = serde_json::from_slice(&buf[head..]).unwrap();
    assert!(body["model"] == MODEL && body["stream"] == true);
    if !response.writes.is_empty() {
        assert_eq!(body["tools"].as_array().unwrap().len(), 1);
        assert_eq!(body["tools"][0]["function"]["name"], "write");
    } else {
        assert!(body.get("tools").is_none());
    }
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2 * (response.step + 1), "wrong history");
    if let Some((question, answer)) = response.previous {
        assert!(messages[1]["role"] == "user" && message_text(&messages[1]) == question);
        assert!(messages[2]["role"] == "assistant" && message_text(&messages[2]) == answer);
    }
    let user = messages.last().unwrap();
    assert!(
        user["role"] == "user" && message_text(user) == prompt,
        "wrong approved turn"
    );

    let events = &response.events;
    stream.set_write_timeout(Some(TIMEOUT)).unwrap();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{events}",
        events.len()
    )
    .unwrap();
    // The host requests Connection: close. No pipelined second request.
    assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    length as u64
}

fn answer(
    client: &mut Connection,
    hints: &mut UnixStream,
    listener: &TcpListener,
    session: &str,
    prompt: &str,
    response: &Response<'_>,
    expected_turns: usize,
) -> u64 {
    // Drive both sockets under one deadline. A launch failure must be visible
    // even if OMP never reaches the server; never serve a second attempt.
    let deadline = Instant::now()
        + Duration::from_secs(150)
        + cataly_protocol::APPROVAL_WINDOW * response.writes.len() as u32;
    let mut posted = None;
    let mut reviews = DraftReviews::default();
    let expected_reviews = if response.reject_second {
        2
    } else {
        response.writes.len()
    };
    let turn = loop {
        let mut fds = [
            PollFd::new(listener, PollFlags::IN),
            PollFd::new(&*hints, PollFlags::IN),
        ];
        let remaining = deadline - Instant::now();
        assert!(!remaining.is_zero(), "turn timed out");
        let timeout = Timespec::try_from(remaining).unwrap();
        assert!(
            poll(&mut fds, Some(&timeout)).unwrap() > 0,
            "turn timed out"
        );
        if !fds[0].revents().is_empty() {
            assert!(posted.is_none(), "duplicate POST");
            let (stream, _) = listener.accept().unwrap();
            posted = Some(serve_post(stream, prompt, response));
        }
        if !fds[1].revents().is_empty() {
            read_session_change(hints).unwrap();
            let Reply::Turns(turns) = call(client, Request::WatchTurns) else {
                panic!("missing turn snapshot");
            };
            assert_eq!(turns.len(), expected_turns);
            let turn = turns.into_iter().find(|t| t.session == session).unwrap();
            if turn.phase == TurnPhase::Finished {
                break turn;
            }
            if reviews.digests.len() < response.writes.len() {
                reviews.review(client, session, response);
            }
        }
    };
    let expected_outcome = if response.reject_second {
        TurnOutcome::Unknown
    } else {
        TurnOutcome::ResponseConfirmed
    };
    assert!(
        turn.outcome() == expected_outcome && !turn.storage_failed,
        "outcome={:?} cause={:?} storage_failed={} POST bytes={posted:?}",
        turn.outcome(),
        turn.cause,
        turn.storage_failed
    );
    assert_eq!(reviews.digests.len(), expected_reviews);
    reviews.reject_replay(client);
    let version = turn.version;
    let usage = Request::TurnUsage {
        session: session.into(),
        version,
    };
    assert!(matches!(
        call(client, usage),
        Reply::TurnUsage { attempted_body_bytes: Some(bytes), .. } if Some(bytes) == posted
    ));
    if response.reject_second {
        return version;
    }
    assert_eq!(turn.bytes, response.text.len() as u64);
    let copy = Request::Text {
        source: TextSource::Turn {
            session: session.into(),
            version,
        },
        query: TextQuery::Copy {
            from: 0,
            to: turn.bytes,
        },
    };
    assert!(matches!(
        call(client, copy),
        Reply::Preview { total, text, .. } if total == turn.bytes && text == response.text
    ));
    version
}

fn forget(client: &mut Connection, session: &str, version: u64) {
    let forget = Request::ForgetTurn {
        session: session.into(),
        version,
    };
    assert!(matches!(call(client, forget), Reply::Acknowledged { id } if id == session));
}

fn idle(client: &mut Connection, host: &Host) {
    // EndChat signals the owner; it doesn't wait for the sandbox to exit.
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let Reply::Resources {
            occupied,
            conversations,
            reserved,
            revoked: false,
            ..
        } = call(client, Request::Resources)
        else {
            panic!("missing live resource snapshot");
        };
        if (occupied, conversations, reserved) == (0, 0, 0) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "leak: occupied={occupied} conversations={conversations} reserved={reserved}"
        );
        thread::sleep(Duration::from_millis(10));
    }
    for task in fs::read_dir(format!("/proc/{}/task", host.0.id())).unwrap() {
        match fs::read_to_string(task.unwrap().path().join("children")) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue, // thread exited
            result => assert!(
                result.unwrap().trim().is_empty(),
                "child leaked after EndChat"
            ),
        }
    }
}

#[test]
#[ignore = "opt-in release soak with trusted local OMP and Sandlock executables"]
fn local_chat_live_soak() {
    let cycles = std::env::var_os("CATALY_LIVE_CYCLES").map_or(2, |value| {
        value
            .to_str()
            .unwrap()
            .parse::<NonZeroUsize>()
            .expect("CATALY_LIVE_CYCLES must be a positive integer")
            .get()
    });
    let omp = executable("CATALY_OMP");
    let sandlock = executable("CATALY_SANDLOCK");
    let repeated = "a".repeat(4096);
    let answers = [
        Response::new(0, &repeated),
        Response::new(1, "안녕하세요. 오늘은 날씨가 맑습니다."),
        Response::new(2, "가까운 공원에서 산책하는 건 어떨까요?"),
        Response::new(3, "좋아요. 다음에 또 만나요."),
    ];
    // A private journal admits 1024 receipts over a host's lifetime, even
    // after forgetting turns. Keep the host alive up to that boundary.
    let per_host = 1024 / answers.len();
    for first in (1..=cycles).step_by(per_host) {
        let count = per_host.min(cycles - first + 1);
        run_host(&sandlock, &omp, first, count, &answers);
    }
}

#[test]
#[ignore = "requires trusted local OMP and Sandlock executables"]
fn live_chat_rejects_continuation_after_last_turn() {
    let omp = executable("CATALY_OMP");
    let sandlock = executable("CATALY_SANDLOCK");
    let answers: Vec<_> = (0..32).map(|i| Response::new(i, "확인했습니다.")).collect();
    run_host(&sandlock, &omp, 1, 1, &answers);
}

struct Live {
    client: Connection,
    hints: UnixStream,
    host: Host,
    listener: TcpListener,
    records: tempfile::TempDir,
}

fn private_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap()
}

fn launch(sandlock: &Path, omp: &Path, role: HostRole) -> Live {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let records = private_dir();
    let (control, peer) = UnixStream::pair().unwrap();
    let (hints, events) = UnixStream::pair().unwrap();
    hints.set_read_timeout(Some(TIMEOUT)).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_cataly-host"))
        .env_clear()
        .current_dir("/")
        .args(["connect", role.argument()])
        .args([sandlock, omp])
        .arg(address.port().to_string())
        .arg(MODEL)
        .arg(records.path())
        .stdin(Stdio::from(OwnedFd::from(peer)))
        .stdout(Stdio::from(OwnedFd::from(events)))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let host = Host(child);
    let mut client = Connection::new(control, role, TIMEOUT);
    assert!(client.negotiate().unwrap().hints);
    assert!(matches!(call(&mut client, Request::WatchTurns), Reply::Turns(t) if t.is_empty()));
    Live {
        client,
        hints,
        host,
        listener,
        records,
    }
}

fn native_selection(client: &mut Connection, session: &str, version: u64, raw: &str) {
    let read = |source| Request::Text {
        source,
        query: TextQuery::Utf16Range {
            offset: 0,
            bytes: raw.len() as u32,
            location: 0,
            length: raw.encode_utf16().count() as u32,
        },
    };
    assert!(matches!(
        client
            .call(read(TextSource::Turn {
                session: session.into(),
                version
            }))
            .unwrap(),
        Reply::Error(Fault::Unsupported)
    ));
    let pin_turn = || Request::PinTurn {
        session: session.into(),
        version,
        partial_copy: false,
    };
    let Reply::TurnPin { pin, bytes, .. } = call(client, pin_turn()) else {
        panic!("missing pin")
    };
    let source = || TextSource::TurnPin { pin, bytes };
    let Reply::TextRange { from, to } = call(client, read(source())) else {
        panic!("missing pinned range")
    };
    assert!(matches!(
        call(client, Request::Text { source: source(), query: TextQuery::Copy { from, to } }),
        Reply::Preview { text, .. } if text == raw
    ));
    assert!(matches!(call(client, pin_turn()), Reply::TurnPin { .. }));
    assert!(matches!(
        client.call(read(source())).unwrap(),
        Reply::Error(Fault::Changed)
    ));
}

fn run_host(sandlock: &Path, omp: &Path, first: usize, count: usize, answers: &[Response<'_>]) {
    let Live {
        records,
        listener,
        host,
        mut hints,
        mut client,
    } = launch(sandlock, omp, HostRole::Local);
    let address = listener.local_addr().unwrap();
    for cycle in first..first + count {
        let mut conversation = None;
        let mut previous = None;
        for response in answers {
            let prompt = format!("연습 대화 {cycle}의 {}번째 질문입니다.", response.step + 1);
            let offer = Request::OfferChat {
                previous,
                message: prompt.clone(),
            };
            let Reply::ChatOffer {
                conversation: id,
                session,
                phrase,
                destination,
                sha256,
            } = call(&mut client, offer)
            else {
                panic!("missing approval offer");
            };
            assert!(conversation.as_ref().is_none_or(|owner| owner == &id));
            assert!(destination.starts_with(&format!("{address} · {MODEL} ·")));
            assert!(sha256 == review_digest(prompt.as_bytes()));
            assert!(phrase.strip_prefix("CHAT-ONCE ").is_some_and(|code| {
                code.len() == 8 && code.bytes().all(|b| b.is_ascii_hexdigit())
            }));
            no_post(&listener);
            let approve = Request::DecideTurn {
                session: session.clone(),
                input: phrase,
            };
            assert!(matches!(call(&mut client, approve), Reply::Turn(t) if t.session == session));
            let version = answer(
                &mut client,
                &mut hints,
                &listener,
                &session,
                &prompt,
                response,
                1,
            );
            if cycle == first && response.step == 1 {
                native_selection(&mut client, &session, version, response.text);
            }
            forget(&mut client, &session, version);
            no_post(&listener);
            conversation = Some(id);
            previous = Some(session);
        }
        if answers.len() == 32 {
            let next = Request::OfferChat {
                previous,
                message: "한도를 넘긴 질문".into(),
            };
            assert!(matches!(
                client.call(next).unwrap(),
                Reply::Error(Fault::UnknownSession)
            ));
        } else {
            let end = Request::EndChat {
                conversation: conversation.unwrap(),
            };
            assert!(matches!(call(&mut client, end), Reply::ChatClosed { .. }));
        }
        idle(&mut client, &host);
        no_post(&listener);
        eprintln!(
            "cycle {cycle}: {} confirmed turns; host idle",
            answers.len()
        );
    }
    shutdown(
        client,
        host,
        &listener,
        records.path(),
        count * answers.len(),
    );
}

fn shutdown(
    client: Connection,
    host: Host,
    listener: &TcpListener,
    records: &Path,
    expected: usize,
) {
    drop(client);
    drop(host);
    no_post(listener);
    let mut receipts = 0;
    for entry in fs::read_dir(records).unwrap() {
        let metadata = entry.unwrap().metadata().unwrap();
        assert!(metadata.is_file() && metadata.permissions().mode() & 0o777 == 0o600);
        receipts += 1;
    }
    assert_eq!(receipts, expected);
}

struct Offer {
    conversation: String,
    session: String,
    phrase: String,
    prompt: String,
}

impl Offer {
    fn decide(&self, input: String) -> Request {
        Request::DecideTurn {
            session: self.session.clone(),
            input,
        }
    }
}

impl Live {
    fn start() -> Self {
        let mut live = launch(
            &executable("CATALY_SANDLOCK"),
            &executable("CATALY_OMP"),
            HostRole::Local,
        );
        let address = live.listener.local_addr().unwrap();
        assert!(matches!(
            call(&mut live.client, Request::ProviderStatus),
            Reply::ProviderStatus { port, model, hold: None }
                if port == address.port() && model == MODEL
        ));
        live
    }

    fn reject(&mut self, request: Request) {
        let reply = self.client.call(request).unwrap();
        assert!(
            matches!(
                reply,
                Reply::Error(Fault::Denied | Fault::Changed | Fault::UnknownSession)
            ),
            "expected rejection, got {reply:?}"
        );
        no_post(&self.listener);
    }

    fn offer(&mut self, request: Request, prompt: String, prefix: &str) -> Offer {
        let Reply::ChatOffer {
            conversation,
            session,
            phrase,
            sha256,
            ..
        } = call(&mut self.client, request)
        else {
            panic!("missing turn offer");
        };
        assert_eq!(sha256, review_digest(prompt.as_bytes()));
        assert!(phrase.strip_prefix(prefix).is_some_and(|code| {
            code.len() == 8 && code.bytes().all(|b| b.is_ascii_hexdigit())
        }));
        no_post(&self.listener);
        Offer {
            conversation,
            session,
            phrase,
            prompt,
        }
    }

    fn chat(&mut self, previous: Option<&str>, message: &str) -> Offer {
        let request = Request::OfferChat {
            previous: previous.map(str::to_owned),
            message: message.into(),
        };
        self.offer(request, message.into(), "CHAT-ONCE ")
    }

    fn context(&mut self, source: ContextSource) -> Offer {
        let Reply::ReviewBundle {
            revision,
            sha256,
            bytes,
            text,
        } = call(&mut self.client, prepare(source))
        else {
            panic!("missing context preview");
        };
        assert_eq!(bytes, text.len() as u64);
        assert_eq!(sha256, review_digest(text.as_bytes()));
        assert!(text.contains(INSTRUCTION));
        let request = Request::OfferContext { revision, sha256 };
        self.offer(request, text, "CONTEXT-ONCE ")
    }

    fn approve(&mut self, offer: &Offer, response: Response<'_>, turns: usize) -> u64 {
        no_post(&self.listener);
        let request = offer.decide(offer.phrase.clone());
        assert!(
            matches!(call(&mut self.client, request), Reply::Turn(t) if t.session == offer.session)
        );
        let version = answer(
            &mut self.client,
            &mut self.hints,
            &self.listener,
            &offer.session,
            &offer.prompt,
            &response,
            turns,
        );
        no_post(&self.listener);
        version
    }

    fn approve_check(&mut self, session: &str, input: String, sha256: [u8; 32], exit: i32) {
        no_post(&self.listener);
        let approve = Request::DecideCheck {
            session: session.into(),
            input,
            sha256,
        };
        assert!(matches!(
            call(&mut self.client, approve),
            Reply::CheckStatus(info) if info.session == session
        ));
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let watch = Request::WatchCheck {
                session: session.into(),
            };
            let Reply::CheckStatus(info) = call(&mut self.client, watch) else {
                panic!("missing check status");
            };
            if info.phase == CheckPhase::Finished {
                assert!(info.started && !info.storage_failed, "{info:?}");
                assert_eq!(info.exit, Some(exit), "{info:?}");
                break;
            }
            read_session_change(&mut cataly_protocol::Deadline::new(&self.hints, deadline))
                .unwrap();
        }
        no_post(&self.listener);
    }

    fn check_output(&mut self, session: &str) -> String {
        let read = Request::ReadCheck {
            session: session.into(),
            offset: 0,
        };
        let Reply::Preview { text, total, .. } = call(&mut self.client, read) else {
            panic!("missing check output");
        };
        assert_eq!(total, text.len() as u64);
        text
    }

    fn forget_check(&mut self, session: &str) {
        let forget = Request::ForgetCheck {
            session: session.into(),
        };
        assert!(
            matches!(call(&mut self.client, forget), Reply::Acknowledged { id } if id == session)
        );
    }

    fn finish(self, receipts: usize) {
        shutdown(
            self.client,
            self.host,
            &self.listener,
            self.records.path(),
            receipts,
        );
    }
}

#[test]
#[ignore = "requires trusted local OMP and Sandlock executables"]
fn live_context_saved_turn_requires_intact_receipt_after_restart() {
    let mut saved = launch(
        &executable("CATALY_SANDLOCK"),
        &executable("CATALY_OMP"),
        HostRole::LocalHistory,
    );
    let message = "복구할 질문";
    let save = saved.offer(
        Request::OfferSavedChat {
            message: message.into(),
        },
        message.into(),
        "SAVE-ONCE ",
    );
    assert_eq!(save.conversation, save.session);
    let answer = "보관한 응답";
    let version = saved.approve(&save, Response::new(0, answer), 1);
    forget(&mut saved.client, &save.session, version);
    idle(&mut saved.client, &saved.host);
    let Live {
        client,
        host,
        listener,
        records,
        ..
    } = saved;
    shutdown(client, host, &listener, records.path(), 2);
    let path = records.path().join(format!("{}.jsonl", save.session));
    let receipt = path.with_extension("review");
    let mut live = Live::start();
    let Reply::Transcript { leaf, digest, .. } = call(
        &mut live.client,
        Request::OpenTranscript {
            path: path.to_str().unwrap().into(),
            leaf: None,
        },
    ) else {
        panic!("missing saved chat")
    };
    let source = || ContextSource::Branch {
        path: path.to_str().unwrap().into(),
        leaf: leaf.clone(),
        digest,
    };
    let preview = live.context(source());
    assert!(preview.prompt.contains(message) && preview.prompt.contains(answer));
    let approved = live.approve(&preview, Response::new(0, "next answer"), 1);
    forget(&mut live.client, &preview.session, approved);
    assert_eq!(review_digest(&fs::read(&path).unwrap()), digest);
    let stale = live.context(source());
    fs::write(receipt, b"invalid\n").unwrap();
    assert!(matches!(
        live.client
            .call(stale.decide(stale.phrase.clone()))
            .unwrap(),
        Reply::Error(Fault::Protocol)
    ));
    live.finish(1);
}

#[test]
#[ignore = "requires trusted local OMP and Sandlock executables"]
fn live_native_resume_extends_only_verified_copies() {
    let mut live = launch(
        &executable("CATALY_SANDLOCK"),
        &executable("CATALY_OMP"),
        HostRole::LocalHistory,
    );
    let seed = "첫 질문";
    let offer = live.offer(
        Request::OfferSavedChat {
            message: seed.into(),
        },
        seed.into(),
        "SAVE-ONCE ",
    );
    let version = live.approve(&offer, Response::new(0, "첫 답"), 1);
    forget(&mut live.client, &offer.session, version);
    idle(&mut live.client, &live.host);
    let mut reader = cataly_protocol::HostLaunch::Files
        .spawn(Path::new(env!("CARGO_BIN_EXE_cataly-host")))
        .unwrap();
    let mut expected = String::from("첫 질문첫 답");
    let mut source = offer.session.clone();
    for step in 1..=2 {
        let old = live.records.path().join(format!("{source}.jsonl"));
        let prior = fs::read(&old).unwrap();
        let message = format!("다음 질문 {step}");
        let Reply::ReviewBundle {
            revision,
            sha256,
            text,
            ..
        } = call(
            &mut live.client,
            Request::PrepareResume {
                session: source.clone(),
                message: message.clone(),
            },
        )
        else {
            panic!("missing resume preview")
        };
        assert!(text.contains(seed) && text.contains("첫 답") && text.contains(&message));
        let mut next = live.offer(
            Request::OfferResume { revision, sha256 },
            text,
            "RESUME-ONCE ",
        );
        next.prompt = message;
        let mut response = Response::new(step, "다음 답");
        response.previous = Some((seed, "첫 답"));
        let version = live.approve(&next, response, 1);
        forget(&mut live.client, &next.session, version);
        idle(&mut live.client, &live.host);
        assert_ne!(source, next.session);
        assert_eq!(prior, fs::read(old).unwrap());
        source = next.session;
        let new = live.records.path().join(format!("{source}.jsonl"));
        assert!(fs::read(&new).unwrap().starts_with(&prior));
        let path = new.with_extension("review").to_str().unwrap().to_owned();
        assert!(
            matches!(call(&mut live.client, Request::RecoverReview {path: path.clone()}), Reply::Preview{text,..} if text=="다음 답")
        );
        let Reply::Transcript {
            document,
            session,
            blocks,
            ..
        } = call(
            &mut reader.connection,
            Request::OpenReviewTranscript { path },
        )
        else {
            panic!("missing verified transcript")
        };
        assert_eq!(session, offer.session);
        assert_eq!(blocks, 2 * (step as u32 + 1));
        expected.push_str(&format!("다음 질문 {step}다음 답"));
        assert!(matches!(call(&mut reader.connection, Request::Text {
            source: TextSource::Transcript { document },
            query: TextQuery::Page { from: 0 },
        }), Reply::Preview { text, .. } if text == expected));
    }
    assert!(reader.shutdown().unwrap().success());
    live.finish(6);
}

#[test]
#[ignore = "requires trusted local OMP and Sandlock executables"]
fn live_native_draft_transfers_once_and_requires_separate_consent() {
    let mut live = Live::start();
    let project = private_dir();
    let name = "대상.txt";
    let file = project.path().join(name);
    fs::write(&file, "untouched\n").unwrap();
    let open = || Request::Open {
        path: project.path().to_str().unwrap().into(),
    };
    call(&mut live.client, open());
    let message = "Write a short example to draft.txt";
    let offer = live.offer(
        Request::OfferDraft {
            message: message.into(),
        },
        message.into(),
        "DRAFT-ONCE ",
    );
    let draft = "초안 한 줄\n";
    let writes = [ScratchWrite {
        call: "draft_test",
        index: 0,
        text: draft,
    }];
    let version = live.approve(&offer, Response::stream(0, draft, &writes), 1);
    let stage = |version| Request::StageDraft {
        session: offer.session.clone(),
        version,
        path: name.into(),
    };
    let Reply::Window { window } = call(&mut live.client, Request::OpenWindow) else {
        panic!()
    };
    let sibling = |request| Request::InWindow {
        window,
        request: Box::new(request),
    };
    call(&mut live.client, sibling(open()));
    live.reject(sibling(stage(version)));
    live.reject(stage(version + 1));
    let Reply::EditPreview {
        paths,
        root,
        text,
        sha256,
        ..
    } = call(&mut live.client, stage(version))
    else {
        panic!("missing draft diff")
    };
    assert_eq!(paths, [name]);
    assert_eq!(Path::new(&root), project.path());
    assert!(text.contains("untouched") && text.contains(draft.trim()));
    let apply = || Request::OfferApply {
        session: offer.session.clone(),
        sha256,
        indices: vec![0],
    };
    let decide = |input| Request::DecideApply {
        session: offer.session.clone(),
        input,
    };
    let Reply::ApplyOffer { phrase, .. } = call(&mut live.client, apply()) else {
        panic!()
    };
    live.reject(decide(String::new()));
    live.reject(decide(phrase));
    assert_eq!(fs::read_to_string(&file).unwrap(), "untouched\n");
    let Reply::ApplyOffer { phrase, .. } = call(&mut live.client, apply()) else {
        panic!()
    };
    live.reject(sibling(decide(phrase.clone())));
    let Reply::ApplyReport {
        files,
        storage_failed: false,
        ..
    } = call(&mut live.client, decide(phrase.clone()))
    else {
        panic!("missing apply receipt")
    };
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, name);
    assert_eq!(files[0].status, cataly_protocol::ApplyStatus::Applied);
    assert_eq!(fs::read_to_string(file).unwrap(), draft);
    live.reject(decide(phrase));
    live.reject(stage(version));
    forget(&mut live.client, &offer.session, version);
    idle(&mut live.client, &live.host);
    live.finish(2);
}

const SET_PATHS: [&str; 3] = ["초안.txt", "beta.txt", "alpha.txt"];
const SET_TEXT: [&str; 3] = ["first \"line\"\n", "둘째 줄\n", "third line\n"];
const ORIGINAL: &str = "unchanged\n";

fn draft_set(live: &mut Live, project: &Path, reject_second: bool) -> (String, u64) {
    for name in SET_PATHS {
        fs::write(project.join(name), ORIGINAL).unwrap();
    }
    call(
        &mut live.client,
        Request::Open {
            path: project.to_str().unwrap().into(),
        },
    );
    // The SSE positions, scratch indices and lexical project order all differ.
    let writes = [
        ScratchWrite {
            call: "draft_call_0",
            index: 2,
            text: SET_TEXT[2],
        },
        ScratchWrite {
            call: "draft_call_1",
            index: 0,
            text: SET_TEXT[0],
        },
        ScratchWrite {
            call: "draft_call_2",
            index: 1,
            text: SET_TEXT[1],
        },
    ];
    let count = writes.len() as u32;
    let instruction = "Draft three short examples.";
    let prompt = cataly_protocol::draft_set_prompt(count, instruction).unwrap();
    assert!(SET_PATHS.iter().all(|name| !prompt.contains(*name)));
    let offer = live.offer(
        Request::OfferDraftSet {
            count,
            instruction: instruction.into(),
        },
        prompt,
        "DRAFT-SET-ONCE ",
    );
    assert_eq!(offer.conversation, offer.session);
    let expected = serde_json::to_string(&SET_TEXT).unwrap();
    let mut response = Response::stream(0, &expected, &writes);
    response.reject_second = reject_second;
    let version = live.approve(&offer, response, 1);
    live.reject(offer.decide(offer.phrase.clone()));
    (offer.session, version)
}

fn stage_set(session: &str, version: u64) -> Request {
    Request::StageDraftSet {
        session: session.into(),
        version,
        paths: SET_PATHS.map(String::from).into(),
    }
}

fn staged_set(live: &mut Live, project: &Path) -> (String, u64, [u8; 32]) {
    let (session, version) = draft_set(live, project, false);
    let Reply::EditPreview {
        root,
        paths,
        sha256,
        text,
        ..
    } = call(&mut live.client, stage_set(&session, version))
    else {
        panic!("missing draft set diff");
    };
    assert_eq!(Path::new(&root), project);
    assert_eq!(paths, SET_PATHS);
    for draft in SET_TEXT {
        assert!(text.contains(draft.trim_end()));
    }
    (session, version, sha256)
}

#[test]
#[ignore = "requires trusted local OMP and Sandlock executables"]
fn live_native_draft_set_stages_by_index_and_applies_only_selected_files() {
    let mut live = Live::start();
    let project = private_dir();
    let (session, version, sha256) = staged_set(&mut live, project.path());
    let apply = Request::OfferApply {
        session: session.clone(),
        sha256,
        indices: vec![0, 2],
    };
    let Reply::ApplyOffer {
        phrase, indices, ..
    } = call(&mut live.client, apply)
    else {
        panic!("missing subset offer");
    };
    assert_eq!(indices, [0, 2]);
    assert_set(project.path(), [ORIGINAL; 3]);
    let decide = || Request::DecideApply {
        session: session.clone(),
        input: phrase.clone(),
    };
    let Reply::ApplyReport {
        files,
        storage_failed: false,
        ..
    } = call(&mut live.client, decide())
    else {
        panic!("missing subset receipt");
    };
    assert_eq!(files.len(), 2);
    for (file, index) in files.iter().zip([0, 2]) {
        assert_eq!(file.path, SET_PATHS[index]);
        assert_eq!(file.status, cataly_protocol::ApplyStatus::Applied);
    }
    live.reject(decide());
    live.reject(stage_set(&session, version));
    assert_set(project.path(), [SET_TEXT[0], ORIGINAL, SET_TEXT[2]]);
    forget(&mut live.client, &session, version);
    idle(&mut live.client, &live.host);
    live.finish(2);
}

fn offer_edit_cat(
    live: &mut Live,
    project: &Path,
    parent: &str,
    preview: [u8; 32],
    args: &[&str],
) -> (String, String, [u8; 32]) {
    let tool = fs::canonicalize("/bin/cat").unwrap();
    let request = Request::OfferEditCheck {
        session: parent.into(),
        sha256: preview,
        indices: vec![1],
        paths: vec![SET_PATHS[1].into()],
        tool: tool.to_str().unwrap().into(),
        args: args.iter().map(|&arg| arg.into()).collect(),
    };
    let Reply::CheckOffer {
        session,
        phrase,
        sha256,
        manifest,
    } = call(&mut live.client, request)
    else {
        panic!("missing edit check offer");
    };
    assert_ne!(session, parent);
    assert!(phrase.strip_prefix("CHECK-EDIT-ONCE ").is_some_and(|code| {
        code.len() == 8 && code.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }));
    assert_eq!(sha256, review_digest(manifest.as_bytes()));
    let fields: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    let digest = cataly_protocol::bounded_digest(fs::File::open(&tool).unwrap(), u64::MAX).unwrap();
    let record = live.records.path().join(format!("{session}.check"));
    assert_eq!(
        fields,
        serde_json::json!([
            "check-edit-v1", project, tool, digest, args,
            [{
                "path": SET_PATHS[1],
                "bytes": SET_TEXT[1].len(),
                "sha256": review_digest(SET_TEXT[1].as_bytes()),
            }],
            record, [parent, preview, [1]]
        ])
    );
    assert!(!record.exists());
    no_post(&live.listener);
    (session, phrase, sha256)
}

fn assert_set(project: &Path, expected: [&str; 3]) {
    for (name, text) in SET_PATHS.into_iter().zip(expected) {
        assert_eq!(fs::read(project.join(name)).unwrap(), text.as_bytes());
    }
}

#[test]
#[ignore = "requires trusted local OMP and Sandlock executables"]
fn live_native_draft_set_check_reads_after_then_applies_only_checked_subset_once() {
    let mut live = Live::start();
    let project = private_dir();
    let (session, version, sha256) = staged_set(&mut live, project.path());
    let (check, consent, digest) =
        offer_edit_cat(&mut live, project.path(), &session, sha256, &["./beta.txt"]);
    live.approve_check(&check, consent, digest, 0);
    assert_eq!(live.check_output(&check), SET_TEXT[1]);

    let apply = |indices| Request::OfferApply {
        session: session.clone(),
        sha256,
        indices,
    };
    live.reject(apply(vec![0]));
    live.reject(apply(vec![1, 2]));
    let Reply::ApplyOffer {
        phrase, indices, ..
    } = call(&mut live.client, apply(vec![1]))
    else {
        panic!("missing checked apply offer");
    };
    assert_eq!(indices, [1]);
    assert!(phrase.starts_with("APPLY-ONCE "));
    assert_set(project.path(), [ORIGINAL; 3]);
    let decide = || Request::DecideApply {
        session: session.clone(),
        input: phrase.clone(),
    };
    let Reply::ApplyReport {
        files,
        storage_failed: false,
        ..
    } = call(&mut live.client, decide())
    else {
        panic!("missing checked apply receipt");
    };
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, SET_PATHS[1]);
    assert_eq!(files[0].status, cataly_protocol::ApplyStatus::Applied);
    live.reject(decide());
    live.reject(apply(vec![1]));
    assert_set(project.path(), [ORIGINAL, SET_TEXT[1], ORIGINAL]);
    live.forget_check(&check);
    forget(&mut live.client, &session, version);
    idle(&mut live.client, &live.host);
    live.finish(3);
}

#[test]
#[ignore = "requires trusted local OMP and Sandlock executables"]
fn live_native_draft_set_declined_failed_or_forgotten_check_blocks_apply() {
    let mut live = Live::start();
    let project = private_dir();
    let (session, version, sha256) = staged_set(&mut live, project.path());
    let offer = |live: &mut Live, args: &[&str]| {
        offer_edit_cat(live, project.path(), &session, sha256, args)
    };
    let apply = || Request::OfferApply {
        session: session.clone(),
        sha256,
        indices: vec![1],
    };
    let missing = Request::OfferEditCheck {
        session: session.clone(),
        sha256,
        indices: vec![1],
        paths: vec![SET_PATHS[1].into()],
        tool: project.path().join("missing-tool").to_str().unwrap().into(),
        args: vec!["./beta.txt".into()],
    };
    assert!(matches!(
        live.client.call(missing).unwrap(),
        Reply::Error(_)
    ));
    live.reject(apply());
    let (declined, consent, digest) = offer(&mut live, &["./beta.txt"]);
    let decide = |input| Request::DecideCheck {
        session: declined.clone(),
        input,
        sha256: digest,
    };
    live.reject(decide(String::new()));
    live.reject(decide(consent));
    live.reject(apply());

    // Neither the unselected draft nor the actual project file may be read.
    let original = project.path().join(SET_PATHS[1]);
    let (failed, consent, digest) = offer(
        &mut live,
        &["./beta.txt", "./alpha.txt", original.to_str().unwrap()],
    );
    assert_ne!(failed, declined);
    live.approve_check(&failed, consent, digest, 1);
    let output = live.check_output(&failed);
    assert!(output.contains(SET_TEXT[1]));
    assert!(!output.contains(SET_TEXT[2]) && !output.contains(ORIGINAL));
    live.reject(apply());
    live.forget_check(&failed);
    live.reject(apply());

    let (passed, consent, digest) = offer(&mut live, &["./beta.txt"]);
    assert_ne!(passed, failed);
    live.approve_check(&passed, consent, digest, 0);
    let Reply::ApplyOffer { phrase, .. } = call(&mut live.client, apply()) else {
        panic!("missing checked apply offer");
    };
    live.forget_check(&passed);
    live.reject(Request::DecideApply {
        session: session.clone(),
        input: phrase,
    });
    live.reject(apply());
    assert_set(project.path(), [ORIGINAL; 3]);
    forget(&mut live.client, &session, version);
    idle(&mut live.client, &live.host);
    live.finish(3);
}

#[test]
#[ignore = "requires trusted local OMP and Sandlock executables"]
fn live_native_draft_set_rejects_partial_output_after_one_denial() {
    let mut live = Live::start();
    let project = private_dir();
    let (session, version) = draft_set(&mut live, project.path(), true);
    live.reject(stage_set(&session, version));
    live.reject(Request::StageDraft {
        session: session.clone(),
        version,
        path: SET_PATHS[2].into(),
    });
    live.reject(Request::ReadEdits {
        session: session.clone(),
    });
    assert_set(project.path(), [ORIGINAL; 3]);
    forget(&mut live.client, &session, version);
    idle(&mut live.client, &live.host);
    live.finish(1);
}

#[test]
#[ignore = "requires trusted local OMP and Sandlock executables"]
fn live_successful_http_status_cannot_mask_a_payment_error() {
    let mut live = Live::start();
    let first = live.chat(None, "local payment fence");
    call(&mut live.client, first.decide(first.phrase.clone()));
    let mut response = Response::new(0, "not confirmed");
    response.events = "data: {\"error\":{\"code\":\"billing_hard_limit_reached\"}}\n\n".into();
    let mut fds = [PollFd::new(&live.listener, PollFlags::IN)];
    assert_eq!(
        poll(&mut fds, Some(&Timespec::try_from(TIMEOUT).unwrap())).unwrap(),
        1
    );
    let (stream, _) = live.listener.accept().unwrap();
    serve_post(stream, &first.prompt, &response);
    loop {
        let Reply::Turns(turns) = call(&mut live.client, Request::WatchTurns) else {
            panic!()
        };
        if turns[0].phase == TurnPhase::Finished {
            assert!(turns[0].started && !turns[0].success);
            break;
        }
        read_session_change(&mut live.hints).unwrap();
    }
    assert!(matches!(
        call(&mut live.client, Request::ProviderStatus),
        Reply::ProviderStatus {
            hold: Some(cataly_protocol::ProviderHold::Payment),
            ..
        }
    ));
    live.reject(Request::OfferDraft {
        message: "no follow-up".into(),
    });
    live.finish(1);
}

const INSTRUCTION: &str = "Summarize only the selected data.";

fn prepare(source: ContextSource) -> Request {
    Request::PrepareContext {
        source,
        instruction: INSTRUCTION.into(),
    }
}

#[test]
#[ignore = "requires trusted local OMP and Sandlock executables"]
fn live_context_branch_continuation() {
    const SOURCE: &str = r#"{"type":"title","v":1}
{"type":"session","version":3,"id":"synthetic-session"}
{"type":"message","id":"00000001","parentId":null,"message":{"role":"user","content":"root-ask"}}
{"type":"message","id":"00000002","parentId":"00000001","message":{"role":"assistant","content":[{"type":"text","text":"선택된 답변"}]}}
{"type":"message","id":"00000003","parentId":"00000001","message":{"role":"assistant","content":[{"type":"text","text":"private-sibling"}]}}
"#;
    let dir = private_dir();
    let path = dir.path().join("private.jsonl");
    fs::write(&path, SOURCE).unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
    let branch = |source: &str| ContextSource::Branch {
        path: path.to_str().unwrap().into(),
        leaf: "00000002".into(),
        digest: review_digest(source.as_bytes()),
    };
    let mut live = Live::start();
    let stale = live.context(branch(SOURCE));
    // Even a change outside the selected path invalidates the reviewed source.
    let changed = SOURCE.replace("private-sibling", "changed-private-sibling");
    fs::write(&path, &changed).unwrap();
    live.reject(stale.decide(stale.phrase.clone()));

    let first = live.context(branch(&changed));
    assert!(first.prompt.contains("root-ask") && first.prompt.contains("선택된 답변"));
    assert!(!first.prompt.contains("private-sibling"));
    let reply = "selected response";
    let version = live.approve(&first, Response::new(0, reply), 1);
    forget(&mut live.client, &first.session, version);
    let next = live.chat(Some(&first.session), "Continue.");
    assert_eq!(next.conversation, first.conversation);
    let mut response = Response::new(1, "follow-up");
    response.previous = Some((&first.prompt, reply));
    let version = live.approve(&next, response, 1);
    forget(&mut live.client, &next.session, version);
    let end = Request::EndChat {
        conversation: next.conversation,
    };
    assert!(matches!(
        call(&mut live.client, end),
        Reply::ChatClosed { .. }
    ));
    idle(&mut live.client, &live.host);
    live.finish(2);
    assert_eq!(fs::read_to_string(path).unwrap(), changed);
}

#[test]
#[ignore = "requires trusted local OMP and Sandlock executables"]
fn live_context_delegation_and_suggested_check() {
    const SUGGESTION: &str = r#"{"action":"check-copy","paths":["note.txt"],"args":["note.txt"]}"#;
    const NOTE: &str = "private-check-output";
    let project = private_dir();
    let note = project.path().join("note.txt");
    fs::write(&note, NOTE).unwrap();
    let mut live = Live::start();
    let open = Request::Open {
        path: project.path().to_str().unwrap().into(),
    };
    assert!(matches!(
        call(&mut live.client, open),
        Reply::Listing { .. }
    ));
    let parent = live.chat(None, "private-parent-instruction");
    let version = live.approve(&parent, Response::new(0, SUGGESTION), 1);
    let delegate = |version| ContextSource::Delegate {
        session: parent.session.clone(),
        version,
    };
    live.reject(prepare(delegate(version + 1)));
    let Reply::Window { window } = call(&mut live.client, Request::OpenWindow) else {
        panic!("missing sibling window");
    };
    live.reject(Request::InWindow {
        window,
        request: Box::new(prepare(delegate(version))),
    });
    let denied = live.context(delegate(version));
    live.reject(denied.decide(String::new()));
    live.reject(denied.decide(denied.phrase.clone()));

    let child = live.context(delegate(version));
    assert_ne!(child.conversation, parent.conversation);
    assert!(child.prompt.contains("check-copy") && !child.prompt.contains(&parent.prompt));
    let child_version = live.approve(&child, Response::new(0, "child-only"), 2);
    live.reject(Request::OfferChat {
        previous: Some(child.session.clone()),
        message: "another child turn".into(),
    });
    live.reject(prepare(ContextSource::Delegate {
        session: child.session.clone(),
        version: child_version,
    }));
    forget(&mut live.client, &child.session, child_version);

    // Only the user supplies the executable. The remaining fields must match
    // the confirmed suggestion, and running it is a separate local approval.
    let suggested = |arg: &str| Request::OfferSuggestedCheck {
        session: parent.session.clone(),
        version,
        tool: "/bin/cat".into(),
        paths: vec!["note.txt".into()],
        args: vec![arg.into()],
    };
    live.reject(suggested("--version"));
    let Reply::CheckOffer {
        session,
        phrase,
        sha256,
        manifest,
    } = call(&mut live.client, suggested("note.txt"))
    else {
        panic!("missing suggested check offer");
    };
    assert_eq!(sha256, review_digest(manifest.as_bytes()));
    let fields: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    assert_eq!(
        fields[2],
        serde_json::json!(fs::canonicalize("/bin/cat").unwrap())
    );
    assert_eq!(fields[4], serde_json::json!(["note.txt"]));
    assert!(matches!(
        call(&mut live.client, Request::Resources),
        Reply::Resources { occupied: 1, .. }
    ));
    live.approve_check(&session, phrase, sha256, 0);
    let output = live.context(ContextSource::Check { session });
    assert!(output.prompt.contains(NOTE) && !output.prompt.contains("note.txt"));
    live.approve(&output, Response::new(0, "reviewed output"), 2);
    live.finish(4);
    assert_eq!(fs::read_to_string(note).unwrap(), NOTE);
}
