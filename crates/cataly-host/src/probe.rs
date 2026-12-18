//! Disposable Linux OMP sessions. Only a trusted executable supplied by
//! the operator runs here; the private home is not an OS security sandbox.

pub(super) mod hub;
pub(super) mod local;
mod memory;
pub(super) mod receipt;
mod review;
mod sandbox;
pub(super) mod sessions;
mod supervise;

use cataly_protocol::{self as wire, Fault, Reply, Request};
use review::Review;
use std::os::unix::net::UnixStream;

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use tokio::process::Command;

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
    Terminal,
    Denied,
    ProviderHold(cataly_protocol::ProviderHold),
    Cancellation,
}

#[derive(Clone, Copy)]
pub(super) enum Mode<'a> {
    Status,
    Cancel(Option<&'a Path>),
}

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

fn session_id() -> std::io::Result<String> {
    let mut id = fs::read_to_string("/proc/sys/kernel/random/uuid")?;
    id.truncate(id.trim_end().len());
    Ok(id)
}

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

const PROBE_BUDGET: Duration = Duration::from_secs(8);

fn private_home() -> Result<tempfile::TempDir, Failure> {
    let home = tempfile::Builder::new()
        .prefix("cataly-probe-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .map_err(|_| Failure::Profile)?;
    prepare_profile(home.path()).map_err(|_| Failure::Profile)?;
    Ok(home)
}

fn execute(engine: &Path, session: &str, review: Option<&mut Review>) -> Result<(), Failure> {
    let home = private_home()?;
    let command = prepare(
        engine,
        home.path(),
        session,
        crate::rpc::MODEL,
        Profile::Ephemeral,
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|_| Failure::Io)?;
    // This one-shot CLI owns exactly one process tree. OMP may detach a
    // worker daemon that can recreate its home after the leader has exited.
    rustix::process::set_child_subreaper(Some(rustix::process::Pid::INIT))
        .map_err(|_| Failure::Isolation)?;
    let result = runtime.block_on(async {
        let result = supervise::run(command, session, PROBE_BUDGET, review).await;
        reap_descendants().await?;
        result
    });
    home.close().map_err(|_| Failure::Cleanup).and(result)
}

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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Profile {
    Ephemeral,
    Archive,
    Resume,
    Draft,
}

fn prepare(engine: &Path, home: &Path, session: &str, model: &str, profile: Profile) -> Command {
    let mut command = Command::new(engine);
    if matches!(profile, Profile::Archive | Profile::Resume) {
        command.arg("--session-dir").arg(home.join("history"));
    } else {
        command.arg("--no-session");
    }
    if profile == Profile::Resume {
        // Never --restore (which can replay unfinished work) or --continue
        // (which chooses a file). Only the staged immutable snapshot is eligible.
        command
            .arg("--resume")
            .arg(home.join(format!("history/cataly_{session}.jsonl")));
    } else {
        command.arg("--session-id").arg(session);
    }
    if profile == Profile::Draft {
        command.args(["--tools", "write"]);
    }
    command
        .current_dir(home.join("workspace"))
        .env_clear()
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C.UTF-8")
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

#[cfg(test)]
mod tests;
