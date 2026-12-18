//! Native, opt-in Engine diagnostic tests. The same source compiles without
//! libtest as a standalone OMP RPC peer; no shell or extra Cargo target.
#![cfg(all(target_os = "macos", any(not(test), feature = "macos-probe")))]

#[cfg(test)]
mod tests {
    use cataly_protocol::{Fault, HostLaunch, Reply, Request};
    use std::fs::{self, Permissions};
    use std::io::ErrorKind;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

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

    #[test]
    fn macos_engine_check_and_cli_use_confined_peer() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let engine = dir.path().join("peer");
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
        let canary = dir.path().join("canary.txt");
        fs::write(&canary, b"outside private home").unwrap();

        let reply = exchange(&engine, Request::Check);
        assert!(matches!(reply, Reply::Checked), "{reply:?}");
        let run = probe_cli(&engine);
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(String::from_utf8_lossy(&run.stdout).contains("shutdown=confirmed"));
        assert_eq!(fs::read(canary).unwrap(), b"outside private home");
        assert!(!dir.path().join("unexpected.txt").exists());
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
    for flag in ["--offline", "--no-tools", "--no-session"] {
        assert!(args.iter().any(|arg| arg == flag), "missing {flag}");
    }
    let session = argument("--session-id");
    assert_eq!(session.len(), 36);
    assert!(session.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'));

    // This process, not just the trampoline, must inherit the restrictions.
    let outside = exe.parent().unwrap();
    assert_denied(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)));
    assert_denied(std::net::TcpStream::connect_timeout(
        &(Ipv4Addr::LOCALHOST, 1).into(),
        std::time::Duration::from_millis(200),
    ));
    assert_denied(fs::File::open(outside.join("canary.txt")));
    assert_denied(fs::File::create(outside.join("canary.txt")));
    assert_denied(fs::File::create(outside.join("unexpected.txt")));
    assert_denied(
        Command::new(&exe)
            .arg("--unexpected-child")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    );
    let scratch = PathBuf::from(env::var_os("HOME").unwrap()).join("peer-scratch");
    fs::write(&scratch, b"private home is writable").unwrap();
    fs::remove_file(scratch).unwrap();

    let mut stdout = io::stdout().lock();
    writeln!(
        stdout,
        r#"{{"type":"ready","protocolVersion":1,"maxFrameBytes":1048576}}"#
    )
    .unwrap();
    stdout.flush().unwrap();
    let mut stdin = io::stdin().lock();
    let mut request = String::new();
    stdin.read_line(&mut request).unwrap();
    assert_eq!(request, "{\"type\":\"get_state\",\"id\":\"probe\"}\n");
    writeln!(
        stdout,
        concat!(
            r#"{{"type":"response","command":"get_state","success":true,"id":"probe","data":{{"#,
            r#""sessionId":"{}","isSettled":true,"isCompacting":false,"isStreaming":false,"#,
            r#""hasPendingAsyncWork":false,"queuedMessageCount":0,"messageCount":0,"dumpTools":[],"#,
            r#""model":{{"provider":"cataly-local","id":"offline"}}}}}}"#,
        ),
        session
    )
    .unwrap();
    stdout.flush().unwrap();
    request.clear();
    assert_eq!(stdin.read_line(&mut request).unwrap(), 0, "unexpected RPC");
}

#[cfg(not(test))]
fn assert_denied<T: std::fmt::Debug>(result: std::io::Result<T>) {
    assert!(
        matches!(&result, Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied),
        "expected Seatbelt permission denial, got {result:?}"
    );
}
