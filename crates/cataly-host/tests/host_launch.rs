#![cfg(any(target_os = "linux", target_os = "macos"))]

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
use cataly_protocol::{Connection, Fault};
use cataly_protocol::{HostLaunch, HostRole, Reply, Request, SpawnedHost};
use std::fs;
use std::io::ErrorKind;
#[cfg(any(target_os = "linux", feature = "macos-probe"))]
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
#[cfg(any(target_os = "linux", feature = "macos-probe"))]
use std::time::Duration;
use tempfile::tempdir;

const HOST: &str = env!("CARGO_BIN_EXE_cataly-host");
#[cfg(any(target_os = "linux", feature = "macos-probe"))]
const TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(target_os = "linux")]
const FALSE: &str = "/bin/false";
#[cfg(target_os = "macos")]
const FALSE: &str = "/usr/bin/false";

#[test]
fn files_windows_share_one_host_but_not_a_project() {
    assert!(HostRole::Files.supported_here());
    let SpawnedHost {
        mut child,
        mut connection,
        hints,
        standby,
    } = HostLaunch::Files.spawn(Path::new(HOST)).unwrap();
    assert!(hints.is_none() && standby.is_none());
    // The first business request also performs discovery.
    let Reply::Window { window } = connection.call(Request::OpenWindow).unwrap() else {
        panic!("expected a second window")
    };
    assert_eq!(connection.negotiate().unwrap().role, HostRole::Files);
    let second = |request| Request::InWindow {
        window,
        request: Box::new(request),
    };
    let projects = tempdir().unwrap();
    let root = projects.path().canonicalize().unwrap();
    let open = |name: &str| {
        let path = root.join(name);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("note.txt"), name).unwrap();
        Request::Open {
            path: path.to_str().unwrap().into(),
        }
    };
    for request in [open("left"), second(open("right"))] {
        assert!(matches!(
            connection.call(request).unwrap(),
            Reply::Listing { .. }
        ));
    }
    let preview = || Request::Preview {
        path: "note.txt".into(),
    };
    assert!(matches!(
        connection.call(preview()).unwrap(), Reply::Preview { text, .. } if text == "left"
    ));
    assert!(matches!(
        connection.call(Request::CloseWindow { window: 0 }).unwrap(),
        Reply::WindowClosed { window: 0 }
    ));
    assert!(matches!(
        connection.call(second(preview())).unwrap(), Reply::Preview { text, .. } if text == "right"
    ));
    drop(connection);
    assert!(child.wait().unwrap().success());
}

#[test]
fn recovery_has_a_dedicated_connection_without_auxiliary_channels() {
    assert!(HostRole::Recovery.supported_here());
    let dir = tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let mut host = HostLaunch::Recovery {
        records: &dir.path().canonicalize().unwrap(),
    }
    .spawn(Path::new(HOST))
    .unwrap();
    let caps = host.connection.negotiate().unwrap();
    assert_eq!(caps.role, HostRole::Recovery);
    assert!(!caps.hints && !caps.standby);
    assert!(host.hints.is_none() && host.standby.is_none());
    assert!(matches!(
        host.connection.call(Request::Recovery).unwrap(),
        Reply::Recovery(rows) if rows.is_empty()
    ));
    assert!(host.shutdown().unwrap().success());
}

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
#[test]
fn session_watch_is_available_without_starting_a_worker() {
    let engine = Path::new(FALSE);
    for (launch, role) in [
        (HostLaunch::Workspace { engine }, HostRole::Workspace),
        (HostLaunch::Sessions { engine }, HostRole::Sessions),
    ] {
        let mut host = launch.spawn(Path::new(HOST)).unwrap();
        let caps = host.connection.negotiate().unwrap();
        assert_eq!(caps.role, role);
        assert!(caps.hints && !caps.standby && host.standby.is_none());
        let mut hints = host.hints.unwrap();
        hints.set_read_timeout(Some(TIMEOUT)).unwrap();
        assert!(matches!(
            host.connection.call(Request::WatchSessions).unwrap(),
            Reply::Sessions(rows) if rows.is_empty()
        ));
        let reply = host.connection.call(Request::OpenWindow).unwrap();
        match role {
            HostRole::Workspace => assert!(matches!(reply, Reply::Window { .. })),
            _ => assert!(matches!(reply, Reply::Error(Fault::Denied))),
        }
        // Control EOF ends the host even while a hint reader is still attached.
        drop(host.connection);
        assert_eq!(hints.read(&mut [0]).unwrap(), 0);
        assert!(host.child.wait().unwrap().success());
    }
}

