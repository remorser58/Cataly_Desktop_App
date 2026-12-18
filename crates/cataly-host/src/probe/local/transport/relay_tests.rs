use super::*;
use tokio::net::TcpListener;

const HEAD: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\n";
const CHUNKED: &str = "Transfer-Encoding: chunked\r\n";

#[test]
fn only_explicit_signals_revoke_the_host_across_byte_splits() {
    use ProviderHold::*;
    for (frame, expected) in [
        (r#"data:{"error":{"code":401}}"#, Authentication),
        (r#"data: {"error":"failed","status":"403"}"#, Authentication),
        (r#"data: {"error":{"status_code":402}}"#, Payment),
        (r#"data: {"type":"error","status":429}"#, RateLimit),
        (
            r#"data: {"error":{"code":"insufficient_quota"}}"#,
            RateLimit,
        ),
        (
            r#"data: {"error":{"type":"rate_limit_exceeded"}}"#,
            RateLimit,
        ),
        (
            r#"data: {"error":{"code":"billing_hard_limit_reached"}}"#,
            Payment,
        ),
        (
            r#"data: {"\u0065rror":{"code":"invalid_api_key"}}"#,
            Authentication,
        ),
        ("event: error\r\ndata: {\r\ndata: \"code\":429}", RateLimit),
        (
            r#"data: {"error":{"message":"429 invalid_api_key"}}"#,
            Unresolved,
        ),
        (r#"data: {"error":{"status":429,"code":402}}"#, Unresolved),
        ("event: error\ndata: {}", Unresolved),
        (r#"data: {"usage":{"cost":0.0001}}"#, Payment),
        (r#"data: {"usage":{"cost":{"total":1}}}"#, Payment),
        (r#"data: {"usage":{"cost":null}}"#, Unresolved),
    ] {
        let hold = Hold::default();
        let mut events = Events::default();
        for byte in format!("{frame}\r\n").as_bytes().chunks(1) {
            events.push(byte, &hold).unwrap();
        }
        assert_eq!(hold.get(), None);
        assert_eq!(events.push(b"\r", &hold), Err(Failure::Denied), "{frame}");
        assert_eq!(hold.get(), Some(expected), "{frame}");
    }
}

#[test]
fn malformed_or_ambiguous_data_never_supplies_a_reason() {
    for frame in [
        r#"data: {"error":null,"\u0065rror":{"status":429}}"#,
        r#"data: {"error":{"code":402,"code":401}}"#,
        r#"data: {"choices":[{"delta":{},"delta":{}}]}"#,
        r#"data: {"usage":{"cost":0,"cost":1}}"#,
        r#"data: {"error":429} {}"#,
        r#"data: {"error":429"#,
        "data: []",
        "data: null",
        "event: error\nevent: message\ndata: {}",
        "data: [DONE]\n\ndata: {}",
    ] {
        let hold = Hold::default();
        let result = Events::default().push(format!("{frame}\n\n").as_bytes(), &hold);
        assert_eq!(result, Err(Failure::Protocol), "{frame}");
        assert_eq!(hold.get(), None);
    }
}

#[test]
fn wide_events_keep_the_same_duplicate_and_size_fences() {
    let fields = |n: usize| {
        (0..n)
            .map(|i| format!(r#""k{i}":0"#))
            .collect::<Vec<_>>()
            .join(",")
    };
    let validate = |fields: &str| {
        Events::default().push(
            format!("data: {{{fields}}}\n\n").as_bytes(),
            &Hold::default(),
        )
    };
    assert_eq!(validate(&fields(256)), Ok(()));
    assert_eq!(validate(&fields(257)), Err(Failure::Protocol));
    for key in [r#"\u006b0"#, "k7", "k8", "k15"] {
        assert_eq!(
            validate(&format!(r#"{},"{key}":1"#, fields(16))),
            Err(Failure::Protocol)
        );
    }
}

#[test]
fn chunk_metadata_and_multibyte_events_can_split_anywhere() {
    let hold = Hold::default();
    let mut chunks = Chunks::default();
    let mut events = Events::default();
    let body = "\u{feff}: ping\r\n\r\nevent: message\rid: 3\rdata: {\rdata: \"choices\":[{\"delta\":{\"content\":\"안녕\"}}]}\r\rdata: [DONE]\n\n";
    for &byte in body.as_bytes() {
        for b in [b'1', b';', b'x', b'\r', b'\n', byte, b'\r', b'\n'] {
            assert!(!chunks.push(&[b], &mut events, &hold).unwrap());
        }
    }
    for &b in b"0\r\nX-End: true\r\n\r" {
        assert!(!chunks.push(&[b], &mut events, &hold).unwrap());
    }
    assert!(chunks.push(b"\n", &mut events, &hold).unwrap());
    assert!(events.complete());
    assert_eq!(hold.get(), None);
    for bad in ["\r\n", "G\r\n", "1\na\r\n", "1\r\nax", "0\r\n\r\nextra"] {
        let result = Chunks::default().push(bad.as_bytes(), &mut Events::default(), &hold);
        assert_eq!(result, Err(Failure::Protocol), "{bad:?}");
    }
}

async fn sockets() -> (TcpListener, TcpStream, TcpStream) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let worker = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (client, _) = listener.accept().await.unwrap();
    (listener, client, worker)
}

async fn accept_post(listener: &TcpListener, port: u16) -> TcpStream {
    let (mut peer, _) = listener.accept().await.unwrap();
    receive(&mut peer, "/v1/chat/completions", port)
        .await
        .unwrap();
    peer
}

#[tokio::test]
async fn streams_checked_events_but_stops_before_error_even_if_upstream_stalls() {
    let valid = "data: {\"choices\":[]}\n\n";
    let prefix = "data: {\"err";
    for headers in ["", "Content-Length: 4096\r\n", CHUNKED] {
        let (listener, mut client, mut worker) = sockets().await;
        let port = listener.local_addr().unwrap().port();
        let hold = Hold::default();
        let server = async {
            let mut peer = accept_post(&listener, port).await;
            let size = if headers == CHUNKED { "1000\r\n" } else { "" };
            let first = format!("{HEAD}{headers}\r\n{size}{valid}{prefix}");
            peer.write_all(first.as_bytes()).await.unwrap();
            // The first event has to reach the worker without waiting for
            // the next event, chunk boundary, [DONE] or EOF.
            let (mut out, head) = read_head(&mut worker, Failure::Protocol).await.unwrap();
            let buffered = out.len();
            out.resize(head + valid.len(), 0);
            worker.read_exact(&mut out[buffered..]).await.unwrap();
            assert_eq!(&out[head..], valid.as_bytes());
            peer.write_all(b"or\":{\"status\":429}}\n\n").await.unwrap();
            peer
        };
        let (result, _open) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(forward(&hold, &mut client, port, b"{}", |_| Ok(())), server)
        })
        .await
        .unwrap();
        assert_eq!(result, Err(Failure::Denied));
        assert_eq!(hold.get(), Some(ProviderHold::RateLimit));
        drop(client);
        assert_eq!(worker.read(&mut [0]).await.unwrap(), 0);
    }
}

#[tokio::test]
async fn hold_between_partial_socket_writes_blocks_the_remaining_body() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_send_buffer_size(4096).unwrap();
    let mut client = socket
        .connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (mut peer, _) = listener.accept().await.unwrap();
    let hold = Hold::default();
    let body = vec![b'x'; cataly_protocol::MAX_RELAY_BODY];
    let receive = async {
        let mut prefix = [0; 7];
        peer.read_exact(&mut prefix).await.unwrap();
        assert_eq!(&prefix, b"headerx");
        hold.block(ProviderHold::Payment);
        let mut tail = Vec::new();
        peer.read_to_end(&mut tail).await.unwrap();
        assert!(tail.len() + 1 < body.len() && tail.iter().all(|b| *b == b'x'));
    };
    let transmit = async {
        assert_eq!(
            hold.begin(&client, b"header", &body).await,
            Err(Failure::Denied)
        );
        client.shutdown().await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(transmit, receive)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cancelling_an_open_post_closes_the_socket_without_inferring_provider_failure() {
    let (listener, mut client, _worker) = sockets().await;
    let port = listener.local_addr().unwrap().port();
    let hold = Hold::default();
    let mut upstream = tokio::select! {
        peer = accept_post(&listener, port) => peer,
        result = forward(&hold, &mut client, port, b"{}", |_| Ok(())) => {
            panic!("unexpected completion: {result:?}")
        }
    };
    assert_eq!(upstream.read(&mut [0]).await.unwrap(), 0);
    assert_eq!(hold.get(), None);
}

#[tokio::test]
async fn clean_end_requires_both_http_completion_and_done() {
    let data = concat!(
        ": {\"error\":429}\n\n",
        r#"data: {"choices":[{"delta":{"content":"data: {\"error\":429}","error":{"code":402},"usage":{"cost":1}}}],"usage":null}"#,
        "\n\ndata: {\"choices\":[],\"usage\":{\"cost\":0,\"total_tokens\":3}}\n\ndata: [DONE]\n\n"
    );
    let size = data.len();
    for (response, success) in [
        (format!("{HEAD}\r\n{data}"), true),
        (format!("{HEAD}Content-Length: {size}\r\n\r\n{data}"), true),
        (
            format!("{HEAD}{CHUNKED}\r\n{size:x}\r\n{data}\r\n0\r\n\r\n"),
            true,
        ),
        (String::new(), false),
        (format!("{HEAD}\r\ndata: {{}}\n\n"), false),
        (format!("{HEAD}\r\ndata: [DONE]\n"), false),
        (format!("{HEAD}Content-Length: 4096\r\n\r\n{data}"), false),
        (format!("{HEAD}{CHUNKED}\r\n{size:x}\r\n{data}\r\n"), false),
    ] {
        let (listener, mut client, mut worker) = sockets().await;
        let port = listener.local_addr().unwrap().port();
        let hold = Hold::default();
        let server = async {
            let mut peer = accept_post(&listener, port).await;
            peer.write_all(response.as_bytes()).await.unwrap();
            peer.shutdown().await.unwrap();
        };
        let (result, ()) =
            tokio::join!(forward(&hold, &mut client, port, b"{}", |_| Ok(())), server);
        if success {
            assert_eq!(result, Ok(()));
            assert_eq!(hold.get(), None);
            let (mut out, head) = read_head(&mut worker, Failure::Protocol).await.unwrap();
            worker.read_to_end(&mut out).await.unwrap();
            assert_eq!(&out[head..], data.as_bytes());
        } else {
            assert_eq!(result, Err(Failure::Denied));
            assert_eq!(hold.get(), Some(ProviderHold::Unresolved));
        }
    }
}
