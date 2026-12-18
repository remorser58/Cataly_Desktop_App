use super::*;

fn frame(id: u64, body: impl Serialize) -> Vec<u8> {
    let mut bytes = Vec::new();
    send(&mut bytes, id, body, OPENING_LIMIT).unwrap();
    bytes
}

#[test]
fn rejects_invalid_discovery_and_closes() {
    let files = Capabilities::new(HostRole::Files, false, false).unwrap();
    let workspace = Capabilities::new(HostRole::Workspace, false, false).unwrap();
    let elevated = frame(0, workspace);
    let mut old = frame(0, files);
    assert_eq!(&old[4..16], br#"{"version":2"#);
    old[15] = b'1';
    let mut future = old.clone();
    future[15] = b'3';
    let oversized = u32::MAX.to_be_bytes();

    for response in [&elevated[..], &old, &future, &oversized] {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(response).unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        let mut conn = Connection::new(socket, HostRole::Files, Duration::from_secs(2));

        let error = conn.call(Request::Check).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            conn.call(Request::Check).unwrap_err().kind(),
            io::ErrorKind::NotConnected,
        );

        peer.set_nonblocking(true).unwrap();
        assert!(matches!(
            recv::<Opening>(&mut peer, 0, OPENING_LIMIT).unwrap(),
            Opening::Connect(HostRole::Files)
        ));
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn unavailable_roles_do_not_exchange_openings_or_resume() {
    let role = HostRole::Local;
    let mut opening = io::Cursor::new(frame(0, Opening::Connect(role)));
    assert_eq!(
        accept(&mut opening, role, true, false).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    assert_eq!(opening.position(), 0);

    let (socket, mut peer) = UnixStream::pair().unwrap();
    let budget = Duration::from_secs(2);
    let mut conn = Connection::new(socket, role, budget);
    assert_eq!(
        conn.call(Request::Check).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    assert_eq!(
        conn.negotiate().unwrap_err().kind(),
        ErrorKind::NotConnected
    );

    let (socket, mut peer) = UnixStream::pair().unwrap();
    assert!(matches!(
        Connection::resume(socket, budget), Err(e) if e.kind() == ErrorKind::Unsupported
    ));
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn lost_inherited_channels_stop_the_first_business_request() {
    for role in [HostRole::Workspace, HostRole::Local] {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let local = role == HostRole::Local;
        let caps = Capabilities::new(role, local, false).unwrap();
        send(&mut peer, 0, caps, OPENING_LIMIT).unwrap();
        let mut conn =
            Connection::new(socket, role, Duration::from_secs(2)).with_channels(true, local);
        assert_eq!(
            conn.call(Request::Open {
                path: "/private".into()
            })
            .unwrap_err()
            .kind(),
            ErrorKind::InvalidData
        );
        let _: Opening = recv(&mut peer, 0, OPENING_LIMIT).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
}

const CHECK_1: &[u8] = b"\0\0\0\x23{\"version\":2,\"id\":1,\"body\":\"Check\"}";

fn files_peer(replies: &[&[u8]]) -> (Connection, UnixStream) {
    let (socket, mut peer) = UnixStream::pair().unwrap();
    let files = Capabilities::new(HostRole::Files, false, false).unwrap();
    send(&mut peer, 0, files, OPENING_LIMIT).unwrap();
    for reply in replies {
        peer.write_all(reply).unwrap();
    }
    peer.shutdown(Shutdown::Write).unwrap();
    let conn = Connection::new(socket, HostRole::Files, Duration::from_secs(2));
    (conn, peer)
}

/// The opening, then every business byte the connection wrote until it closed.
fn written(conn: Connection, mut peer: UnixStream) -> Vec<u8> {
    drop(conn);
    assert!(matches!(
        recv::<Opening>(&mut peer, 0, OPENING_LIMIT).unwrap(),
        Opening::Connect(HostRole::Files)
    ));
    let mut requests = Vec::new();
    peer.read_to_end(&mut requests).unwrap();
    requests
}

fn oversized() -> Request {
    Request::Open {
        path: "x".repeat(crate::MAX_REQUEST),
    }
}

#[test]
fn oversized_requests_write_nothing_and_keep_the_next_id() {
    const CHECK_2: &[u8] = b"\0\0\0\x23{\"version\":2,\"id\":2,\"body\":\"Check\"}";
    let (mut conn, peer) = files_peer(&[&frame(1, Reply::Checked), &frame(2, Reply::Checked)]);

    // First request: discovery runs, the business frame does not.
    assert!(matches!(
        conn.call(oversized()),
        Ok(Reply::Error(Fault::TooLarge))
    ));
    assert!(matches!(conn.call(Request::Check), Ok(Reply::Checked)));
    // After a baseline exchange: nested in a window, and only a sixth of the
    // limit until JSON escaping inflates each control character sixfold.
    let raw = crate::MAX_REQUEST / 6 + 1;
    let escaped = Request::InWindow {
        window: 1,
        request: Box::new(Request::Open {
            path: "\u{1}".repeat(raw),
        }),
    };
    assert!(matches!(
        conn.call(escaped),
        Ok(Reply::Error(Fault::TooLarge))
    ));
    assert!(matches!(conn.call(Request::Check), Ok(Reply::Checked)));

    assert_eq!(written(conn, peer), [CHECK_1, CHECK_2].concat());
}

#[test]
fn the_limit_counts_escaped_frame_bytes_exactly() {
    let open = |plain: usize, quotes: usize| Request::Open {
        path: "x".repeat(plain) + &"\"".repeat(quotes),
    };
    let overhead = crate::encode(1, open(0, 0), usize::MAX)
        .unwrap()
        .unwrap()
        .len()
        - 4;
    let room = crate::MAX_REQUEST - overhead;
    let (plain, quotes) = (room % 2, room / 2);
    let fits = open(plain, quotes);
    let legacy = [
        &(crate::MAX_REQUEST as u32).to_be_bytes()[..],
        &serde_json::to_vec(&crate::Frame {
            version: 2,
            id: 1,
            body: &fits,
        })
        .unwrap(),
    ]
    .concat();

    // The direct call leaves its explicit ID unused and the stream untouched.
    let mut direct = io::Cursor::new(Vec::new());
    assert_eq!(
        crate::call(&mut direct, 1, open(plain, quotes + 1))
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert!(direct.get_ref().is_empty());

    let (mut conn, peer) = files_peer(&[&frame(1, Reply::Error(Fault::Denied))]);
    assert!(matches!(
        conn.call(open(plain, quotes + 1)),
        Ok(Reply::Error(Fault::TooLarge))
    ));
    assert!(matches!(conn.call(fits), Ok(Reply::Error(Fault::Denied))));
    assert_eq!(written(conn, peer), legacy);
}

#[test]
fn reply_errors_after_a_local_too_large_stay_terminal() {
    let checked = frame(1, Reply::Checked);
    let truncated = &checked[..checked.len() - 1];
    let foreign = frame(2, Reply::Checked);
    let oversized_reply = u32::MAX.to_be_bytes();
    let malformed = b"\0\0\0\x02{}";

    for reply in [truncated, &foreign, &oversized_reply, malformed] {
        let (mut conn, peer) = files_peer(&[reply]);
        assert!(matches!(
            conn.call(oversized()),
            Ok(Reply::Error(Fault::TooLarge))
        ));
        assert_eq!(
            conn.call(Request::Check).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        // A closed stream never answers locally, oversized or not.
        for request in [oversized(), Request::Check] {
            assert_eq!(
                conn.call(request).unwrap_err().kind(),
                ErrorKind::NotConnected
            );
        }
        assert_eq!(written(conn, peer), CHECK_1);
    }
}

#[test]
fn legacy_v2_check_with_cached_discovery_and_truncated_reply() {
    const CHECK: &[u8] = CHECK_1;
    const CHECKED: &[u8] = b"\0\0\0\x25{\"version\":2,\"id\":1,\"body\":\"Checked\"}";
    const NEXT_CHECK: &[u8] = b"\0\0\0\x23{\"version\":2,\"id\":2,\"body\":\"Check\"}";

    let (socket, mut peer) = UnixStream::pair().unwrap();
    let files = Capabilities::new(HostRole::Files, false, false).unwrap();
    send(&mut peer, 0, files, OPENING_LIMIT).unwrap();
    assert_eq!(frame(1, Reply::Checked), CHECKED);
    peer.write_all(CHECKED).unwrap();
    let truncated = frame(2, Reply::Checked);
    peer.write_all(&truncated[..truncated.len() - 1]).unwrap();
    peer.shutdown(Shutdown::Write).unwrap();

    let mut conn = Connection::new(socket, HostRole::Files, Duration::from_secs(2));
    conn.negotiate().unwrap();
    conn.negotiate().unwrap();
    assert!(matches!(conn.call(Request::Check), Ok(Reply::Checked)));
    assert!(conn.call(Request::Check).is_err());
    drop(conn);

    assert!(matches!(
        recv::<Opening>(&mut peer, 0, OPENING_LIMIT).unwrap(),
        Opening::Connect(HostRole::Files)
    ));
    let mut requests = Vec::new();
    peer.read_to_end(&mut requests).unwrap();
    assert_eq!(requests, [CHECK, NEXT_CHECK].concat());
}
