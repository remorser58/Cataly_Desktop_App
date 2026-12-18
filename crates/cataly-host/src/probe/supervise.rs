//! Bounded single-process supervision of a live `omp --mode rpc-ui` probe.
//!
//! Every byte read is capped, the whole exchange (write, drain and wait) runs
//! under one absolute deadline, and group signals are only sent
//! while the host still owns an unreaped leader.

#[cfg(target_os = "linux")]
use std::io::ErrorKind;
use std::process::Stdio;
use std::time::Duration;

use rustix::io::Errno;
use rustix::process::{Pid, Signal as OsSignal, kill_process_group};
#[cfg(target_os = "linux")]
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::{Instant, timeout, timeout_at};

use super::Failure;
#[cfg(target_os = "linux")]
use super::Review;
#[cfg(target_os = "macos")]
use super::Stage;
use crate::MAX_FRAME_BYTES;
use crate::rpc::{self, Expected, Signal};

const CLEANUP_BUDGET: Duration = Duration::from_secs(1);

// --offline still performs catalog and local provider discovery. Only the
// launcher and the engine inherit this irreversible filter.
#[cfg(target_os = "linux")]
pub(super) fn restrict_sockets() -> Result<(), seccompiler::Error> {
    let nonlocal = SeccompCondition::new(
        0,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::Ne,
        libc::AF_UNIX as u64,
    )?;
    let filter: BpfProgram = SeccompFilter::new(
        [
            (libc::SYS_socket, vec![SeccompRule::new(vec![nonlocal])?]),
            (libc::SYS_io_uring_setup, vec![]),
        ]
        .into(),
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EPERM as u32),
        std::env::consts::ARCH.try_into()?,
    )?
    .try_into()?;
    seccompiler::apply_filter(&filter)
}

// OMP's Tokio signal driver requires an anonymous Unix socketpair. It
// creates both ends internally; no inherited socket or service is needed.
#[cfg(target_os = "linux")]
pub(super) fn deny_new_sockets() -> Result<(), seccompiler::Error> {
    let nonlocal = SeccompCondition::new(
        0,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::Ne,
        libc::AF_UNIX as u64,
    )?;
    let filter: BpfProgram = SeccompFilter::new(
        [
            (libc::SYS_socket, vec![]),
            (
                libc::SYS_socketpair,
                vec![SeccompRule::new(vec![nonlocal])?],
            ),
            (libc::SYS_connect, vec![]),
            (libc::SYS_bind, vec![]),
            (libc::SYS_listen, vec![]),
            (libc::SYS_pidfd_getfd, vec![]),
            (libc::SYS_io_uring_setup, vec![]),
        ]
        .into(),
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EPERM as u32),
        std::env::consts::ARCH.try_into()?,
    )?
    .try_into()?;
    seccompiler::apply_filter(&filter)
}

#[cfg(target_os = "linux")]
#[test]
fn isolated_workspace_denies_local_sockets_too() {
    std::thread::spawn(|| {
        deny_new_sockets().unwrap();
        use std::io::{Read, Write};
        let (mut tx, mut rx) = std::os::unix::net::UnixStream::pair().unwrap();
        tx.write_all(b"x").unwrap();
        let mut b = [0];
        rx.read_exact(&mut b).unwrap();
        assert_eq!(b, [b'x']);
        assert_eq!(
            std::net::UdpSocket::bind("127.0.0.1:0")
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EPERM)
        );
        assert_eq!(
            std::os::unix::net::UnixDatagram::unbound()
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EPERM)
        );
    })
    .join()
    .unwrap();
}

// Read-only RPC never needs a second process. In particular a detached daemon
// can outlive its leader and recreate an already removed temporary home.
// clone3 passes a pointer, not inspectable flags: return ENOSYS so libc can
// fall back to clone for pthread_create. Never apply to the command probe.
#[cfg(target_os = "linux")]
pub(super) fn threads_only() -> Result<(), seccompiler::Error> {
    let process = SeccompCondition::new(
        0,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::MaskedEq(libc::CLONE_THREAD as u64),
        0,
    )?;
    let filter: BpfProgram = SeccompFilter::new(
        [
            (libc::SYS_clone, vec![SeccompRule::new(vec![process])?]),
            (libc::SYS_clone3, vec![]),
            #[cfg(target_arch = "x86_64")]
            (libc::SYS_fork, vec![]),
            #[cfg(target_arch = "x86_64")]
            (libc::SYS_vfork, vec![]),
        ]
        .into(),
        SeccompAction::Allow,
        SeccompAction::Errno(libc::ENOSYS as u32),
        std::env::consts::ARCH.try_into()?,
    )?
    .try_into()?;
    seccompiler::apply_filter(&filter)
}

