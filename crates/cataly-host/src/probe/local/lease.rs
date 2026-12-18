//! The only process allowed to remove a home is the one that created it.
//! The controller owns the lifeline. Before exec, the bootstrap transfers
//! its own kernel handle; it remains valid across exec, unlike a numeric PID.
use super::{Failure, SUPERVISORS};
use rustix::{
    net::{
        self, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
        SendAncillaryMessage, SendFlags,
    },
    process::{self, PidfdFlags, Signal},
};
use std::{
    io::{self, Read, Write},
    net::TcpListener,
    os::{
        fd::OwnedFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    task::Poll,
    time::Duration,
};
use std::{
    io::{IoSlice, IoSliceMut},
    mem::MaybeUninit,
    os::fd::AsFd,
};

pub(super) fn register() -> io::Result<()> {
    let pid = process::pidfd_open(process::getpid(), PidfdFlags::empty())?;
    let fds = [pid.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !control.push(SendAncillaryMessage::ScmRights(&fds))
        || net::sendmsg(
            io::stderr(),
            &[IoSlice::new(b"P")],
            &mut control,
            SendFlags::NOSIGNAL,
        )? != 1
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut ack = [0];
    rustix::io::read(io::stderr(), &mut ack)?;
    if ack != *b"K" {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn worker_handle(home: &Path) -> io::Result<Option<OwnedFd>> {
    use std::os::{fd::AsRawFd, unix::fs::MetadataExt};
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1), ScmCredentials(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let mut marker = [0];
    let result = net::recvmsg(
        io::stdout(),
        &mut [IoSliceMut::new(&mut marker)],
        &mut control,
        RecvFlags::CMSG_CLOEXEC,
    )?;
    if result.bytes == 0 || marker != *b"P" {
        return Ok(None);
    }
    let mut sender = None;
    let mut handle = None;
    for message in control.drain() {
        match message {
            RecvAncillaryMessage::ScmCredentials(cred) if cred.uid == process::geteuid() => {
                sender = Some(cred.pid)
            }
            RecvAncillaryMessage::ScmRights(mut fds) if handle.is_none() => {
                handle = fds.next();
                if fds.next().is_some() {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            }
            _ => return Err(io::ErrorKind::PermissionDenied.into()),
        }
    }
    sender.ok_or(io::ErrorKind::PermissionDenied)?;
    let handle = handle.ok_or(io::ErrorKind::InvalidData)?;
    // Sandlock proxies sendmsg, so the transport credential identifies the
    // same-user supervisor, not the worker. Before acknowledging, require
    // our exact bootstrap executable in the home created by this owner.
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", handle.as_raw_fd()))?;
    let pid = info
        .lines()
        .find_map(|line| line.strip_prefix("Pid:"))
        .and_then(|s| s.trim().parse::<i32>().ok());
    let pid = pid
        .filter(|pid| *pid > 1)
        .ok_or(io::ErrorKind::PermissionDenied)?;
    let identity = |path: &Path| -> io::Result<_> {
        let meta = std::fs::metadata(path)?;
        Ok((meta.dev(), meta.ino()))
    };
    if identity(Path::new(&format!("/proc/{pid}/exe")))? != identity(Path::new("/proc/self/exe"))?
        || identity(Path::new(&format!("/proc/{pid}/cwd")))? != identity(home)?
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    net::send(io::stdout(), b"K", SendFlags::NOSIGNAL)?;
    Ok(Some(handle))
}

pub(crate) fn own_home() -> io::Result<()> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let home =
        crate::probe::private_home().map_err(|_| io::Error::other("cannot create private home"))?;
    let mut life = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    net::sockopt::set_socket_passcred(io::stdout(), true)?;
    writeln!(life, "{}", home.path().display())?;
    let output = io::stdout();
    let mut ready = [
        PollFd::new(&life, PollFlags::IN),
        PollFd::new(&output, PollFlags::IN),
    ];
    poll(&mut ready, None)?;
    if !ready[0].revents().is_empty() {
        return home.close();
    }
    // Nothing is ever sent to OMP until this handoff has succeeded.
    let worker = worker_handle(home.path())?;
    // Bound diagnostic memory without allowing a noisy worker to block
    // on stderr or keep a dead controller's permission alive.
    loop {
        poll(&mut ready, None)?;
        if !ready[0].revents().is_empty() {
            break;
        }
        if rustix::io::read(&output, &mut [0u8; 4096])? == 0 {
            io::copy(&mut life, &mut io::sink())?;
            break;
        }
    }
    if let Some(worker) = worker {
        let mut fds = [PollFd::new(&worker, PollFlags::IN)];
        if poll(&mut fds, Some(&Timespec::default()))? == 0 {
            match process::pidfd_send_signal(&worker, Signal::KILL) {
                Ok(()) | Err(rustix::io::Errno::SRCH) => {}
                Err(err) => return Err(err.into()),
            }
            if poll(
                &mut fds,
                Some(&Timespec {
                    tv_sec: 2,
                    tv_nsec: 0,
                }),
            )? == 0
            {
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
    }
    home.close()
}

// Borrowed filesystem operations must finish before the lease can close. Hand
// off the scheduler core on desktop; the standalone CLI owns its sole thread.
pub(super) fn blocking<T>(work: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    if Handle::current().runtime_flavor() == RuntimeFlavor::MultiThread {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}

pub(super) async fn with_home<T>(
    listener: TcpListener,
    run: impl AsyncFnOnce(&Path, Stdio, TcpListener) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let pin = listener.try_clone().map_err(|_| Failure::Io)?;
    with_guard(
        Stdio::from(OwnedFd::from(pin)),
        async move |home, worker| run(home, worker, listener).await,
    )
    .await
}

pub(super) async fn with_guard<T>(
    pin: Stdio,
    run: impl AsyncFnOnce(&Path, Stdio) -> Result<T, Failure>,
) -> Result<T, Failure> {
    use tokio::{runtime::Handle, task::spawn_blocking};

    let (guard, home) = spawn_blocking(move || start(pin))
        .await
        .map_err(|_| Failure::Cleanup)??;

    // The host joins this task, never aborts it. Catch a panicking runner and
    // drop its future (including child handles) before closing the lifeline.
    let result = {
        let mut turn = std::pin::pin!(async move {
            let home = home?;
            run(&home.path, home.worker).await
        });
        std::future::poll_fn(|cx| {
            catch_unwind(AssertUnwindSafe(|| turn.as_mut().poll(cx)))
                .unwrap_or(Poll::Ready(Err(Failure::Cleanup)))
        })
        .await
    };
    spawn_blocking(move || {
        guard.close(|| Handle::current().block_on(crate::probe::reap_descendants()))
    })
    .await
    .map_err(|_| Failure::Cleanup)??;
    result
}

struct Guard {
    life: UnixStream,
    owner: Child,
}

struct Home {
    path: PathBuf,
    worker: Stdio,
}

// Once the owner is counted, even a failed handshake must return its guard.
fn start(pin: Stdio) -> Result<(Guard, Result<Home, Failure>), Failure> {
    let (life, peer) = UnixStream::pair().map_err(|_| Failure::Io)?;
    life.set_read_timeout(Some(Duration::from_secs(3)))
        .map_err(|_| Failure::Io)?;
    let (output, worker) = UnixStream::pair().map_err(|_| Failure::Io)?;
    let owner = {
        let mut count = SUPERVISORS.lock().map_err(|_| Failure::Cleanup)?;
        let child = Command::new("/proc/self/exe")
            .arg("own-review-home")
            .env_clear()
            .current_dir("/")
            .process_group(0)
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .stdout(Stdio::from(OwnedFd::from(output)))
            .stderr(pin)
            .spawn()
            .map_err(|_| Failure::Spawn)?;
        *count += 1;
        child
    };
    let home = catch_unwind(|| {
        use std::io::BufRead;
        let mut name = String::new();
        io::BufReader::new((&life).take(96))
            .read_line(&mut name)
            .map_err(|_| Failure::Profile)?;
        if name.pop() != Some('\n')
            || Path::new(&name).parent() != Some(Path::new("/tmp"))
            || !name.starts_with("/tmp/cataly-probe-")
        {
            return Err(Failure::Profile);
        }
        Ok(Home {
            path: PathBuf::from(name),
            worker: Stdio::from(OwnedFd::from(worker)),
        })
    })
    .unwrap_or(Err(Failure::Cleanup));
    Ok((Guard { life, owner }, home))
}

impl Guard {
    fn close(mut self, reap: impl FnOnce() -> Result<(), Failure>) -> Result<(), Failure> {
        drop(self.life);
        let cleanup = self.owner.wait().is_ok_and(|status| status.success());
        let mut count = SUPERVISORS.lock().map_err(|_| Failure::Cleanup)?;
        *count -= 1;
        if *count == 0 {
            // Fence the entire final wait(-1) against concurrent owner spawns.
            reap()?;
        }
        if !cleanup {
            return Err(Failure::Cleanup);
        }
        Ok(())
    }
}
