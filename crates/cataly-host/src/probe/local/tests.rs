use super::*;
use crate::probe::tests::{READY, STATE};
use cataly_protocol::Reply;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use tokio::io::AsyncReadExt;

async fn request(line: &str, headers: &str, body: &[u8]) -> Result<Vec<u8>, Failure> {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let mut sender = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut receiver, _) = listener.accept().await.unwrap();
    let head = format!(
        "{line} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n{headers}\r\n\r\n"
    );
    sender.write_all(head.as_bytes()).await.unwrap();
    sender.write_all(body).await.unwrap();
    sender.shutdown().await.unwrap();
    transport::receive(&mut receiver, "/private/v1/chat/completions", addr.port()).await
}

#[tokio::test]
async fn expired_or_cancelled_launch_cannot_take_the_next_grant() {
    let path = Path::new("/bin/false");
    let target = Target::new(path, path, "11434", "synthetic").unwrap();
    let all = target.launches.available_permits();
    assert!(matches!(
        target.launch(Instant::now(), None).await,
        Err(Failure::Denied)
    ));
    let held = target.launches.acquire_many(all as u32).await.unwrap();
    let expires = Instant::now() + START;
    {
        let queued = target.launch(expires, None);
        tokio::pin!(queued);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(queued.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        drop(held);
        // The semaphore has woken this waiter, but it has not resumed yet.
    }
    let grant = target.launch(expires, None).await.unwrap();
    assert_eq!(target.launches.available_permits(), all - 1);
    drop(grant);
    assert_eq!(target.launches.available_permits(), all);
}

#[tokio::test]
async fn a_single_terminal_signal_never_confirms_a_stalled_peer() {
    use std::future::{pending, ready};
    let expires = std::time::Duration::ZERO;
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let first = Worker::complete(&listener, pending(), ready(Ok(())), expires).await;
    let second = Worker::complete(
        &listener,
        ready(Ok("not yet confirmed".into())),
        pending(),
        expires,
    )
    .await;
    assert_eq!(first, Err(super::Failure::Deadline));
    assert_eq!(second, Err(super::Failure::Deadline));
    let lost = Worker::complete(
        &listener,
        ready(Ok("partial".into())),
        ready(Err(super::Failure::Storage)),
        expires,
    )
    .await;
    assert_eq!(lost, Err(super::Failure::Storage));
}

#[tokio::test]
async fn extra_connection_while_waiting_for_rpc_is_denied_not_timed_out() {
    use std::future::{pending, ready};
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let _peer = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let result = Worker::complete(&listener, pending(), ready(Ok(())), DRAIN).await;
    assert_eq!(result, Err(Failure::Denied));
}

#[tokio::test]
async fn rejects_ambiguous_lengths_and_incomplete_posts() {
    for header in [
        "Content-Length: 2\r\ncontent-length: 2",
        "Content-Length: 2\r\nTransfer-Encoding: chunked",
        "Content-Length: 2\r\nContent-Encoding: gzip",
        "Content-Length: 2\r\nHost: other",
        "Content-Length: 2\r\nExpect: 100-continue",
        "Content-Length: 0",
        "Content-Length: 3",
        "Content-Length: 1048577",
    ] {
        assert!(
            request("POST /private/v1/chat/completions", header, b"{}")
                .await
                .is_err(),
            "{header}"
        );
    }
    for line in [
        "GET /private/v1/models",
        "HEAD /private/v1/chat/completions",
        "POST /other/v1/chat/completions",
    ] {
        assert_eq!(
            request(line, "Content-Length: 2", b"{}").await,
            Err(Failure::Protocol)
        );
    }
    assert_eq!(
        request(
            "POST /private/v1/chat/completions",
            "Content-Length: 2",
            b"{}"
        )
        .await
        .unwrap(),
        b"{}"
    );
}

#[tokio::test]
async fn revoked_at_connect_sends_no_http_bytes() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let _worker = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut client, _) = listener.accept().await.unwrap();
    let result = transport::forward(
        &transport::Hold::default(),
        &mut client,
        addr.port(),
        b"private",
        |_| Err(Failure::Denied),
    )
    .await;
    assert_eq!(result, Err(Failure::Denied));
    let (mut peer, _) = listener.accept().await.unwrap();
    assert_eq!(peer.read(&mut [0; 1]).await.unwrap(), 0);
}

#[tokio::test]
async fn rejects_redirect_before_exposing_location_to_worker() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let mut worker = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut client, _) = listener.accept().await.unwrap();
    let server = async {
        let (mut connection, _) = listener.accept().await.unwrap();
        let mut request = BufReader::new(&mut connection);
        let mut line = String::new();
        use tokio::io::AsyncBufReadExt;
        loop {
            line.clear();
            assert_ne!(request.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
        }
        let mut body = [0; 2];
        request.read_exact(&mut body).await.unwrap();
        assert_eq!(&body, b"{}");
        connection.write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /elsewhere\r\nContent-Length: 0\r\n\r\n").await.unwrap();
    };
    let hold = transport::Hold::default();
    let (result, ()) = tokio::join!(
        transport::forward(&hold, &mut client, addr.port(), b"{}", |_| Ok(())),
        server
    );
    assert!(result.is_err());
    drop(client);
    assert_eq!(worker.read(&mut [0]).await.unwrap(), 0);
}

