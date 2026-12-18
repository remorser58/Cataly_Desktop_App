#![cfg(target_os = "linux")]

use cataly_protocol::{Fault, Reply, Request, SessionInfo, SessionPhase, TURN_LIMIT, call};
use serde_json::json;
use std::fs;
use std::net::Shutdown;
use std::os::{
    fd::OwnedFd,
    unix::{fs::PermissionsExt, net::UnixStream},
};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const LIMIT: Duration = Duration::from_secs(3);
const PEER: &str = r##"#!/bin/sh
dir=${0%/*}
while [ "$#" -gt 0 ]; do
    case "$1" in --session-id) shift; sid=$1; break ;; esac
    shift
done
[ -n "$sid" ] || exit 2
IFS= read -r mode < "$dir/mode" || exit 2
printf '%s\n' "$$" > "$dir/$sid.pid" || exit 2
printf '%s\n' '@READY@'
next=probe
while IFS= read -r line; do
    case "$line" in *'"type":"get_state"'*) ;; *) exit 2 ;; esac
    rid=${line#*'"id":"'}
    rid=${rid%%\"*}
    reply_sid=$sid
    case "$next:$rid" in
        probe:probe)
            next=state
            if [ "$mode" = park ]; then
                : > "$dir/$sid.parked" || exit 2
                continue
            fi
            ;;
        state:state-[0-9]*)
            case "$mode" in
                ok) ;;
                stall) continue ;;
                repeated) rid=probe ;;
                wrong) rid=wrong-$rid ;;
                storage) printf '%s\n' '{"type":"notice","source":"session-persistence","level":"error"}'; exit 1 ;;
                *) reply_sid=$mode ;;
            esac ;;
        *) exit 2 ;;
    esac
    printf '{"type":"response","command":"get_state","success":true,"id":"%s","data":{"sessionId":"%s","isSettled":true,"isCompacting":false,"isStreaming":false,"hasPendingAsyncWork":false,"queuedMessageCount":0,"messageCount":0,"model":{"provider":"cataly-local","id":"offline"}}}\n' "$rid" "$reply_sid"
done
"##;

struct Host {
    dir: TempDir,
    socket: UnixStream,
    child: Child,
    next_id: u64,
}

impl Host {
    fn new() -> Self {
        Self::start(Stdio::null())
    }

    fn watching() -> (Self, UnixStream) {
        let (reader, writer) = UnixStream::pair().unwrap();
        reader.set_read_timeout(Some(LIMIT)).unwrap();
        (Self::start(Stdio::from(OwnedFd::from(writer))), reader)
    }

    fn start(stdout: Stdio) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let peer = fs::canonicalize(dir.path()).unwrap().join("omp");
        let ready = json!({"type":"ready","protocolVersion":1,"maxFrameBytes":1048576});
        fs::write(&peer, PEER.replace("@READY@", &ready.to_string())).unwrap();
        fs::set_permissions(&peer, fs::Permissions::from_mode(0o700)).unwrap();
        let (socket, inherited) = UnixStream::pair().unwrap();
        socket.set_read_timeout(Some(LIMIT)).unwrap();
        socket.set_write_timeout(Some(LIMIT)).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_cataly-host"))
            .env_clear()
            .arg("sessions")
            .arg(peer)
            .stdin(Stdio::from(OwnedFd::from(inherited)))
            .stdout(stdout)
            .spawn()
            .unwrap();
        Self {
            dir,
            socket,
            child,
            next_id: 1,
        }
    }

    fn request(&mut self, request: Request) -> Reply {
        let id = self.next_id;
        self.next_id += 1;
        call(&mut self.socket, id, request).unwrap()
    }

    fn wait(&mut self, id: &str, phase: SessionPhase) -> SessionInfo {
        let deadline = Instant::now() + LIMIT;
        loop {
            assert!(Instant::now() < deadline, "{id} never reached {phase:?}");
            let Reply::Sessions(all) = self.request(Request::Sessions) else {
                panic!("expected sessions")
            };
            let info = all.into_iter().find(|s| s.id == id).unwrap();
            if info.phase == phase {
                return info;
            }
            assert!(
                !matches!(info.phase, SessionPhase::Lost | SessionPhase::Closed),
                "{info:?}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn set_mode(&self, mode: &str) {
        fs::write(self.dir.path().join("mode"), format!("{mode}\n")).unwrap();
    }

    fn begin_open(&mut self) -> String {
        let info = session(self.request(Request::OpenSession));
        assert_eq!((info.phase, info.revision), (SessionPhase::Opening, 0));
        let parts: Vec<_> = info.id.split('-').map(str::len).collect();
        assert_eq!(parts, [8, 4, 4, 4, 12]);
        assert!(info.id.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit()));
        info.id
    }

    fn open(&mut self, mode: &str) -> String {
        self.set_mode(mode);
        let id = self.begin_open();
        assert_eq!(self.wait(&id, SessionPhase::Ready).revision, 1);
        id
    }

    fn refresh(&mut self, id: &str) -> Reply {
        self.request(Request::RefreshSession { id: id.into() })
    }

    fn close(&mut self, id: &str) -> Reply {
        self.request(Request::CloseSession { id: id.into() })
    }

    fn assert_memory_starting(&mut self, expected: usize) {
        let reply = self.request(Request::Memory);
        assert!(
            matches!(
                reply,
                Reply::Memory { starting, watching: false, .. } if starting as usize == expected
            ),
            "expected {expected} starting sessions and no memory watch, got {reply:?}"
        );
    }

    fn acknowledge(&mut self, seen: SessionInfo) {
        assert!(matches!(
            self.request(Request::AcknowledgeSession(seen)),
            Reply::Acknowledged { .. }
        ));
    }

    fn finish(&mut self) {
        self.socket.shutdown(Shutdown::Write).unwrap();
        let deadline = Instant::now() + LIMIT;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                panic!("host did not exit after IPC EOF");
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        assert!(status.success());
        for entry in fs::read_dir(self.dir.path()).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "pid") {
                assert_reaped(&path);
            }
        }
    }
}

fn session(reply: Reply) -> SessionInfo {
    let Reply::Session(info) = reply else {
        panic!("expected session, got {reply:?}")
    };
    info
}

fn assert_reaped(pid_file: &Path) {
    let pid: u32 = fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        !Path::new(&format!("/proc/{pid}")).try_exists().unwrap(),
        "worker {pid} survived"
    );
}

#[test]
fn explicit_capacity_keeps_a_stalled_peer_out_of_the_control_path() {
    let mut host = Host::new();
    let max = cataly_protocol::MAX_JOBS as u32;
    for jobs in [0, max + 1] {
        assert!(matches!(
            host.request(Request::SetCapacity { jobs }),
            Reply::Error(Fault::Capacity)
        ));
    }
    assert!(
        matches!(host.request(Request::SetCapacity{jobs:max}),Reply::Capacity{jobs} if jobs==max)
    );
    let stalled = host.open("stall");
    assert_eq!(
        session(host.refresh(&stalled)).phase,
        SessionPhase::Checking
    );
    let mut ids = Vec::new();
    for _ in 1..max {
        ids.push(host.open("ok"));
    }
    assert!(matches!(
        host.request(Request::SetCapacity { jobs: 1 }),
        Reply::Error(Fault::Busy)
    ));
    assert!(matches!(
        host.request(Request::OpenSession),
        Reply::Error(Fault::Capacity)
    ));
    for id in &ids {
        assert_eq!(session(host.refresh(id)).phase, SessionPhase::Checking);
    }
    for id in &ids {
        assert_eq!(host.wait(id, SessionPhase::Ready).revision, 2);
    }
    host.close(&stalled);
    host.finish();
}

#[test]
fn startup_cap_cancels_queued_sessions_without_launching_and_releases_the_next() {
    use SessionPhase::*;
    let mut host = Host::new();
    let limit = (TURN_LIMIT + 1) as u32;
    assert!(matches!(
        host.request(Request::SetCapacity { jobs: limit }),
        Reply::Capacity { jobs } if jobs == limit
    ));

    host.set_mode("park");
    let opening: Vec<_> = (0..TURN_LIMIT).map(|_| host.begin_open()).collect();
    let deadline = Instant::now() + LIMIT;
    for id in &opening {
        // Written after the initial get_state is received, but before any reply.
        let parked = host.dir.path().join(format!("{id}.parked"));
        while !parked.try_exists().unwrap() {
            assert!(Instant::now() < deadline, "worker {id} did not park");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    let cancelled = host.begin_open();
    host.assert_memory_starting(TURN_LIMIT + 1);
    let cancelled_pid = host.dir.path().join(format!("{cancelled}.pid"));
    assert!(matches!(
        session(host.close(&cancelled)).phase,
        Closing | Closed
    ));
    let closed = host.wait(&cancelled, Closed);
    assert_eq!(
        (closed.revision, closed.cause, closed.cleanup_failed),
        (0, None, false)
    );
    assert!(
        !cancelled_pid.try_exists().unwrap(),
        "queued worker {cancelled} executed before close completed"
    );
    for id in &opening {
        assert_eq!(host.wait(id, Opening).revision, 0);
    }
    host.assert_memory_starting(TURN_LIMIT);
    host.acknowledge(closed);
    assert!(matches!(
        host.close(&cancelled),
        Reply::Error(Fault::UnknownSession)
    ));

    // The replacement was admitted while all startup slots were still held.
    // Closing one parked worker lets that queued request finish its handshake.
    host.set_mode("ok");
    let next = host.begin_open();
    assert!(matches!(
        host.request(Request::Sessions),
        Reply::Sessions(rows) if rows.len() == TURN_LIMIT + 1
            && rows.iter().all(|row| row.phase == Opening && row.revision == 0)
            && rows.iter().any(|row| row.id == next)
    ));
    let released = &opening[0];
    assert!(matches!(
        session(host.close(released)).phase,
        Closing | Closed
    ));
    assert_eq!(host.wait(released, Closed).revision, 0);
    assert_eq!(host.wait(&next, Ready).revision, 1);
    for id in &opening[1..] {
        assert_eq!(host.wait(id, Opening).revision, 0);
        session(host.close(id));
    }
    for id in &opening[1..] {
        assert_eq!(host.wait(id, Closed).revision, 0);
    }
    host.assert_memory_starting(0);
    host.finish();
    assert!(
        !cancelled_pid.try_exists().unwrap(),
        "cancelled worker {cancelled} executed after close"
    );
}

#[test]
fn refresh_rejects_wrong_request_and_retired_session_ids() {
    use SessionPhase::*;
    let mut host = Host::new();
    for request in [
        Request::Check,
        Request::PrepareCancel,
        Request::Open { path: "/".into() },
    ] {
        assert!(matches!(host.request(request), Reply::Error(Fault::Denied)));
    }
    let healthy = host.open("ok");
    let repeated = host.open("repeated");
    assert_eq!(session(host.refresh(&repeated)).phase, Checking);
    assert_eq!(host.wait(&repeated, Lost).revision, 1);
    let wrong = host.open("wrong");
    assert_ne!(healthy, wrong);
    assert_eq!(session(host.refresh(&wrong)).phase, Checking);
    let seen = host.wait(&wrong, Lost);
    assert_eq!(session(host.close(&wrong)), seen);
    host.acknowledge(seen);
    let stale = host.open(&wrong);
    assert_ne!(stale, wrong);
    assert!(matches!(
        host.close(&wrong),
        Reply::Error(Fault::UnknownSession)
    ));
    assert!(matches!(
        host.refresh(&wrong),
        Reply::Error(Fault::UnknownSession)
    ));
    assert_eq!(session(host.refresh(&stale)).phase, Checking);
    host.wait(&stale, Lost);
    assert_eq!(host.wait(&healthy, Ready).revision, 1);
    assert_eq!(session(host.refresh(&healthy)).phase, Checking);
    assert_eq!(host.wait(&healthy, Ready).revision, 2);
    assert_eq!(session(host.refresh(&healthy)).revision, 2);
    assert_eq!(host.wait(&healthy, Ready).revision, 3);
    host.finish();
}

#[test]
fn close_reaps_stalled_worker_and_eof_retires_remaining_sessions() {
    use SessionPhase::*;
    let mut host = Host::new();
    let stalled = host.open("stall");
    for _ in 0..3 {
        host.open("ok");
    }
    assert!(matches!(
        host.request(Request::OpenSession),
        Reply::Error(Fault::Capacity)
    ));
    assert_eq!(session(host.refresh(&stalled)).phase, Checking);
    assert!(matches!(host.refresh(&stalled), Reply::Error(Fault::Busy)));
    assert_eq!(session(host.close(&stalled)).phase, Closing);
    let closed = host.wait(&stalled, Closed);
    assert_eq!((closed.cause, closed.cleanup_failed), (None, false));
    assert_reaped(&host.dir.path().join(format!("{stalled}.pid")));
    assert!(matches!(
        host.request(Request::OpenSession),
        Reply::Error(Fault::Capacity)
    ));
    assert_eq!(session(host.close(&stalled)), closed);
    host.acknowledge(closed);
    let replacement = host.open("stall");
    assert_ne!(replacement, stalled);
    assert_eq!(session(host.refresh(&replacement)).phase, Checking);
    host.finish();
}

#[test]
fn watch_sessions_coalesces_changes_and_returns_current_snapshot() {
    use std::io::Read;

    let (mut host, mut hints) = Host::watching();
    assert!(matches!(
        host.request(Request::Sessions),
        Reply::Sessions(_)
    ));
    let ready_id = host.open("ok");
    let mut marker = [0];
    hints.set_nonblocking(true).unwrap();
    assert_eq!(
        hints.read(&mut marker).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    hints.set_nonblocking(false).unwrap();

    assert!(matches!(
        host.request(Request::WatchSessions),
        Reply::Sessions(sessions) if sessions.len() == 1 && sessions[0].id == ready_id
    ));
    let lost_id = host.open("wrong");
    let _ = host.refresh(&lost_id);
    let lost = host.wait(&lost_id, SessionPhase::Lost);
    let _ = host.close(&ready_id);
    let closed = host.wait(&ready_id, SessionPhase::Closed);
    host.acknowledge(closed);

    cataly_protocol::read_session_change(&mut hints).unwrap();
    hints.set_nonblocking(true).unwrap();
    assert_eq!(
        hints.read(&mut marker).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    hints.set_nonblocking(false).unwrap();

    let Reply::Sessions(sessions) = host.request(Request::WatchSessions) else {
        panic!("expected a session snapshot");
    };
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, lost_id);
    assert_eq!(sessions[0].phase, SessionPhase::Lost);
    assert_eq!(sessions[0].revision, lost.revision);

    host.acknowledge(lost);
    cataly_protocol::read_session_change(&mut hints).unwrap();
    host.finish();
}

#[test]
fn worker_exit_alone_wakes_the_listener_after_cleanup() {
    use rustix::process::{Pid, Signal, kill_process};

    let (mut host, mut hints) = Host::watching();
    let id = host.open("ok");
    let pid_file = host.dir.path().join(format!("{id}.pid"));
    let raw = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        matches!(host.request(Request::WatchSessions), Reply::Sessions(rows)
        if rows[0].phase == SessionPhase::Ready)
    );
    kill_process(Pid::from_raw(raw).unwrap(), Signal::KILL).unwrap();

    // A late hint for Ready may overlap the first arm. Only re-query after
    // a hint, never poll the list to collect the exited child.
    let deadline = Instant::now() + LIMIT;
    loop {
        assert!(Instant::now() < deadline);
        cataly_protocol::read_session_change(&mut hints).unwrap();
        let Reply::Sessions(rows) = host.request(Request::WatchSessions) else {
            panic!()
        };
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].revision, 1);
        if rows[0].phase == SessionPhase::Lost {
            break;
        }
        assert_eq!(rows[0].phase, SessionPhase::Ready);
    }
    assert_reaped(&pid_file);
    host.finish();
}

#[test]
fn new_worker_after_full_idle_keeps_the_old_terminal_evidence_and_wakes_the_client() {
    use cataly_protocol::read_session_change;

    let (mut host, mut hints) = Host::watching();
    let first = host.open("ok");
    host.close(&first);
    let prior = host.wait(&first, SessionPhase::Closed);
    assert!(
        matches!(host.request(Request::WatchSessions), Reply::Sessions(rows)
        if rows.as_slice() == std::slice::from_ref(&prior))
    );
    let second = host.open("ok");
    assert_ne!(first, second);
    read_session_change(&mut hints).unwrap();
    let Reply::Sessions(rows) = host.request(Request::Sessions) else {
        panic!("missing sessions after idle restart");
    };
    assert_eq!(rows[0], prior);
    assert_eq!(rows[1].id, second);
    assert_eq!(rows[1].phase, SessionPhase::Ready);
    host.acknowledge(prior);
    host.close(&second);
    let closed = host.wait(&second, SessionPhase::Closed);
    host.acknowledge(closed);
    host.finish();
}

#[test]
fn persistence_error_survives_exit_and_close() {
    let mut host = Host::new();
    let id = host.open("storage");
    assert_eq!(session(host.refresh(&id)).phase, SessionPhase::Checking);
    let seen = host.wait(&id, SessionPhase::Lost);
    assert_eq!(seen.cause, Some(Fault::Storage));
    assert!(!seen.cleanup_failed);
    assert_eq!(session(host.close(&id)), seen);
    host.acknowledge(seen);
    host.finish();
}

#[test]
fn acknowledge_session_requires_exact_terminal_snapshot() {
    let mut host = Host::new();
    let id = host.open("wrong");
    let ready = host.wait(&id, SessionPhase::Ready);
    assert!(matches!(
        host.request(Request::AcknowledgeSession(ready)),
        Reply::Error(Fault::Busy)
    ));

    let _ = host.refresh(&id);
    let lost = host.wait(&id, SessionPhase::Lost);
    assert_eq!(session(host.close(&id)), lost);
    let duplicate = host.wait(&id, SessionPhase::Lost);
    assert_eq!(lost, duplicate);
    assert_eq!(lost.cause, Some(Fault::Protocol));
    assert!(!lost.cleanup_failed);

    let snapshot = |phase, revision, cause| SessionInfo {
        id: id.clone(),
        phase,
        revision,
        cause,
        cleanup_failed: lost.cleanup_failed,
    };
    for invalid in [
        snapshot(SessionPhase::Ready, lost.revision, Some(Fault::Protocol)),
        snapshot(SessionPhase::Lost, lost.revision + 1, Some(Fault::Protocol)),
        snapshot(SessionPhase::Lost, lost.revision, None),
        SessionInfo {
            cleanup_failed: true,
            ..snapshot(SessionPhase::Lost, lost.revision, lost.cause)
        },
    ] {
        assert!(matches!(
            host.request(Request::AcknowledgeSession(invalid)),
            Reply::Error(Fault::Changed)
        ));
    }

    assert!(matches!(
        host.request(Request::AcknowledgeSession(lost)),
        Reply::Acknowledged { id: acknowledged_id } if acknowledged_id == id
    ));
    assert!(matches!(
        host.request(Request::AcknowledgeSession(duplicate)),
        Reply::Error(Fault::UnknownSession)
    ));
    host.finish();
}
#[test]
fn watch_sessions_requires_a_hint_socket() {
    let mut host = Host::new();
    assert!(matches!(
        host.request(Request::WatchSessions),
        Reply::Error(Fault::Unsupported)
    ));
    host.finish();
}

#[test]
#[ignore = "requires CATALY_OMP pointing to a trusted absolute OMP executable"]
fn live_workspace_sessions() {
    use SessionPhase::*;
    use cataly_protocol::{Connection, Deadline, HostLaunch, MAX_JOBS, read_session_change};
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

    let engine =
        std::env::var_os("CATALY_OMP").expect("set CATALY_OMP to a trusted OMP executable");
    let engine = Path::new(&engine);
    assert!(
        engine.is_absolute(),
        "CATALY_OMP must be absolute: {engine:?}"
    );
    let metadata = engine
        .metadata()
        .unwrap_or_else(|e| panic!("cannot inspect CATALY_OMP {engine:?}: {e}"));
    assert!(
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        "CATALY_OMP is not an executable regular file: {engine:?}"
    );
    let count = std::env::var_os("CATALY_SESSION_COUNT").map_or(2, |value| {
        value
            .to_str()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| (1..=MAX_JOBS).contains(n))
            .unwrap_or_else(|| panic!("CATALY_SESSION_COUNT must be in 1..={MAX_JOBS}: {value:?}"))
    });

    let start = Instant::now();
    let deadline = start + Duration::from_secs(30);
    let mut host = HostLaunch::Workspace { engine }
        .spawn(Path::new(env!("CARGO_BIN_EXE_cataly-host")))
        .unwrap_or_else(|e| panic!("could not launch workspace host for {count} sessions: {e}"));
    // Reap even when a live engine or a transport assertion fails.
    let result = catch_unwind(AssertUnwindSafe(|| {
        let command = |connection: &mut Connection, action: &str, request| {
            assert!(
                Instant::now() < deadline,
                "workspace deadline before {action} ({count} sessions)"
            );
            let reply = connection
                .call(request)
                .unwrap_or_else(|e| panic!("{action} transport failed ({count} sessions): {e}"));
            assert!(
                Instant::now() < deadline,
                "workspace deadline during {action} ({count} sessions): {reply:?}"
            );
            reply
        };
        let connection = &mut host.connection;
        let limit = command(
            connection,
            "set capacity",
            Request::SetCapacity { jobs: count as u32 },
        );
        assert!(
            matches!(limit, Reply::Capacity { jobs } if jobs as usize == count),
            "set capacity for {count} sessions: {limit:?}"
        );

        let mut ids = Vec::with_capacity(count);
        for i in 1..=count {
            let reply = command(connection, "open", Request::OpenSession);
            let Reply::Session(info) = reply else {
                panic!("open {i}/{count} failed: {reply:?}");
            };
            assert_eq!(
                (info.phase, info.revision),
                (Opening, 0),
                "open {i}/{count}: {info:?}"
            );
            assert!(
                !ids.contains(&info.id),
                "duplicate workspace session: {}",
                info.id
            );
            ids.push(info.id);
        }

        let mut hints = Deadline::new(
            host.hints.as_ref().expect("workspace hint socket"),
            deadline,
        );
        let mut armed = false;
        let mut await_rows = |connection: &mut Connection, phase, revision| {
            let mut last = Vec::new();
            loop {
                if armed {
                    read_session_change(&mut hints).unwrap_or_else(|e| {
                        panic!("waiting for {count} workspace rows at {phase:?}/{revision}: {e}; last snapshot: {last:?}")
                    });
                }
                let reply = command(connection, "watch sessions", Request::WatchSessions);
                armed = true;
                let Reply::Sessions(rows) = reply else {
                    panic!("watch for {phase:?}/{revision} failed: {reply:?}");
                };
                assert!(
                    rows.len() == count
                        && rows.iter().all(|row| ids.contains(&row.id)
                            && row.phase != Lost
                            && (row.phase != Closed || phase == Closed)
                            && row.revision <= revision),
                    "unexpected workspace rows while waiting for {count} at {phase:?}/{revision}: {rows:?}"
                );
                if rows
                    .iter()
                    .all(|row| row.phase == phase && row.revision == revision)
                {
                    return rows;
                }
                last = rows;
            }
        };

        await_rows(connection, Ready, 1);
        let ready = start.elapsed();
        // Calls are ordered on the control socket, but the workers refresh independently.
        for id in &ids {
            let reply = command(
                connection,
                "refresh",
                Request::RefreshSession { id: id.clone() },
            );
            assert!(
                matches!(&reply, Reply::Session(row) if row.id == *id && row.phase == Checking && row.revision == 1),
                "refresh {id}: {reply:?}"
            );
        }
        await_rows(connection, Ready, 2);
        let refreshed = start.elapsed();
        for id in &ids {
            let reply = command(
                connection,
                "close",
                Request::CloseSession { id: id.clone() },
            );
            assert!(
                matches!(&reply, Reply::Session(row) if row.id == *id && matches!(row.phase, Closing | Closed) && row.revision == 2),
                "close {id}: {reply:?}"
            );
        }
        let terminal = await_rows(connection, Closed, 2);
        let closed = start.elapsed();
        for row in terminal {
            assert_eq!((row.cause, row.cleanup_failed), (None, false), "{row:?}");
            let id = row.id.clone();
            let reply = command(connection, "acknowledge", Request::AcknowledgeSession(row));
            assert!(
                matches!(&reply, Reply::Acknowledged { id: actual } if *actual == id),
                "acknowledge {id}: {reply:?}"
            );
        }
        let reply = command(connection, "final snapshot", Request::Sessions);
        assert!(
            matches!(&reply, Reply::Sessions(rows) if rows.is_empty()),
            "final snapshot: {reply:?}"
        );
        (ready, refreshed, closed)
    }));
    let status = host.shutdown();
    let (ready, refreshed, closed) = match result {
        Ok(timings) => timings,
        Err(panic) => resume_unwind(panic),
    };
    let status = status.expect("reap workspace host");
    assert!(
        status.success(),
        "workspace host exit for {count} sessions: {status}"
    );
    eprintln!(
        "workspace sessions={count}: ready={ready:?}, refreshed={refreshed:?}, closed={closed:?}, reaped={:?} (from start)",
        start.elapsed()
    );
}

#[test]
fn dropped_hint_reader_leaves_control_available() {
    let (mut host, hints) = Host::watching();
    assert!(matches!(
        host.request(Request::WatchSessions),
        Reply::Sessions(sessions) if sessions.is_empty()
    ));
    hints.shutdown(Shutdown::Read).unwrap();
    drop(hints);
    let id = host.open("ok");
    assert!(matches!(
        host.request(Request::WatchSessions),
        Reply::Error(Fault::Unavailable)
    ));
    let _ = host.close(&id);
    host.wait(&id, SessionPhase::Closed);
    host.finish();
}
