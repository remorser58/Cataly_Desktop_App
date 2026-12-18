//! Host operations. A private home alone is not an OS security sandbox.

#[cfg(all(target_os = "macos", feature = "macos-probe"))]
pub(super) mod darwin;
pub(super) mod hub;
#[cfg(target_os = "linux")]
pub(super) mod local;
#[cfg(any(target_os = "linux", feature = "macos-probe"))]
mod memory;
#[cfg(target_os = "linux")]
pub(super) mod receipt;
#[cfg(target_os = "linux")]
mod review;
#[cfg(target_os = "linux")]
mod sandbox;
#[cfg(any(target_os = "linux", feature = "macos-probe"))]
pub(super) mod sessions;
#[cfg(any(target_os = "linux", feature = "macos-probe"))]
mod supervise;

#[cfg(target_os = "macos")]
mod receipt {
    pub(super) mod storage;
}
#[cfg(target_os = "macos")]
pub(super) mod local {
    mod apply_record;
    mod check {
        pub(super) mod journal;
    }
    pub(crate) mod history;
    mod journal;
    pub(crate) use apply_record::inspect_apply;
    pub(crate) use check::journal::inspect as inspect_check;
    pub(crate) use journal::{
        inspect, inspect_records, record_detail, recover, recovery, review_source, snapshot,
    };
}

// Session, challenge and staging names all use fresh OS entropy. No procfs
// dependency or reusable per-process RNG state.
fn session_id() -> std::io::Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| std::io::ErrorKind::Other)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut id = String::with_capacity(36);
    for (i, byte) in bytes.into_iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            id.push('-');
        }
        id.push(HEX[usize::from(byte >> 4)] as char);
        id.push(HEX[usize::from(byte & 15)] as char);
    }
    Ok(id)
}

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
use cataly_protocol::{self as wire, Fault, Reply, Request};
#[cfg(target_os = "linux")]
use review::Review;
#[cfg(any(target_os = "linux", feature = "macos-probe"))]
use std::{
    fs::{self, Permissions},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::Path,
    time::Duration,
};
#[cfg(any(target_os = "linux", feature = "macos-probe"))]
use tokio::process::Command;

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
#[derive(Debug, PartialEq, Eq)]
enum Failure {
    Missing,
    Spawn,
    Profile,
    Isolation,
    Io,
    Deadline,
    Protocol,
    Truncated,
    Oversize,
    Storage,
    Exit,
    Cleanup,
    #[cfg(target_os = "linux")]
    Terminal,
    #[cfg(target_os = "linux")]
    Denied,
    #[cfg(target_os = "linux")]
    ProviderHold(cataly_protocol::ProviderHold),
    #[cfg(target_os = "linux")]
    Cancellation,
}

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
impl Failure {
    // Session snapshots and Darwin status only. Local turns and Linux
    // cancellation diagnostics carry different delivery and size semantics.
    fn fault(self) -> Fault {
        match self {
            Self::Missing => Fault::Missing,
            Self::Spawn | Self::Io => Fault::Unavailable,
            #[cfg(target_os = "linux")]
            Self::Terminal | Self::Cancellation => Fault::Unavailable,
            Self::Profile | Self::Isolation => Fault::Isolation,
            Self::Deadline => Fault::Deadline,
            Self::Protocol | Self::Truncated | Self::Oversize => Fault::Protocol,
            Self::Storage => Fault::Storage,
            Self::Exit => Fault::Exited,
            Self::Cleanup => Fault::Cleanup,
            #[cfg(target_os = "linux")]
            Self::Denied | Self::ProviderHold(_) => Fault::Denied,
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
pub(super) enum Mode<'a> {
    Status,
    Cancel(Option<&'a Path>),
}

#[cfg(target_os = "linux")]
pub(super) fn run(engine: &Path, mode: Mode<'_>) -> Result<(), &'static str> {
    check(engine, mode).map_err(|error| match error {
        Failure::Missing => "OMP executable not found",
        Failure::Spawn => "cannot start OMP",
        Failure::Profile => "cannot prepare private OMP profile",
        Failure::Isolation => "cannot restrict OMP network access; probe not started",
        Failure::Io => "OMP pipe or runtime failure",
        Failure::Deadline => "OMP session deadline exceeded",
        Failure::Protocol => "unverified OMP protocol or session state",
        Failure::Truncated => "incomplete OMP frame",
        Failure::Oversize => "OMP frame exceeds the byte limit",
        Failure::Storage => "could not confirm OMP or receipt storage; no retry",
        Failure::Exit => "OMP exited unsuccessfully",
        Failure::Cleanup => "session cleanup could not be confirmed",
        Failure::Terminal => "interactive terminal required; command not sent",
        Failure::Denied => "permission declined, expired or withdrawn; command not sent",
        Failure::ProviderHold(_) => "unexpected model cost; further requests blocked",
        Failure::Cancellation => "cancellation not verified; no retry",
    })
}

#[cfg(any(
    all(target_os = "macos", feature = "macos-probe"),
    all(test, target_os = "linux")
))]
#[derive(Clone, Copy)]
enum Stage {
    Prepare,
    Confinement,
    Ready,
    State,
    Shutdown,
}

#[cfg(any(
    all(target_os = "macos", feature = "macos-probe"),
    all(test, target_os = "linux")
))]
impl Stage {
    fn evidence(self, fault: Fault) -> (Fault, &'static str) {
        let stage = match (fault, self) {
            (Fault::Cleanup, _) => "cleanup",
            (_, Self::Prepare) => "prepare",
            (_, Self::Confinement) => "confinement",
            (_, Self::Ready) => "ready",
            (_, Self::State) => "state",
            (_, Self::Shutdown) => "shutdown",
        };
        (fault, stage)
    }
}