// A deterministic RPC peer for control ordering, not an inference server.
const PEER: &str = r#"
printf '%s\n' local-confined "$READY"
IFS= read -r request
printf '%s\n' "$STATE"
for setting in set_auto_retry set_cache_warming set_auto_compaction set_event_filter; do
    IFS= read -r request
    case "$request" in *\"$setting\"*) ;; *) exit 2 ;; esac
    case "$setting" in
        set_cache_warming) data=',"data":{"mode":"off"}' ;;
        set_event_filter) data=',"data":{"messageUpdates":"delta","events":["message_update","message_end"]}' ;;
        *) data='' ;;
    esac
    printf '{"type":"response","id":"%s","command":"%s","success":true%s}\n' "$setting" "$setting" "$data"
done
if ! IFS= read -r prompt; then exit 0; fi
printf '%s\n' "$prompt" >> requests
printf '%s\n' '{"type":"response","id":"review","command":"prompt","success":true}'
if [ "$MODE" = lost ]; then exit 0; fi
printf '%s\n' '{"type":"message_end","messageId":"msg-2","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"확인한 답변"}]}}'
printf '%s\n' '{"type":"prompt_result","id":"review","agentInvoked":true,"sessionSettled":true,"status":"completed"}'
if IFS= read -r extra; then exit 3; fi
"#;

#[tokio::test]
async fn exact_review_only_after_final_checks_and_never_replayed() {
    for mode in [
        "ok",
        "lost",
        "changed",
        "revoked",
        "expired",
        "wrong-model",
        "paid",
        "remote",
        "tools",
        "nonempty",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input");
        fs::write(&path, "before").unwrap();
        let mut project = Project::open(dir.path().to_str().unwrap()).unwrap();
        project.baseline(vec!["input".into()], 1).unwrap();
        fs::write(&path, "after").unwrap();
        project.compare(1, 2).unwrap();
        let Reply::ReviewBundle { text, sha256, .. } =
            project.prepare_review(2, vec![0], "오류 확인").unwrap()
        else {
            panic!()
        };
        let (channel, mut controller) = UnixStream::pair().unwrap();
        if mode == "changed" {
            fs::write(&path, "stale").unwrap();
        }
        if mode == "revoked" {
            controller.write_all(b"no\n").unwrap();
        }
        let expires = if mode == "expired" {
            Instant::now()
        } else {
            Instant::now() + START
        };
        let grant = Grant {
            project: &project,
            revision: 2,
            digest: sha256,
            expires,
            tty: File::from(OwnedFd::from(channel)),
            live: None,
            policy: None,
        };
        const URL: &str = "http://127.0.0.1:4321/private/v1";
        let mut state: serde_json::Value = serde_json::from_str(STATE).unwrap();
        state["data"]["dumpTools"] = serde_json::json!([]);
        state["data"]["model"] = serde_json::json!({
            "id":"offline","provider":"cataly-local","api":"openai-completions",
            "baseUrl":if mode=="remote" {"https://example.invalid/v1"} else {URL},
            "supportsTools":mode=="tools",
            "cost":{"input":0,"output":0,"cacheRead":u32::from(mode=="paid"),"cacheWrite":0}
        });
        if mode == "nonempty" {
            state["data"]["messageCount"] = serde_json::json!(2);
        }
        let mut cmd = Command::new("/bin/sh");
        cmd.current_dir(dir.path())
            .env_clear()
            .env("MODE", mode)
            .env("READY", READY)
            .env("STATE", state.to_string())
            .args(["-ec", PEER]);
        let mut child = supervise::piped(cmd).spawn().unwrap();
        let started = AtomicBool::new(false);
        let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        let model = if mode == "wrong-model" {
            "cataly-local/other"
        } else {
            rpc::MODEL
        };
        let result = timeout(
            Duration::from_secs(3),
            exchange(
                &mut child,
                "sid",
                rpc::LocalRoute {
                    model,
                    history: None,
                    base_url: URL,
                    prior_messages: 0,
                    draft: false,
                },
                &text,
                &grant,
                &started,
                permit,
            ),
        )
        .await
        .unwrap();
        if result.is_err() {
            supervise::cleanup(&mut child).await.unwrap();
        }
        let log = dir.path().join("requests");
        assert_eq!(
            started.load(Ordering::Relaxed),
            matches!(mode, "ok" | "lost")
        );
        if started.load(Ordering::Relaxed) {
            let sent: serde_json::Value = serde_json::from_slice(&fs::read(log).unwrap()).unwrap();
            assert_eq!(
                sent,
                serde_json::json!({"type":"prompt","id":"review","message":text})
            );
        } else {
            assert!(!log.exists());
        }
        match mode {
            "ok" => assert_eq!(result.unwrap(), "확인한 답변"),
            "lost" | "wrong-model" | "paid" | "remote" | "tools" | "nonempty" => {
                assert_eq!(result, Err(Failure::Protocol))
            }
            _ => assert_eq!(result, Err(Failure::Denied)),
        }
    }
}