#[cfg(target_os = "linux")]
#[test]
fn read_only_worker_can_start_threads_but_not_a_daemon() {
    std::thread::spawn(|| {
        threads_only().unwrap();
        assert_eq!(std::thread::spawn(|| 42).join().unwrap(), 42);
        let denied = std::process::Command::new("/bin/true")
            .status()
            .unwrap_err();
        assert_eq!(denied.raw_os_error(), Some(libc::ENOSYS));
    })
    .join()
    .unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn probe_filter_rejects_ip_sockets_without_restricting_the_caller() {
    use std::net::UdpSocket;
    std::thread::spawn(|| {
        restrict_sockets().unwrap();
        for addr in ["127.0.0.1:0", "[::1]:0"] {
            assert_eq!(
                UdpSocket::bind(addr).unwrap_err().raw_os_error(),
                Some(libc::EPERM)
            );
        }
        std::os::unix::net::UnixDatagram::unbound().unwrap();
    })
    .join()
    .unwrap();
    UdpSocket::bind("127.0.0.1:0").unwrap();
}

#[cfg(target_os = "linux")]
fn launch(mut command: Command) -> Result<Child, Failure> {
    let runtime = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .spawn(move || {
            restrict_sockets().map_err(|_| Failure::Isolation)?;
            let _guard = runtime.enter();
            command.spawn().map_err(|error| match error.kind() {
                ErrorKind::NotFound => Failure::Missing,
                _ => Failure::Spawn,
            })
        })
        .map_err(|_| Failure::Spawn)?
        .join()
        .map_err(|_| Failure::Spawn)?
}

pub(super) fn piped(mut command: Command) -> Command {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    command
}

pub(super) async fn run(
    command: Command,
    session: &str,
    budget: Duration,
    #[cfg(target_os = "linux")] mut review: Option<&mut Review>,
    #[cfg(target_os = "macos")] stage: &mut Stage,
) -> Result<(), Failure> {
    #[cfg(target_os = "macos")]
    {
        *stage = Stage::Confinement;
    }
    let deadline = Instant::now()
        .checked_add(budget)
        .ok_or(Failure::Deadline)?;
    let result = async {
        #[cfg(target_os = "linux")]
        let mut child = launch(piped(command))?;
        #[cfg(target_os = "macos")]
        let mut child = piped(command).spawn().map_err(|_| Failure::Isolation)?;
        let result = supervise(
            &mut child,
            session,
            deadline,
            #[cfg(target_os = "linux")]
            review.as_deref_mut(),
            #[cfg(target_os = "macos")]
            stage,
        )
        .await;
        if result.is_err() {
            cleanup(&mut child).await?;
        }
        result
    }
    .await;
    #[cfg(target_os = "linux")]
    if let Some(review) = review {
        review.check.disconnect();
        if result.is_ok() && review.check.snapshot().storage == cataly_core::Storage::Failed {
            return Err(Failure::Storage);
        }
        if result.is_ok() && !review.check.verified() {
            return Err(Failure::Cancellation);
        }
    }
    result
}

async fn supervise(
    child: &mut Child,
    session: &str,
    deadline: Instant,
    #[cfg(target_os = "linux")] review: Option<&mut Review>,
    #[cfg(target_os = "macos")] stage: &mut Stage,
) -> Result<(), Failure> {
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(Failure::Spawn);
    };
    timeout_at(
        deadline,
        exchange(
            stdin,
            stdout,
            session,
            deadline,
            #[cfg(target_os = "linux")]
            review,
            #[cfg(target_os = "macos")]
            stage,
        ),
    )
    .await
    .map_err(|_| Failure::Deadline)??;
    wait_success(child, deadline).await
}

pub(super) async fn wait_success(child: &mut Child, deadline: Instant) -> Result<(), Failure> {
    let status = timeout_at(deadline, child.wait())
        .await
        .map_err(|_| Failure::Deadline)?
        .map_err(|_| Failure::Io)?;
    if status.success() {
        Ok(())
    } else {
        Err(Failure::Exit)
    }
}

