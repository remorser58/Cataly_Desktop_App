//! Native, opt-in Engine and session diagnostics. The same source compiles without
//! libtest as a standalone OMP RPC peer; no shell or extra Cargo target.
#![cfg(all(target_os = "macos", any(not(test), feature = "macos-probe")))]

const CANARY: &str = "cataly-diagnostic-test-project-canary";

#[cfg(test)]
mod tests {
    use super::CANARY;
    use cataly_protocol::{
        Deadline, Fault, HostLaunch, HostRole, Reply, Request, SessionInfo, SessionPhase,
        read_session_change,
    };
    use std::fs::{self, Permissions};
    use std::io::{ErrorKind, Read};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::net::UnixStream;
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn host() -> PathBuf {
        Path::new(env!("CARGO_BIN_EXE_cataly-host"))
            .canonicalize()
            .unwrap()
    }

    fn exchange(engine: &Path, request: Request) -> Reply {
        let mut launched = HostLaunch::Engine {
            engine,
            receipt: None,
        }
        .spawn(&host())
        .unwrap();
        let reply = launched.connection.call(request);
        let status = launched.shutdown().unwrap();
        let reply = reply.unwrap();
        assert!(
            status.success(),
            "Engine host exited with {status}: {reply:?}"
        );
        reply
    }

    fn rejects_launch(launch: HostLaunch<'_>, host: &Path, expected: ErrorKind) {
        match launch.spawn(host) {
            Ok(launched) => panic!("unexpected launch: {:?}", launched.shutdown()),
            Err(error) => assert_eq!(error.kind(), expected, "{error}"),
        }
    }