/// A raw native client may hand one socket to the host as both stdin and
/// stdout. That duplicate is never a hint channel: the role stays
/// snapshot-only and no wakeup byte may interleave with control frames.
#[cfg(any(target_os = "linux", feature = "macos-probe"))]
#[test]
fn raw_clients_sharing_one_socket_stay_snapshot_only() {
    use std::net::Shutdown;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::process::{Command, Stdio};

    for role in [HostRole::Workspace, HostRole::Sessions] {
        let (client, peer) = UnixStream::pair().unwrap();
        let mut raw = client.try_clone().unwrap();
        let mut child = Command::new(HOST)
            .env_clear()
            .current_dir("/")
            .args(["connect", role.argument(), FALSE])
            .stdin(Stdio::from(OwnedFd::from(peer.try_clone().unwrap())))
            .stdout(Stdio::from(OwnedFd::from(peer)))
            .spawn()
            .unwrap();
        let mut connection = Connection::new(client, role, TIMEOUT);
        let caps = connection.negotiate().unwrap();
        assert_eq!(caps.role, role);
        assert!(!caps.hints && !caps.standby, "{role:?}: {caps:?}");
        let watch = |connection: &mut Connection| {
            let reply = connection.call(Request::WatchSessions).unwrap();
            assert!(
                matches!(reply, Reply::Error(Fault::Unsupported)),
                "{role:?}: {reply:?}"
            );
        };
        watch(&mut connection);
        assert!(matches!(
            connection.call(Request::Sessions).unwrap(),
            Reply::Sessions(rows) if rows.is_empty()
        ));
        let reply = connection.call(Request::OpenWindow).unwrap();
        match role {
            HostRole::Workspace => assert!(matches!(reply, Reply::Window { .. })),
            _ => assert!(matches!(reply, Reply::Error(Fault::Denied))),
        }
        // A refused arm stays refused rather than becoming armed later.
        watch(&mut connection);
        assert!(matches!(
            connection.call(Request::Sessions).unwrap(),
            Reply::Sessions(rows) if rows.is_empty()
        ));
        // Control EOF ends the host; every byte it ever wrote to the shared
        // socket must have been a reply frame the connection consumed.
        raw.shutdown(Shutdown::Write).unwrap();
        raw.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut stray = Vec::new();
        raw.read_to_end(&mut stray).unwrap();
        assert!(stray.is_empty(), "{role:?}: stray bytes {stray:?}");
        assert!(child.wait().unwrap().success());
        drop(connection);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn local_history_and_standby_are_independent_choices() {
    let inert = Path::new(FALSE);
    for (keep_history, role) in [(false, HostRole::Local), (true, HostRole::LocalHistory)] {
        for standby in [false, true] {
            let records = tempdir().unwrap();
            fs::set_permissions(records.path(), fs::Permissions::from_mode(0o700)).unwrap();
            let mut host = HostLaunch::Local {
                guard: inert,
                engine: inert,
                port: "11434",
                model: "synthetic",
                records: &records.path().canonicalize().unwrap(),
                keep_history,
                standby,
            }
            .spawn(Path::new(HOST))
            .unwrap();
            let caps = host.connection.negotiate().unwrap();
            assert_eq!(caps.role, role);
            assert!(caps.hints && host.hints.is_some());
            assert_eq!(caps.standby, standby);
            assert_eq!(host.standby.is_some(), standby);
            assert!(matches!(
                host.connection.call(Request::WatchTurns).unwrap(),
                Reply::Turns(rows) if rows.is_empty()
            ));
            drop(host.connection);
            if let Some(socket) = host.standby {
                let (_observer, snapshot) = Connection::resume(socket, TIMEOUT).unwrap();
                assert!(matches!(snapshot, Reply::Turns(rows) if rows.is_empty()));
            }
            assert!(host.child.wait().unwrap().success());
            assert!(fs::read_dir(records.path()).unwrap().next().is_none());
        }
    }
}

#[test]
fn launcher_rejects_relative_and_untrusted_executables() {
    // Use an existing executable so a missing path cannot masquerade as rejection.
    let cwd = std::env::current_dir().unwrap();
    let relative = "../".repeat(cwd.ancestors().count() - 1) + &FALSE[1..];
    assert!(matches!(
        HostLaunch::Files.spawn(Path::new(&relative)),
        Err(e) if matches!(e.kind(), ErrorKind::InvalidInput | ErrorKind::PermissionDenied)
    ));
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let writable = root.join("host");
    fs::copy(FALSE, &writable).unwrap();
    fs::set_permissions(&writable, fs::Permissions::from_mode(0o707)).unwrap();
    for path in [&root, &writable] {
        denied(path);
    }
}

fn denied(path: &Path) {
    assert!(matches!(
        HostLaunch::Files.spawn(path), Err(e) if e.kind() == ErrorKind::PermissionDenied
    ));
}

#[cfg(target_os = "macos")]
#[test]
fn macos_rejects_unavailable_roles_before_even_resolving_the_host() {
    let engine = Path::new(FALSE);
    let local = |keep_history| HostLaunch::Local {
        guard: engine,
        engine,
        port: "11434",
        model: "synthetic",
        records: Path::new("/"),
        keep_history,
        standby: true,
    };
    for host in [Path::new(HOST), Path::new("relative")] {
        for (role, launch) in [
            #[cfg(not(feature = "macos-probe"))]
            (
                HostRole::Engine,
                HostLaunch::Engine {
                    engine,
                    receipt: None,
                },
            ),
            #[cfg(not(feature = "macos-probe"))]
            (HostRole::Sessions, HostLaunch::Sessions { engine }),
            #[cfg(not(feature = "macos-probe"))]
            (HostRole::Workspace, HostLaunch::Workspace { engine }),
            (HostRole::Local, local(false)),
            (HostRole::LocalHistory, local(true)),
        ] {
            assert!(!role.supported_here());
            assert!(matches!(
                launch.spawn(host), Err(e) if e.kind() == ErrorKind::Unsupported
            ));
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_accepts_system_paths_but_not_links_or_writable_ancestors() {
    use std::os::unix::fs::symlink;

    let mut system = HostLaunch::Files.spawn(Path::new(FALSE)).unwrap();
    drop(system.connection);
    assert!(!system.child.wait().unwrap().success());

    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let private = root.join("private");
    fs::create_dir(&private).unwrap();
    fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
    let host = private.join("host");
    fs::copy(HOST, &host).unwrap();
    fs::set_permissions(&host, fs::Permissions::from_mode(0o700)).unwrap();
    let mut trusted = HostLaunch::Files.spawn(&host).unwrap();
    assert_eq!(
        trusted.connection.negotiate().unwrap().role,
        HostRole::Files
    );
    drop(trusted.connection);
    assert!(trusted.child.wait().unwrap().success());
    for mode in [0o600, 0o720, 0o4700, 0o2700] {
        fs::set_permissions(&host, fs::Permissions::from_mode(mode)).unwrap();
        denied(&host);
    }
    fs::set_permissions(&host, fs::Permissions::from_mode(0o700)).unwrap();
    symlink(&host, root.join("link")).unwrap();
    symlink(&private, root.join("alias")).unwrap();
    denied(&root.join("link"));
    denied(&root.join("alias/host"));
    denied(&private.join("../private/host"));
    fs::set_permissions(&private, fs::Permissions::from_mode(0o770)).unwrap();
    denied(&host);
}