async fn exchange(
    stdin: ChildStdin,
    stdout: ChildStdout,
    session: &str,
    deadline: Instant,
    #[cfg(target_os = "linux")] mut review: Option<&mut Review>,
    #[cfg(target_os = "macos")] stage: &mut Stage,
) -> Result<(), Failure> {
    let mut stdin = Some(stdin);
    let mut requested = false;
    let mut reader = BufReader::new(stdout);
    #[cfg(target_os = "macos")]
    {
        expect_marker(&mut reader, super::darwin::CONFINED).await?;
        // The caller retains this progress even when the deadline drops the exchange.
        *stage = Stage::Ready;
    }
    let mut line = Vec::new();
    let mut answered = false;
    loop {
        // An always-readable pipe may never yield Pending; check the clock explicitly.
        if Instant::now() >= deadline {
            return Err(Failure::Deadline);
        }
        line.clear();
        if !read_frame(&mut reader, &mut line).await? {
            return if answered {
                Ok(())
            } else {
                Err(Failure::Protocol)
            };
        }
        #[cfg(target_os = "macos")]
        let expected = Expected::Probe("probe");
        #[cfg(target_os = "linux")]
        let expected = if answered && review.is_some() {
            Expected::Cancellation
        } else {
            Expected::Probe("probe")
        };
        match rpc::decode(&line, session, expected) {
            Ok(Signal::Ready) if !requested => {
                #[cfg(target_os = "macos")]
                {
                    *stage = Stage::State;
                }
                stdin
                    .as_mut()
                    .ok_or(Failure::Protocol)?
                    .write_all(rpc::GET_STATE)
                    .await
                    .map_err(|_| Failure::Io)?;
                requested = true;
                #[cfg(target_os = "linux")]
                if review.is_some() {
                    continue;
                }
                drop(stdin.take());
            }
            Ok(Signal::Session) if requested && !answered => {
                answered = true;
                #[cfg(target_os = "macos")]
                {
                    *stage = Stage::Shutdown;
                }
                #[cfg(target_os = "linux")]
                if let Some(review) = review.as_deref_mut() {
                    let mut pipe = stdin.take().ok_or(Failure::Protocol)?;
                    if !review.begin(session) {
                        return Err(Failure::Denied);
                    }
                    // No retry even on a partial write. Closing stdin does not
                    // confirm cancellation: drain both correlated responses.
                    pipe.write_all(rpc::CANCEL_PAIR)
                        .await
                        .map_err(|_| Failure::Io)?;
                }
            }
            Ok(Signal::Ignore) if requested => {}
            Ok(Signal::StorageFailed) => {
                #[cfg(target_os = "linux")]
                if let Some(review) = review.as_deref_mut() {
                    review.check.storage_failed();
                    if review.check.started() {
                        // The pair is already sent. Drain both replies even if
                        // storage failed first; neither action can be replayed.
                        continue;
                    }
                }
                return Err(Failure::Storage);
            }
            #[cfg(target_os = "linux")]
            Ok(signal) if answered => {
                let check = &mut review.as_deref_mut().ok_or(Failure::Protocol)?.check;
                let accepted = match signal {
                    Signal::AbortReply(ok) => check.abort_reply(ok),
                    Signal::Finished(result) => check.command_reply(Some(result)),
                    Signal::Unresolved => check.command_reply(None),
                    _ => false,
                };
                if !accepted {
                    return Err(Failure::Protocol);
                }
            }
            _ => return Err(Failure::Protocol),
        }
    }
}

// Consume exactly the worker's confinement marker, retaining a coalesced RPC
// frame in the same reader. The caller owns the absolute startup deadline.
pub(super) async fn expect_marker(
    reader: &mut BufReader<ChildStdout>,
    mut expected: &[u8],
) -> Result<(), Failure> {
    while !expected.is_empty() {
        let bytes = reader.fill_buf().await.map_err(|_| Failure::Isolation)?;
        let n = bytes.len().min(expected.len());
        if n == 0 || bytes[..n] != expected[..n] {
            return Err(Failure::Isolation);
        }
        reader.consume(n);
        expected = &expected[n..];
    }
    Ok(())
}

// read_until is cancellation safe: a control event may interrupt a partial
// frame. Charge the bytes already retained against the same physical limit.
pub(super) async fn read_frame(
    reader: &mut BufReader<ChildStdout>,
    line: &mut Vec<u8>,
) -> Result<bool, Failure> {
    let remaining = MAX_FRAME_BYTES - line.len() as u64;
    (&mut *reader)
        .take(remaining)
        .read_until(b'\n', line)
        .await
        .map_err(|_| Failure::Io)?;
    if line.is_empty() || line.last() == Some(&b'\n') {
        Ok(!line.is_empty())
    } else if line.len() as u64 == MAX_FRAME_BYTES {
        Err(Failure::Oversize)
    } else {
        Err(Failure::Truncated)
    }
}

pub(super) async fn cleanup(child: &mut Child) -> Result<(), Failure> {
    let mut result = Ok(());
    // tokio clears `id()` once the leader is reaped; until then its PID, and
    // therefore the process group id, cannot be recycled.
    if let Some(raw) = child.id() {
        let killed = match i32::try_from(raw).ok().and_then(Pid::from_raw) {
            Some(group) => match kill_process_group(group, OsSignal::KILL) {
                Ok(()) => true,
                Err(errno) => errno == Errno::SRCH,
            },
            None => false,
        };
        if !killed {
            result = Err(Failure::Cleanup);
            let _ = child.start_kill();
        }
    }
    match timeout(CLEANUP_BUDGET, child.wait()).await {
        Ok(Ok(_)) => result,
        _ => Err(Failure::Cleanup),
    }
}