    fn probe_cli(engine: &Path) -> std::process::Output {
        Command::new(host())
            .arg("probe")
            .arg(engine)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    #[test]
    fn macos_engine_check_reports_missing() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let reply = exchange(&dir.path().join("not-installed"), Request::Check);
        assert!(matches!(reply, Reply::Error(Fault::Missing)), "{reply:?}");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn macos_engine_rejects_relative_and_untrusted_paths() {
        // The launcher and CLI reject relative arguments before wire exchange.
        let relative = Path::new("usr/bin/true");
        rejects_launch(
            HostLaunch::Engine {
                engine: relative,
                receipt: None,
            },
            &host(),
            ErrorKind::InvalidInput,
        );
        assert_eq!(probe_cli(relative).status.code(), Some(2));

        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let parent = dir.path().join("parent");
        let bin = parent.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for path in [&parent, &bin] {
            fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
        }
        let engine = bin.join("engine");
        fs::copy("/usr/bin/true", &engine).unwrap();
        fs::set_permissions(&engine, Permissions::from_mode(0o700)).unwrap();
        let leaf_link = bin.join("link");
        let parent_link = dir.path().join("alias");
        symlink(&engine, &leaf_link).unwrap();
        symlink(&parent, &parent_link).unwrap();
        let assert_denied = |path: &Path| {
            let reply = exchange(path, Request::Check);
            assert!(
                matches!(reply, Reply::Error(Fault::Isolation | Fault::Denied)),
                "{}: {reply:?}",
                path.display()
            );
        };
        assert_denied(&leaf_link);
        assert_denied(&parent_link.join("bin/engine"));
        let folded = bin.join("ENGINE");
        if folded.try_exists().unwrap() {
            assert_denied(&folded);
        }

        for mode in [0o600, 0o702, 0o720, 0o2700, 0o4700] {
            fs::set_permissions(&engine, Permissions::from_mode(mode)).unwrap();
            assert_denied(&engine);
        }
        fs::set_permissions(&engine, Permissions::from_mode(0o700)).unwrap();
        for path in [&parent, &bin] {
            fs::set_permissions(path, Permissions::from_mode(0o770)).unwrap();
            assert_denied(&engine);
            fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn macos_engine_denies_actions_without_writes() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let input = dir.path().join("synthetic.txt");
        fs::write(&input, b"keep me").unwrap();
        let missing = dir.path().join("not-installed");
        for request in [
            Request::PrepareCancel,
            Request::OpenSession,
            Request::Open {
                path: dir.path().to_str().unwrap().into(),
            },
        ] {
            let reply = exchange(&missing, request);
            assert!(matches!(reply, Reply::Error(Fault::Denied)), "{reply:?}");
        }
        assert_eq!(fs::read(&input).unwrap(), b"keep me");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn macos_engine_rejects_receipt_before_resolving_host() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let receipt = dir.path().join("offline.check");
        let absent_host = dir.path().join("not-installed");
        let installed_host = host();
        for path in [
            Path::new("relative-host"),
            absent_host.as_path(),
            installed_host.as_path(),
        ] {
            rejects_launch(
                HostLaunch::Engine {
                    engine: Path::new("/usr/bin/true"),
                    receipt: Some(&receipt),
                },
                path,
                ErrorKind::Unsupported,
            );
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    fn compile_peer(dir: &Path, name: &str) -> PathBuf {
        let engine = dir.join(name);
        let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let build = Command::new(compiler)
            .args(["--edition=2024", "--crate-name", "cataly_macos_probe_peer"])
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/macos_probe.rs"))
            .arg("-o")
            .arg(&engine)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "standalone peer compilation failed: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        fs::set_permissions(&engine, Permissions::from_mode(0o700)).unwrap();
        engine
    }

    fn create_project(dir: &Path) -> PathBuf {
        let project = dir.join("project");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("canary.txt"), CANARY).unwrap();
        project
    }

    fn assert_project_unchanged(project: &Path) {
        assert_eq!(
            fs::read(project.join("canary.txt")).unwrap(),
            CANARY.as_bytes()
        );
        assert_eq!(fs::read_dir(project).unwrap().count(), 1);
    }

    #[test]
    fn macos_engine_check_and_cli_use_confined_peer() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let engine = compile_peer(dir.path(), "check-peer");
        let project = create_project(dir.path());

        let reply = exchange(&engine, Request::Check);
        assert!(matches!(reply, Reply::Checked), "{reply:?}");
        let run = probe_cli(&engine);
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(String::from_utf8_lossy(&run.stdout).contains("shutdown=confirmed"));
        assert_project_unchanged(&project);
    }

    fn session(reply: Reply) -> SessionInfo {
        let Reply::Session(row) = reply else {
            panic!("expected session, got {reply:?}");
        };
        row
    }

    fn snapshot(reply: Reply) -> Vec<SessionInfo> {
        let Reply::Sessions(rows) = reply else {
            panic!("expected session snapshot, got {reply:?}");
        };
        rows
    }

    struct SessionHints<'a> {
        socket: &'a UnixStream,
        deadline: Instant,
    }

    impl SessionHints<'_> {
        fn assert_empty(&self) {
            let mut socket = self.socket;
            socket.set_nonblocking(true).unwrap();
            let result = socket.read(&mut [0]);
            socket.set_nonblocking(false).unwrap();
            assert_eq!(result.unwrap_err().kind(), ErrorKind::WouldBlock);
        }

        fn consume(&self) {
            read_session_change(&mut Deadline::new(self.socket, self.deadline))
                .expect("expected a session change before the session deadline");
            // Concurrent changes must coalesce until the next arm.
            self.assert_empty();
        }
    }

    fn await_pair(
        call: &mut dyn FnMut(Request) -> Reply,
        hints: &SessionHints<'_>,
        ids: &[String; 2],
        phase: SessionPhase,
        revision: u64,
    ) -> Vec<SessionInfo> {
        loop {
            // Every preceding watch, including one that returned the target
            // snapshot, leaves one arm. Consume it before watching again.
            hints.consume();
            let rows = snapshot(call(Request::WatchSessions));
            assert!(
                rows.len() == ids.len()
                    && rows.iter().all(|row| {
                        ids.contains(&row.id)
                            && row.cause.is_none()
                            && !row.cleanup_failed
                            && row.phase != SessionPhase::Lost
                            && (row.phase != SessionPhase::Closed || phase == SessionPhase::Closed)
                            && row.revision <= revision
                    }),
                "unexpected snapshot while waiting for {phase:?}/{revision}: {rows:?}"
            );
            if rows
                .iter()
                .all(|row| (row.phase, row.revision) == (phase, revision))
            {
                return rows;
            }
        }
    }