#[cfg(all(target_os = "macos", feature = "macos-probe"))]
pub(super) fn status(engine: &Path) -> Result<(), (Fault, &'static str)> {
    let mut stage = Stage::Prepare;
    let session = session_id().map_err(|_| stage.evidence(Fault::Unavailable))?;
    execute(engine, &session, &mut stage).map_err(|failure| stage.evidence(failure.fault()))
}

#[cfg(all(target_os = "macos", feature = "macos-probe"))]
pub(super) fn desktop(
    engine: &Path,
    channel: &mut UnixStream,
    path: Option<&Path>,
) -> std::io::Result<()> {
    let frame = || wire::Deadline::new(channel, std::time::Instant::now() + Duration::from_secs(5));
    let reply = match wire::receive(&mut frame(), 1)? {
        Request::Check if path.is_none() => {
            status(engine).map_or_else(|(fault, _)| Reply::Error(fault), |()| Reply::Checked)
        }
        _ => Reply::Error(Fault::Denied),
    };
    wire::respond(&mut frame(), 1, reply)
}

#[cfg(target_os = "linux")]
pub(super) fn desktop(
    engine: &Path,
    channel: &mut UnixStream,
    path: Option<&Path>,
) -> std::io::Result<()> {
    let session = session_id()?;
    let ipc = || std::time::Instant::now() + Duration::from_secs(5);
    let (id, mut review) = match wire::receive(&mut wire::Deadline::new(channel, ipc()), 1)? {
        Request::Check => (1, None),
        Request::PrepareCancel => match Review::desktop(channel, &session)? {
            Some(review) => (2, Some(review)),
            None => {
                return wire::respond(
                    &mut wire::Deadline::new(channel, ipc()),
                    2,
                    Reply::Error(Fault::NotSent),
                );
            }
        },
        _ => {
            return wire::respond(
                &mut wire::Deadline::new(channel, ipc()),
                1,
                Reply::Error(Fault::Denied),
            );
        }
    };
    let result = receipt::execute(engine, &session, review.as_mut(), path);
    let reply = diagnostic_reply(result, review.as_ref().map(|r| &r.check));
    wire::respond(&mut wire::Deadline::new(channel, ipc()), id, reply)
}

#[cfg(target_os = "linux")]
fn command_outcome(outcome: cataly_core::Outcome) -> wire::CommandOutcome {
    use cataly_core::Outcome;
    use wire::CommandOutcome;
    match outcome {
        Outcome::Unknown => CommandOutcome::Unknown,
        Outcome::Succeeded => CommandOutcome::Succeeded,
        Outcome::Failed => CommandOutcome::Failed,
        Outcome::Cancelled => CommandOutcome::Cancelled,
    }
}

