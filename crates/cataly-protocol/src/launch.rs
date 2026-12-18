//! Private client bootstrap. No GUI dependency, listener, shell or PATH search.
use crate::{Connection, HostRole};
#[cfg(target_os = "linux")]
use std::fs::File;
use std::io::{self, ErrorKind};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// One private host per client, not per window. Paths must be absolute.
pub enum HostLaunch<'a> {
    Files,
    Engine {
        engine: &'a Path,
        receipt: Option<&'a Path>,
    },
    Sessions {
        engine: &'a Path,
    },
    Workspace {
        engine: &'a Path,
    },
    Recovery {
        records: &'a Path,
    },
    Local {
        guard: &'a Path,
        engine: &'a Path,
        port: &'a str,
        model: &'a str,
        records: &'a Path,
        keep_history: bool,
        standby: bool,
    },
}

/// No hidden supervisor. Close the sockets before waiting for the child, or
/// register it with the platform's child watcher. Dropping `Child` does not reap it.
#[must_use = "the caller must reap the host process"]
pub struct SpawnedHost {
    pub child: Child,
    pub connection: Connection,
    /// Wakeups only. Read with `read_session_change`, then request fresh state.
    pub hints: Option<UnixStream>,
    /// Only for one `Connection::resume` after losing an established primary.
    pub standby: Option<UnixStream>,
}

impl SpawnedHost {
    /// Close every channel before reaping. Run on a worker, **instead of** a
    /// platform child watcher. The returned status is not an operation result.
    ///
    /// Only the two read-only hosts may be killed after the grace period.
    /// A live host must finish its own worker cleanup and receipt writes.
    pub fn shutdown(self) -> io::Result<ExitStatus> {
        let Self {
            mut child,
            connection,
            hints,
            standby,
        } = self;
        let offline = matches!(
            connection.primary_role(),
            Some(HostRole::Files | HostRole::Recovery)
        );
        drop((connection, hints, standby));
        if offline {
            reap_reader(&mut child, Duration::from_secs(2))
        } else {
            child.wait()
        }
    }
}

// std::process offers no timed wait. Back off only while shutting down,
// without a persistent reaper thread or a timeout task per connection.
fn reap_reader(child: &mut Child, grace: Duration) -> io::Result<ExitStatus> {
    let start = Instant::now();
    let mut delay = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let remaining = grace.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            child.kill()?;
            return child.wait();
        }
        std::thread::sleep(delay.min(remaining));
        delay = (delay * 2).min(Duration::from_millis(32));
    }
}

fn absolute(path: &Path) -> io::Result<&Path> {
    path.is_absolute()
        .then_some(path)
        .ok_or(ErrorKind::InvalidInput.into())
}

#[cfg(target_os = "linux")]
fn executable(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    // O_PATH pins the inode without opening a device or waiting for a FIFO writer.
    let binary = File::options()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(absolute(path)?)?;
    let meta = binary.metadata()?;
    let owner = std::fs::metadata("/proc/self/exe")?;
    // Do not trust more writers than the running client. Cargo artifacts
    // under umask 002 may share the same writable developer group.
    if !meta.is_file()
        || meta.uid() != owner.uid()
        || meta.mode() & 0o6002 != 0
        || (meta.mode() & 0o020 != 0 && (meta.gid() != owner.gid() || owner.mode() & 0o020 == 0))
    {
        return Err(ErrorKind::PermissionDenied.into());
    }
    // Stdio remapping must not replace the descriptor used for exec.
    if binary.as_raw_fd() < 3 {
        binary.try_clone()
    } else {
        Ok(binary)
    }
}