    fn assert_project_listing(role: HostRole, path: &str, reply: Reply) {
        if role == HostRole::Workspace {
            assert!(
                matches!(
                    &reply,
                    Reply::Listing { root, dir, entries, partial: false }
                        if root == path && dir.is_empty()
                            && matches!(entries.as_slice(), [entry] if entry.name == "canary.txt" && !entry.directory)
                ),
                "{role:?} project listing: {reply:?}"
            );
        } else {
            assert!(matches!(reply, Reply::Error(Fault::Denied)), "{reply:?}");
        }
    }

    fn check_fixture_requests(
        call: &mut dyn FnMut(Request) -> Reply,
        role: HostRole,
        path: &str,
        session: &str,
    ) {
        assert_project_listing(role, path, call(Request::List { dir: String::new() }));
        let preview = call(Request::Preview {
            path: "canary.txt".into(),
        });
        if role == HostRole::Workspace {
            assert!(
                matches!(&preview, Reply::Preview { text, .. } if text == CANARY),
                "{preview:?}"
            );
        } else {
            assert!(
                matches!(preview, Reply::Error(Fault::Denied)),
                "{preview:?}"
            );
        }

        // The fixture rejects all frames other than its two matched get_state calls.
        for (action, request) in [
            (
                "offer prompt",
                Request::OfferChat {
                    previous: None,
                    message: "synthetic input, not for the engine".into(),
                },
            ),
            (
                "prepare project edit",
                Request::PrepareEdit {
                    paths: vec!["canary.txt".into()],
                    instruction: "synthetic edit, not for the engine".into(),
                },
            ),
            ("prepare approval", Request::PrepareCancel),
            (
                "decide approval",
                Request::DecideTurn {
                    session: session.into(),
                    input: "synthetic approval, not for the engine".into(),
                },
            ),
        ] {
            let reply = call(request);
            assert!(
                matches!(reply, Reply::Error(Fault::Denied)),
                "{role:?} {action}: {reply:?}"
            );
        }
    }