#[cfg(target_os = "linux")]
fn diagnostic_reply(
    result: Result<(), Failure>,
    review: Option<&cataly_core::CancelCheck>,
) -> Reply {
    use cataly_core::Storage;
    if let Some(check) = review
        && check.started()
        && result.is_err()
    {
        let snapshot = check.snapshot();
        return Reply::Incomplete {
            outcome: command_outcome(snapshot.outcome),
            storage_failed: snapshot.storage == Storage::Failed,
            cleanup_failed: result == Err(Failure::Cleanup),
        };
    }
    match result {
        Ok(()) if review.is_some() => Reply::Cancelled,
        Ok(()) => Reply::Checked,
        Err(Failure::Missing) => Reply::Error(Fault::Missing),
        Err(Failure::Isolation) => Reply::Error(Fault::Isolation),
        Err(Failure::Cleanup) => Reply::Error(Fault::Cleanup),
        Err(Failure::Storage) => Reply::Error(Fault::Storage),
        Err(_) if review.is_some() => Reply::Error(Fault::NotSent),
        Err(_) => Reply::Error(Fault::Unavailable),
    }
}

#[cfg(target_os = "linux")]
fn check(engine: &Path, mode: Mode<'_>) -> Result<(), Failure> {
    let session = session_id().map_err(|_| Failure::Profile)?;
    let (mut review, path) = match mode {
        Mode::Status => (None, None),
        Mode::Cancel(path) => (Some(Review::request(engine, &session)?), path),
    };
    let result = receipt::execute(engine, &session, review.as_mut(), path);
    if result.is_err()
        && let Some(review) = review
    {
        if review.check.started() {
            let state = review.check.snapshot();
            eprintln!(
                "send=started execution={:?} outcome={:?} storage={:?} retry=never",
                state.execution, state.outcome, state.storage
            );
        } else {
            eprintln!("send=not-started");
        }
    }
    result
}

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
const PROBE_BUDGET: Duration = Duration::from_secs(8);

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
fn private_home() -> Result<tempfile::TempDir, Failure> {
    private_home_in(if cfg!(target_os = "macos") {
        "/private/tmp"
    } else {
        "/tmp"
    })
}

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
fn private_home_in(root: &str) -> Result<tempfile::TempDir, Failure> {
    let home = tempfile::Builder::new()
        .prefix("cataly-probe-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(root)
        .map_err(|_| Failure::Profile)?;
    if prepare_profile(home.path()).is_err() {
        home.close().map_err(|_| Failure::Cleanup)?;
        return Err(Failure::Profile);
    }
    Ok(home)
}

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
fn execute(
    engine: &Path,
    session: &str,
    #[cfg(target_os = "linux")] review: Option<&mut Review>,
    #[cfg(target_os = "macos")] stage: &mut Stage,
) -> Result<(), Failure> {
    let home = private_home()?;
    let result = execute_in(
        engine,
        home.path(),
        session,
        #[cfg(target_os = "linux")]
        review,
        #[cfg(target_os = "macos")]
        stage,
    );
    home.close().map_err(|_| Failure::Cleanup).and(result)
}

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
fn execute_in(
    engine: &Path,
    home: &Path,
    session: &str,
    #[cfg(target_os = "linux")] review: Option<&mut Review>,
    #[cfg(target_os = "macos")] stage: &mut Stage,
) -> Result<(), Failure> {
    #[cfg(target_os = "macos")]
    let command = darwin::command(engine, home, session)?;
    #[cfg(target_os = "linux")]
    let command = prepare_diagnostic(engine, home, session, false);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|_| Failure::Io)?;
    // This one-shot CLI owns exactly one process tree. OMP may detach a
    // worker daemon that can recreate its home after the leader has exited.
    #[cfg(target_os = "linux")]
    rustix::process::set_child_subreaper(Some(rustix::process::Pid::INIT))
        .map_err(|_| Failure::Isolation)?;
    #[cfg(target_os = "linux")]
    return runtime.block_on(async {
        let result = supervise::run(command, session, PROBE_BUDGET, review).await;
        reap_descendants().await?;
        result
    });
    #[cfg(target_os = "macos")]
    runtime.block_on(supervise::run(command, session, PROBE_BUDGET, stage))
}