/// Check a trusted local installation's path, not its signature or ACLs.
/// The installation must remain protected from replacement through exec.
#[cfg(target_os = "macos")]
pub fn trusted_executable(path: &Path) -> io::Result<&Path> {
    use std::path::{Component, PathBuf};
    let uid = rustix::process::geteuid().as_raw();

    // Darwin executes a pathname. Check each prefix before descending; never
    // canonicalize through a link chosen by a different account.
    let parent = absolute(path)?
        .parent()
        .ok_or(ErrorKind::PermissionDenied)?;
    let mut prefix = PathBuf::with_capacity(parent.as_os_str().len());
    for part in parent.components() {
        if part == Component::ParentDir {
            return Err(ErrorKind::PermissionDenied.into());
        }
        prefix.push(part);
        let dir = prefix.symlink_metadata()?;
        // A root-owned sticky temp directory can contain a private build
        // directory, but never take the executable directly from it.
        let sticky = dir.uid() == 0 && dir.mode() & 0o1000 != 0 && prefix != parent;
        if !dir.is_dir()
            || (dir.uid() != 0 && dir.uid() != uid)
            || (dir.mode() & 0o022 != 0 && !sticky)
        {
            return Err(ErrorKind::PermissionDenied.into());
        }
    }
    let file = path.symlink_metadata()?;
    if !file.is_file()
        || (file.uid() != 0 && file.uid() != uid)
        || file.mode() & 0o6022 != 0
        || file.mode() & 0o111 == 0
    {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(path)
}

fn channel(enabled: bool) -> io::Result<(Option<UnixStream>, Stdio)> {
    if !enabled {
        return Ok((None, Stdio::null()));
    }
    let (client, host) = UnixStream::pair()?;
    Ok((Some(client), Stdio::from(OwnedFd::from(host))))
}

impl HostLaunch<'_> {
    /// Supply a trusted installed host, never an executable named by the project.
    /// The first `negotiate` or `call` verifies the role and inherited channels.
    /// Spawn success alone is not readiness or permission to start work.
    ///
    /// Linux pins the host inode. macOS requires a link-free system or private
    /// build path and trusts root and the launching account through spawn.
    /// Mode checks do not verify ACLs or code signatures: use a trusted local
    /// installation with no additional writers and no concurrent replacement.
    pub fn spawn(self, host: &Path) -> io::Result<SpawnedHost> {
        let role = match self {
            Self::Files => HostRole::Files,
            Self::Recovery { .. } => HostRole::Recovery,
            Self::Engine { .. } => HostRole::Engine,
            Self::Sessions { .. } => HostRole::Sessions,
            Self::Workspace { .. } => HostRole::Workspace,
            Self::Local {
                keep_history: true, ..
            } => HostRole::LocalHistory,
            Self::Local { .. } => HostRole::Local,
        };
        role.check_platform()?;
        #[cfg(target_os = "macos")]
        if matches!(
            self,
            Self::Engine {
                receipt: Some(_),
                ..
            }
        ) {
            return Err(ErrorKind::Unsupported.into());
        }

        #[cfg(target_os = "linux")]
        let binary = executable(host)?;
        #[cfg(target_os = "linux")]
        let mut command = Command::new(format!("/proc/self/fd/{}", binary.as_raw_fd()));

        #[cfg(target_os = "macos")]
        let mut command = Command::new(trusted_executable(host)?);
        let (socket, peer) = UnixStream::pair()?;

        command.args(["connect", role.argument()]);
        match self {
            Self::Files => {}
            Self::Recovery { records } => {
                command.arg(absolute(records)?);
            }
            Self::Sessions { engine } | Self::Workspace { engine } => {
                command.arg(absolute(engine)?);
            }
            Self::Engine { engine, receipt } => {
                command.arg(absolute(engine)?);
                if let Some(path) = receipt {
                    command.arg(absolute(path)?);
                }
            }
            Self::Local {
                guard,
                engine,
                port,
                model,
                records,
                ..
            } => {
                command
                    .arg(absolute(guard)?)
                    .arg(absolute(engine)?)
                    .args([port, model])
                    .arg(absolute(records)?);
            }
        }
        let (hints, output) = channel(matches!(
            self,
            Self::Sessions { .. } | Self::Workspace { .. } | Self::Local { .. }
        ))?;
        let (standby, error) = channel(matches!(self, Self::Local { standby: true, .. }))?;
        let budget = Duration::from_secs(if role == HostRole::Engine { 14 } else { 5 });
        let connection =
            Connection::new(socket, role, budget).with_channels(hints.is_some(), standby.is_some());
        let child = command
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .stdout(output)
            .stderr(error)
            .spawn()?;
        Ok(SpawnedHost {
            child,
            connection,
            hints,
            standby,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_reader_is_terminated_and_reaped_after_grace() {
        use std::os::unix::process::ExitStatusExt;
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let status = reap_reader(&mut child, Duration::ZERO).unwrap();
        assert_eq!(status.signal(), Some(9));
        assert_eq!(child.try_wait().unwrap(), Some(status));
    }
}