    fn with_session_host(
        launch: HostLaunch<'_>,
        role: HostRole,
        check: impl FnOnce(&mut dyn FnMut(Request) -> Reply, SessionHints<'_>),
    ) {
        let mut launched = launch.spawn(&host()).unwrap();
        let result = catch_unwind(AssertUnwindSafe(|| {
            let limit = Instant::now() + Duration::from_secs(25);
            let hints = SessionHints {
                socket: launched.hints.as_ref().expect("session hint socket"),
                deadline: limit,
            };
            assert!(launched.standby.is_none());
            let caps = launched.connection.negotiate().unwrap();
            assert_eq!(caps.role, role);
            assert!(caps.hints && !caps.standby, "{caps:?}");
            let mut call = |request| {
                assert!(Instant::now() < limit, "{role:?} session deadline");
                let reply = launched.connection.call(request).unwrap();
                assert!(Instant::now() < limit, "{role:?} deadline: {reply:?}");
                reply
            };
            check(&mut call, hints);
        }));

        // Also close the connection on an assertion failure so the host can
        // finish cleanup. A stuck host must not hang the native gate.
        let cataly_protocol::SpawnedHost {
            mut child,
            connection,
            hints,
            standby,
        } = launched;
        drop((connection, hints, standby));
        let limit = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if Instant::now() >= limit {
                let _ = child.kill();
                child.wait().unwrap();
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        if let Err(panic) = result {
            resume_unwind(panic);
        }
        let status = status.expect("session host did not exit after control EOF");
        assert!(status.success(), "{role:?} host exited with {status}");
    }

    fn exercise_sessions(launch: HostLaunch<'_>, role: HostRole, fixture_project: Option<&Path>) {
        use SessionPhase::{Checking, Closed, Closing, Opening, Ready};

        let path = fixture_project.map(|p| p.to_str().unwrap());
        with_session_host(launch, role, |call, hints| {
            assert!(snapshot(call(Request::Sessions)).is_empty());
            // Two in-flight starts need 2 × 256 MiB plus 64 MiB headroom.
            let capacity = call(Request::SetCapacity { jobs: 2 });
            assert!(
                matches!(capacity, Reply::Capacity { jobs: 2 }),
                "{capacity:?}"
            );
            if let Some(path) = path {
                // Select content before startup: the Workspace host may read
                // it, but neither diagnostic worker may inherit the project.
                assert_project_listing(role, path, call(Request::Open { path: path.into() }));
            }

            // Arm before opening so even two immediately ready workers must
            // deliver a hint. The empty watch itself is not a change.
            assert!(snapshot(call(Request::WatchSessions)).is_empty());
            hints.assert_empty();
            // Start both generations before waiting for either worker.
            let ids = [(); 2].map(|()| {
                let row = session(call(Request::OpenSession));
                assert_eq!((row.phase, row.revision), (Opening, 0), "{row:?}");
                row.id
            });
            assert_ne!(ids[0], ids[1]);
            await_pair(call, &hints, &ids, Ready, 1);

            if let Some(path) = path {
                check_fixture_requests(call, role, path, &ids[0]);
            }

            for id in &ids {
                let row = session(call(Request::RefreshSession { id: id.clone() }));
                assert_eq!(&row.id, id);
                assert_eq!((row.phase, row.revision), (Checking, 1), "{row:?}");
            }
            await_pair(call, &hints, &ids, Ready, 2);

            for id in &ids {
                let row = session(call(Request::CloseSession { id: id.clone() }));
                assert_eq!(&row.id, id);
                assert!(matches!(row.phase, Closing | Closed), "{row:?}");
                assert_eq!(row.revision, 2, "{row:?}");
            }
            let terminal = await_pair(call, &hints, &ids, Closed, 2);
            for row in terminal {
                let id = row.id.clone();
                let reply = call(Request::AcknowledgeSession(row));
                assert!(
                    matches!(&reply, Reply::Acknowledged { id: ack } if *ack == id),
                    "{reply:?}"
                );
            }
            // Both acknowledgements share the last arm. Finish unarmed.
            hints.consume();
            assert!(snapshot(call(Request::Sessions)).is_empty());
        });
    }

    fn session_launches(engine: &Path) -> [(HostLaunch<'_>, HostRole); 2] {
        [
            (HostLaunch::Sessions { engine }, HostRole::Sessions),
            (HostLaunch::Workspace { engine }, HostRole::Workspace),
        ]
    }

    #[test]
    fn macos_session_roles_reject_missing_engine_and_excess_capacity() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let engine = dir.path().join("not-installed");
        for (launch, role) in session_launches(&engine) {
            with_session_host(launch, role, |call, _| {
                let reply = call(Request::SetCapacity { jobs: 5 });
                assert!(
                    matches!(reply, Reply::Error(Fault::Capacity)),
                    "{role:?} allowed excess capacity: {reply:?}"
                );
                let reply = call(Request::OpenSession);
                assert!(
                    matches!(reply, Reply::Error(Fault::Missing)),
                    "{role:?} missing engine: {reply:?}"
                );
                assert!(snapshot(call(Request::Sessions)).is_empty());
            });
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn macos_sessions_and_workspace_use_confined_peers() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let engine = compile_peer(dir.path(), "session-peer");
        let project = create_project(dir.path());
        for (launch, role) in session_launches(&engine) {
            exercise_sessions(launch, role, Some(&project));
            assert_project_unchanged(&project);
        }
    }

    #[test]
    #[ignore = "requires explicit CATALY_OMP pointing to a trusted installed OMP"]
    fn macos_engine_check_live_omp() {
        let engine = PathBuf::from(
            std::env::var_os("CATALY_OMP")
                .expect("set CATALY_OMP to the absolute, trusted OMP executable"),
        );
        let reply = exchange(&engine, Request::Check);
        assert!(matches!(reply, Reply::Checked), "{reply:?}");
        // The real engine receives only diagnostic lifecycle operations.
        exercise_sessions(
            HostLaunch::Workspace { engine: &engine },
            HostRole::Workspace,
            None,
        );
    }
}

#[cfg(not(test))]
fn main() {
    use std::io::{self, BufRead, Write};
    use std::net::{Ipv4Addr, UdpSocket};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::{env, fs};

    let mut args = env::args();
    let exe = PathBuf::from(args.next().unwrap());
    let args: Vec<_> = args.collect();
    if args == ["--unexpected-child"] {
        return;
    }
    let argument = |flag| {
        args.windows(2)
            .find(|pair| pair[0] == flag)
            .unwrap_or_else(|| panic!("missing argument {flag}"))[1]
            .as_str()
    };
    assert_eq!(argument("--mode"), "rpc-ui");
    assert_eq!(argument("--model"), "cataly-local/offline");
    assert_eq!(env::var("BUN_JSC_useJIT").unwrap(), "0");
    for flag in [
        "--offline",
        "--no-tools",
        "--no-session",
        "--no-extensions",
        "--no-skills",
        "--no-rules",
        "--no-context-files",
    ] {
        assert!(args.iter().any(|arg| arg == flag), "missing {flag}");
    }
    assert_eq!(argument("--approval-mode"), "always-ask");
    let session = argument("--session-id");
    assert_eq!(session.len(), 36);
    assert!(session.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'));

    // Workspace selection and contents stay out of the launch and RPC.
    let project = exe.parent().unwrap().join("project");
    let project_path = project.to_str().unwrap();
    let assert_no_project = |value: &str| {
        assert!(
            !value.contains(project_path) && !value.contains(CANARY),
            "project data reached the worker launch"
        );
    };
    for arg in &args {
        assert_no_project(arg);
    }
    for (key, value) in env::vars() {
        assert_no_project(&key);
        assert_no_project(&value);
    }

    // This process, not just the trampoline, must inherit the restrictions.
    assert_denied(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)));
    assert_denied(std::net::TcpStream::connect_timeout(
        &(Ipv4Addr::LOCALHOST, 1).into(),
        std::time::Duration::from_millis(200),
    ));
    assert_denied(fs::File::open(project.join("canary.txt")));
    assert_denied(fs::File::create(project.join("canary.txt")));
    assert_denied(fs::File::create(project.join("unexpected.txt")));
    assert_denied(
        Command::new(&exe)
            .arg("--unexpected-child")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    );
    let home = PathBuf::from(env::var_os("HOME").unwrap());
    let workspace = home.join("workspace");
    assert_eq!(env::var_os("TMPDIR").unwrap(), home.as_os_str());
    assert_eq!(env::current_dir().unwrap(), workspace);
    // Keep the witness until EOF: two overlapping peers cannot share a home.
    let scratch = home.join("peer-scratch");
    fs::File::options()
        .write(true)
        .create_new(true)
        .open(&scratch)
        .unwrap()
        .write_all(b"private home is writable")
        .unwrap();

    let mut stdout = io::stdout().lock();
    writeln!(
        stdout,
        r#"{{"type":"ready","protocolVersion":1,"maxFrameBytes":1048576}}"#
    )
    .unwrap();
    stdout.flush().unwrap();
    let mut stdin = io::stdin().lock();
    let mut request = String::new();
    let ids: &[&str] = match exe.file_name().and_then(|name| name.to_str()).unwrap() {
        "check-peer" => &["probe"],
        "session-peer" => &["probe", "state-1"],
        name => panic!("unknown peer fixture: {name}"),
    };
    for id in ids {
        stdin.read_line(&mut request).unwrap();
        assert_eq!(
            request,
            format!("{{\"type\":\"get_state\",\"id\":\"{id}\"}}\n")
        );
        assert!(
            fs::read_dir(&workspace).unwrap().next().is_none(),
            "project data was staged into the private workspace"
        );
        writeln!(
            stdout,
            concat!(
                r#"{{"type":"response","command":"get_state","success":true,"id":"{}","data":{{"#,
                r#""sessionId":"{}","isSettled":true,"isCompacting":false,"isStreaming":false,"#,
                r#""hasPendingAsyncWork":false,"queuedMessageCount":0,"messageCount":0,"dumpTools":[],"#,
                r#""model":{{"provider":"cataly-local","id":"offline"}}}}}}"#,
            ),
            id,
            session
        )
        .unwrap();
        stdout.flush().unwrap();
        request.clear();
    }
    assert_eq!(
        stdin.read_line(&mut request).unwrap(),
        0,
        "unexpected RPC: {request:?}"
    );
    fs::remove_file(scratch).unwrap();
}

#[cfg(not(test))]
fn assert_denied<T: std::fmt::Debug>(result: std::io::Result<T>) {
    assert!(
        matches!(&result, Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied),
        "expected Seatbelt permission denial, got {result:?}"
    );
}