#[cfg(target_os = "linux")]
async fn reap_descendants() -> Result<(), Failure> {
    use rustix::io::Errno;
    use rustix::process::{WaitOptions, wait};
    use tokio::signal::unix::{SignalKind, signal};

    let mut exits = signal(SignalKind::child()).map_err(|_| Failure::Cleanup)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        match wait(WaitOptions::NOHANG) {
            Err(Errno::CHILD) => return Ok(()),
            Ok(Some(_)) | Err(Errno::INTR) => continue,
            Ok(None) => {
                tokio::time::timeout_at(deadline, exits.recv())
                    .await
                    .map_err(|_| Failure::Cleanup)?
                    .ok_or(Failure::Cleanup)?;
            }
            Err(_) => return Err(Failure::Cleanup),
        }
    }
}

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
fn prepare_profile(home: &Path) -> std::io::Result<()> {
    let cwd = home.join("workspace");
    let agent = home.join(".omp/agent");
    fs::create_dir(&cwd)?;
    fs::create_dir_all(&agent)?;
    // A Bash login snapshot and direnv discovery are unnecessary for the
    // fixed embedded sleep command. Do not touch the user's configuration.
    fs::write(
        agent.join("config.yml"),
        "shellPath: /bin/sh\nbash:\n  direnv: 'off'\n",
    )?;
    // OMP needs a selected model even for get_state. Never use the operator's
    // credentials, default provider, project configuration or daemon socket.
    fs::write(
        agent.join("models.yml"),
        "providers:
  cataly-local:
    auth: none
    baseUrl: http://127.0.0.1:1/v1
    api: openai-completions
    models: [{id: offline, name: Offline}]
",
    )?;
    Ok(())
}

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Profile {
    Ephemeral,
    #[cfg(target_os = "linux")]
    Archive,
    #[cfg(target_os = "linux")]
    Resume,
    #[cfg(target_os = "linux")]
    Draft,
}

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
fn prepare_diagnostic(engine: &Path, home: &Path, session: &str, bundled: bool) -> Command {
    // Avoid optimizing cold RPC setup across a burst of Bun processes.
    // Model turns, even a user-defined model named "offline", never use this.
    let mut command = prepare(engine, home, session, crate::rpc::MODEL, Profile::Ephemeral);
    // The granted sibling is OMP's last native-loader candidate. A path
    // below a regular file cannot be populated or reused as a writable cache.
    if bundled {
        command.env("PI_NATIVES_DIR", engine.join("natives"));
    }
    #[cfg(target_os = "linux")]
    command.env("BUN_JSC_useDFGJIT", "0");
    #[cfg(target_os = "macos")]
    command.env("BUN_JSC_useJIT", "0");
    command
}

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
fn prepare(engine: &Path, home: &Path, session: &str, model: &str, profile: Profile) -> Command {
    let mut command = Command::new(engine);
    command.env_clear();
    match profile {
        Profile::Ephemeral => {
            command.args(["--no-session", "--session-id", session]);
        }
        #[cfg(target_os = "linux")]
        Profile::Draft => {
            command.args(["--no-session", "--session-id", session, "--tools", "write"]);
        }
        #[cfg(target_os = "linux")]
        Profile::Archive | Profile::Resume => {
            command.arg("--session-dir").arg(home.join("history"));
            if profile == Profile::Resume {
                // Only the staged copy, never --restore or --continue.
                command
                    .arg("--resume")
                    .arg(home.join(format!("history/cataly_{session}.jsonl")));
            } else {
                command.arg("--session-id").arg(session);
            }
        }
    }
    command
        .current_dir(home.join("workspace"))
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("PATH", "/usr/bin:/bin")
        .env(
            "LANG",
            if cfg!(target_os = "macos") {
                "en_US.UTF-8"
            } else {
                "C.UTF-8"
            },
        )
        .env("PI_BASH_NO_LOGIN", "1")
        // Tool-free RPC needs neither a full CPU pool nor a full filesystem
        // pool per OMP process. Leave the engine's CPU affinity untouched.
        .env("TOKIO_WORKER_THREADS", "2")
        .env("OMP_DAEMON_DIR", home.join("daemon"))
        .env("OMP_DAEMON_IDLE_GRACE_MS", "50")
        .args([
            "--mode",
            "rpc-ui",
            "--model",
            model,
            "--offline",
            "--no-tools",
            "--no-extensions",
            "--no-skills",
            "--no-rules",
            "--no-context-files",
            "--no-title",
            "--approval-mode",
            "always-ask",
        ]);
    command
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
