use super::{Fault, MAX_JOBS, Reply, Request, SessionInfo, SessionPhase, call, respond};
use SessionPhase::*;
use std::io::{self, ErrorKind};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;

const ID: &str = "12ab5678-1234-4000-8123-000000000001";
const OTHER: &str = "12ab5678-1234-4000-8123-000000000002";
const BAD_ID: &str = "12ab5678_1234-4000-8123-000000000001";

fn exchange(request: Request, reply: Reply) -> io::Result<Reply> {
    let (mut client, mut server) = UnixStream::pair().unwrap();
    respond(&mut server, 7, reply).unwrap();
    server.shutdown(Shutdown::Write).unwrap();
    call(&mut client, 7, request)
}

fn rejects(request: Request, reply: Reply) {
    assert_eq!(
        exchange(request, reply).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
}

fn clean(phase: SessionPhase, revision: u64) -> SessionInfo {
    SessionInfo {
        id: ID.into(),
        phase,
        revision,
        cause: None,
        cleanup_failed: false,
    }
}

fn lost(revision: u64, cause: Fault, cleanup_failed: bool) -> SessionInfo {
    SessionInfo {
        cause: Some(cause),
        cleanup_failed,
        ..clean(Lost, revision)
    }
}

fn refresh() -> Request {
    Request::RefreshSession { id: ID.into() }
}

fn close() -> Request {
    Request::CloseSession { id: ID.into() }
}

fn acknowledged(id: &str) -> Reply {
    Reply::Acknowledged { id: id.into() }
}

fn accepts_session(request: Request, info: SessionInfo) {
    let (phase, revision, cause, cleanup_failed) =
        (info.phase, info.revision, info.cause, info.cleanup_failed);
    assert!(matches!(
        exchange(request, Reply::Session(info)).unwrap(),
        Reply::Session(row) if row.id == ID && row.phase == phase && row.revision == revision
            && row.cause == cause && row.cleanup_failed == cleanup_failed
    ));
}

#[test]
fn open_and_refresh_return_the_dispatch_snapshot_not_a_later_phase() {
    accepts_session(Request::OpenSession, clean(Opening, 0));
    accepts_session(refresh(), clean(Checking, 1));
    accepts_session(refresh(), clean(Checking, u64::MAX));
    for row in [
        clean(Ready, 1),
        clean(Checking, 1),
        lost(0, Fault::Exited, false),
        clean(Opening, 1),
        SessionInfo {
            id: BAD_ID.into(),
            ..clean(Opening, 0)
        },
    ] {
        rejects(Request::OpenSession, Reply::Session(row));
    }
    for row in [
        clean(Opening, 0),
        clean(Ready, 1),
        clean(Closed, 1),
        clean(Checking, 0),
        SessionInfo {
            id: OTHER.into(),
            ..clean(Checking, 1)
        },
    ] {
        rejects(refresh(), Reply::Session(row));
    }
    rejects(
        Request::OpenSession,
        Reply::Sessions(vec![clean(Opening, 0)]),
    );
}

#[test]
fn close_can_interrupt_startup_and_replay_terminal_outcomes() {
    for cause in [Fault::MemoryUnknown, Fault::MemoryPressure] {
        accepts_session(close(), lost(0, cause, false));
        rejects(close(), Reply::Session(lost(1, cause, false)));
        rejects(close(), Reply::Session(lost(0, cause, true)));
    }
    for revision in [0, 3] {
        accepts_session(close(), clean(Closing, revision));
        accepts_session(close(), clean(Closed, revision));
        accepts_session(close(), lost(revision, Fault::Exited, false));
        accepts_session(close(), lost(revision, Fault::Storage, true));
        accepts_session(close(), lost(revision, Fault::Cleanup, true));
    }
    for row in [
        clean(Opening, 0),
        clean(Ready, 1),
        clean(Checking, 1),
        clean(Lost, 0),
        SessionInfo {
            id: OTHER.into(),
            ..clean(Closed, 1)
        },
    ] {
        rejects(close(), Reply::Session(row));
    }
}

#[test]
fn acknowledge_requires_the_same_terminal_id_and_confirmed_cleanup() {
    for seen in [clean(Closed, 0), lost(3, Fault::Storage, false)] {
        assert!(matches!(
            exchange(Request::AcknowledgeSession(seen), acknowledged(ID)).unwrap(),
            Reply::Acknowledged { id } if id == ID
        ));
    }
    for seen in [
        clean(Ready, 1),
        clean(Closing, 0),
        clean(Lost, 1),
        lost(1, Fault::Storage, true),
        lost(1, Fault::Cleanup, false),
    ] {
        rejects(Request::AcknowledgeSession(seen), acknowledged(ID));
    }
    rejects(
        Request::AcknowledgeSession(clean(Closed, 1)),
        acknowledged(OTHER),
    );
    rejects(
        Request::AcknowledgeSession(SessionInfo {
            id: BAD_ID.into(),
            ..clean(Closed, 1)
        }),
        acknowledged(BAD_ID),
    );
    assert!(matches!(
        exchange(
            Request::AcknowledgeSession(clean(Ready, 1)),
            Reply::Error(Fault::Busy)
        ),
        Ok(Reply::Error(Fault::Busy))
    ));
}

fn rows(count: usize) -> Vec<SessionInfo> {
    (0..count)
        .rev()
        .map(|i| SessionInfo {
            id: format!("12ab5678-1234-4000-8123-{i:012x}"),
            ..clean(Ready, 1)
        })
        .collect()
}

#[test]
fn session_lists_preserve_order_and_reject_excess_duplicate_or_impossible_rows() {
    let lists: [fn() -> Request; 2] = [|| Request::Sessions, || Request::WatchSessions];
    for list in lists {
        let Reply::Sessions(items) = exchange(list(), Reply::Sessions(rows(MAX_JOBS))).unwrap()
        else {
            panic!("expected session list");
        };
        assert_eq!(items, rows(MAX_JOBS));
        rejects(list(), Reply::Sessions(rows(MAX_JOBS + 1)));
        let mut duplicate = rows(3);
        duplicate[2].id = duplicate[0].id.clone();
        duplicate[2].phase = Closed;
        rejects(list(), Reply::Sessions(duplicate));

        for row in [
            SessionInfo {
                id: BAD_ID.into(),
                ..clean(Opening, 0)
            },
            SessionInfo {
                id: "short".into(),
                ..clean(Opening, 0)
            },
            clean(Opening, 1),
            clean(Ready, 0),
            clean(Checking, 0),
            SessionInfo {
                cause: Some(Fault::Protocol),
                ..clean(Ready, 1)
            },
            SessionInfo {
                cleanup_failed: true,
                ..clean(Closing, 0)
            },
            SessionInfo {
                cause: Some(Fault::Storage),
                ..clean(Closed, 1)
            },
            clean(Lost, 0),
            SessionInfo {
                cleanup_failed: true,
                ..clean(Lost, 1)
            },
            lost(1, Fault::Cleanup, false),
            lost(1, Fault::Capacity, false),
        ] {
            let mut items = rows(1);
            items.push(row);
            rejects(list(), Reply::Sessions(items));
        }
    }
}

#[test]
fn session_operations_are_not_window_operations() {
    for (request, reply) in [
        (Request::OpenSession, Reply::Session(clean(Opening, 0))),
        (Request::Sessions, Reply::Sessions(Vec::new())),
        (Request::WatchSessions, Reply::Sessions(Vec::new())),
        (refresh(), Reply::Session(clean(Checking, 1))),
        (close(), Reply::Session(clean(Closed, 0))),
        (
            Request::AcknowledgeSession(clean(Closed, 0)),
            acknowledged(ID),
        ),
    ] {
        rejects(
            Request::InWindow {
                window: 1,
                request: Box::new(request),
            },
            reply,
        );
    }
}
