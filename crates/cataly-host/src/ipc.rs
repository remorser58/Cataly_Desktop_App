//! Each private socket is bound to a single role before reading any request.

pub(super) mod capabilities;
pub(crate) mod windows;
use crate::{probe, project::Project};
use cataly_protocol::{self as wire, Fault, HostRole, Reply, Request};
use std::io::{self, ErrorKind};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub(super) enum Role<'a> {
    Files,
    #[cfg(any(target_os = "linux", feature = "macos-probe"))]
    Engine(&'a Path, Option<&'a Path>),
    #[cfg(any(target_os = "linux", feature = "macos-probe"))]
    Sessions(&'a Path),
    #[cfg(any(target_os = "linux", feature = "macos-probe"))]
    Workspace(&'a Path),
    #[cfg(target_os = "linux")]
    Local(probe::local::Target, &'a Path),
    Recovery(&'a Path),
}

fn private_stream(fd: impl AsFd) -> io::Result<UnixStream> {
    // Both descriptors must be close-on-exec and connected anonymous streams.
    let channel = UnixStream::from(fd.as_fd().try_clone_to_owned()?);
    if rustix::net::sockopt::socket_type(&channel)? != rustix::net::SocketType::STREAM
        || !channel.peer_addr()?.is_unnamed()
        || !channel.local_addr()?.is_unnamed()
    {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(channel)
}

// Darwin does not promise distinct inode numbers for socketpair endpoints.
// Duplicates share O_NONBLOCK. Before negotiating or writing any bytes,
// require the hint writer to be nonblocking and control to remain blocking.
// The launcher owns no copies of the inherited ends after spawn.
#[cfg(any(test, all(target_os = "macos", feature = "macos-probe")))]
fn independent_hint(control: &UnixStream, output: UnixStream) -> io::Result<Option<UnixStream>> {
    use rustix::fs::{OFlags, fcntl_getfl};
    let nonblocking = |stream: &UnixStream| -> io::Result<bool> {
        Ok(fcntl_getfl(stream)?.contains(OFlags::NONBLOCK))
    };
    if nonblocking(control)? {
        return Err(ErrorKind::InvalidInput.into());
    }
    if !nonblocking(&output)? {
        output.set_nonblocking(true)?;
        if nonblocking(control)? {
            control.set_nonblocking(false)?;
            return Ok(None);
        }
        if !nonblocking(&output)? {
            return Err(ErrorKind::InvalidData.into());
        }
    }
    Ok(Some(output))
}

pub(super) fn serve(role: Role<'_>, connect: bool) -> io::Result<()> {
    let channel = private_stream(io::stdin())?;
    let open = |kind, hints, standby| {
        if connect {
            let mut frame = wire::Deadline::idle(&channel, Duration::from_secs(5));
            wire::accept(&mut frame, kind, hints, standby)?;
        }
        Ok::<_, io::Error>(())
    };
    #[cfg(target_os = "linux")]
    let hint_channel = || -> io::Result<_> {
        let control = rustix::fs::fstat(&channel)?;
        let hints = private_stream(io::stdout()).ok().filter(|fd| {
            rustix::fs::fstat(fd)
                .is_ok_and(|s| (s.st_dev, s.st_ino) != (control.st_dev, control.st_ino))
        });
        Ok((control, hints))
    };
    match role {
        Role::Recovery(dir) => {
            open(HostRole::Recovery, false, false)?;
            let startup = probe::local::recovery(dir);
            let rows = startup.as_deref().map_err(|&fault| fault);
            serve_requests(&channel, |request, _| match request {
                Request::Recovery => Ok(Reply::Recovery(
                    rows?.iter().map(|row| row.record.clone()).collect(),
                )),
                Request::RecordDetail { session, kind } => {
                    probe::local::record_detail(rows?, session, kind).map(Reply::RecordDetail)
                }
                _ => Err(Fault::Denied),
            })
        }
        #[cfg(any(target_os = "linux", feature = "macos-probe"))]
        Role::Engine(engine, receipt) => {
            open(HostRole::Engine, false, false)?;
            let mut channel = channel;
            probe::desktop(engine, &mut channel, receipt)
        }
        #[cfg(any(target_os = "linux", feature = "macos-probe"))]
        Role::Sessions(engine) | Role::Workspace(engine) => {
            let workspace = matches!(role, Role::Workspace(_));
            let kind = if workspace {
                HostRole::Workspace
            } else {
                HostRole::Sessions
            };
            #[cfg(target_os = "linux")]
            let hints = hint_channel()?.1;
            #[cfg(target_os = "macos")]
            let hints = match private_stream(io::stdout()) {
                Ok(output) => independent_hint(&channel, output)?,
                Err(_) => None,
            };
            #[cfg(target_os = "macos")]
            if let Some(socket) = &hints {
                rustix::net::sockopt::set_socket_nosigpipe(socket, true)?;
            }
            open(kind, hints.is_some(), false)?;
            probe::sessions::serve(engine, &channel, hints, workspace)
        }
        #[cfg(target_os = "linux")]
        Role::Local(target, records) => {
            let (control, hints) = hint_channel()?;
            let hints = hints.ok_or(ErrorKind::PermissionDenied)?;
            let spare = private_stream(io::stderr()).ok();
            if let Some(fd) = &spare {
                let auxiliary = rustix::fs::fstat(fd)?;
                let output = rustix::fs::fstat(&hints)?;
                let peer = rustix::net::sockopt::socket_peercred(&channel)?;
                if [control, output]
                    .iter()
                    .any(|s| (s.st_dev, s.st_ino) == (auxiliary.st_dev, auxiliary.st_ino))
                    || rustix::net::sockopt::socket_peercred(fd)? != peer
                    || rustix::net::sockopt::socket_peercred(&hints)? != peer
                {
                    return Err(ErrorKind::PermissionDenied.into());
                }
                // Logging and panics must never share the backup channel.
                rustix::stdio::dup2_stderr(
                    std::fs::File::options().write(true).open("/dev/null")?,
                )?;
            }
            let kind = if target.archive.is_some() {
                HostRole::LocalHistory
            } else {
                HostRole::Local
            };
            open(kind, true, spare.is_some())?;
            probe::local::serve(target, records, &channel, hints, spare)
        }
        Role::Files => {
            open(HostRole::Files, false, false)?;
            let mut views = windows::Windows::new(HostRole::Files);
            serve_requests(&channel, |request, id| {
                views.dispatch(request, id, |current, _, request| match request {
                    // Not part of the shared project operations: a model host
                    // or recovery viewer cannot import another hub's data.
                    Request::HubSnapshot { area, path } => {
                        probe::hub::snapshot(area, Path::new(&path)).map(Reply::HubSnapshot)
                    }
                    request => files(current, request, id),
                })
            })
        }
    }
}

#[cfg(any(target_os = "linux", feature = "macos-probe"))]
pub(crate) fn capacity(jobs: u32, occupied: bool) -> Result<usize, Fault> {
    if occupied {
        return Err(Fault::Busy);
    }
    if !(1..=wire::SESSION_CAPACITY as u32).contains(&jobs) {
        return Err(Fault::Capacity);
    }
    Ok(jobs as usize)
}

pub(crate) fn serve_requests(
    channel: &UnixStream,
    dispatch: impl FnMut(Request, u64) -> Result<Reply, Fault>,
) -> io::Result<()> {
    serve_from(channel, 1, dispatch)
}

pub(crate) fn serve_from(
    channel: &UnixStream,
    first: u64,
    mut dispatch: impl FnMut(Request, u64) -> Result<Reply, Fault>,
) -> io::Result<()> {
    for id in first..=u64::MAX {
        let mut frame = wire::Deadline::idle(channel, Duration::from_secs(5));
        let request = match wire::receive(&mut frame, id) {
            Ok(r) => r,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        };
        let reply = dispatch(request, id).unwrap_or_else(Reply::Error);
        wire::respond(&mut frame, id, reply)?;
    }
    Ok(())
}

pub(crate) fn files(
    current: &mut Option<Project>,
    request: Request,
    id: u64,
) -> Result<Reply, Fault> {
    match request {
        Request::Open { path } => {
            let mut next = Project::open(&path)?;
            let listing = next.list("")?;
            *current = Some(next);
            Ok(listing)
        }
        Request::List { dir } => current.as_mut().ok_or(Fault::Denied)?.list(&dir),
        Request::DirectoryPage { dir, cursor } => current
            .as_mut()
            .ok_or(Fault::Denied)?
            .directory_page(dir, cursor, id),
        Request::CloseDirectory { cursor } => current
            .as_mut()
            .ok_or(Fault::Denied)?
            .close_directory(cursor),
        Request::RecoverReview { path } => {
            let text = probe::local::recover(Path::new(&path))?;
            Ok(Reply::Preview {
                path,
                offset: 0,
                total: text.len() as u64,
                cursor: id,
                text,
            })
        }
        Request::Baseline { paths } => current.as_mut().ok_or(Fault::Denied)?.baseline(paths, id),
        Request::Compare { baseline } => {
            current.as_mut().ok_or(Fault::Denied)?.compare(baseline, id)
        }
        Request::ReadReview {
            revision,
            index,
            side,
        } => current
            .as_ref()
            .ok_or(Fault::Denied)?
            .read_review(revision, index, side, id),
        Request::PrepareReview {
            revision,
            indices,
            instruction,
        } => current
            .as_mut()
            .ok_or(Fault::Denied)?
            .prepare_review(revision, indices, &instruction),
        Request::VerifyReview { revision, sha256 } => current
            .as_ref()
            .ok_or(Fault::Denied)?
            .verify_review(revision, sha256),
        Request::ReleaseReview { baseline } => current
            .as_mut()
            .ok_or(Fault::Denied)?
            .release_review(baseline),
        Request::Preview { path } => current.as_mut().ok_or(Fault::Denied)?.preview(&path, id),
        Request::Page { cursor, forward } => current
            .as_mut()
            .ok_or(Fault::Denied)?
            .turn(cursor, forward, id),
        _ => Err(Fault::Denied),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn duplicated_hint_restores_control_and_a_distinct_writer_is_nonblocking() {
        use rustix::fs::{OFlags, fcntl_getfl};
        use std::io::{Read, Write};
        let (control, mut client) = UnixStream::pair().unwrap();
        assert!(
            independent_hint(&control, control.try_clone().unwrap())
                .unwrap()
                .is_none()
        );
        assert!(!fcntl_getfl(&control).unwrap().contains(OFlags::NONBLOCK));
        let (output, mut receiver) = UnixStream::pair().unwrap();
        let mut hint = independent_hint(&control, output).unwrap().unwrap();
        assert!(fcntl_getfl(&hint).unwrap().contains(OFlags::NONBLOCK));
        assert!(!fcntl_getfl(&receiver).unwrap().contains(OFlags::NONBLOCK));
        hint = independent_hint(&control, hint).unwrap().unwrap();
        hint.write_all(&[wire::SESSION_CHANGE]).unwrap();
        wire::read_session_change(&mut receiver).unwrap();
        (&control).write_all(b"frame").unwrap();
        let mut bytes = [0; 5];
        client.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"frame");
        control.set_nonblocking(true).unwrap();
        assert_eq!(
            independent_hint(&control, hint).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }

    #[test]
    fn preview_is_local_bounded_and_lossless() {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().canonicalize().unwrap();
        let root = directory.join("한글 폴더");
        fs::create_dir(&root).unwrap();
        let source = "\t한글 e\u{301}  \r\n\n  ";
        fs::write(root.join("file.txt"), source).unwrap();
        fs::write(root.join("nul"), b"a\0b").unwrap();
        fs::write(root.join("line"), vec![b'z'; 4097]).unwrap();
        symlink("..", root.join("up")).unwrap();
        let mut project = None;
        let open = Request::Open {
            path: directory.to_str().unwrap().into(),
        };
        files(&mut project, open, 1).unwrap();
        assert!(files(&mut project, Request::Check, 2).is_err());
        let mut project = project.unwrap();
        let Reply::Listing {
            entries, partial, ..
        } = project.list("한글 폴더").unwrap()
        else {
            panic!()
        };
        assert!(partial && !entries.iter().any(|e| e.name == "up"));
        let Reply::Preview { text, .. } = project.preview("한글 폴더/file.txt", 3).unwrap()
        else {
            panic!()
        };
        assert_eq!(text, source);
        assert_eq!(
            project.preview("한글 폴더/nul", 4).unwrap_err(),
            Fault::NotText
        );
        assert_eq!(
            project.preview("한글 폴더/line", 5).unwrap_err(),
            Fault::TooLarge
        );
        for path in [
            "한글 폴더/up/한글 폴더/file.txt",
            "/etc/passwd",
            "../escape",
            "./other",
            "a//b",
            "a\nfile",
        ] {
            assert!(project.preview(path, 6).is_err());
        }
    }

    #[test]
    fn root_swap_never_exposes_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("root");
        fs::create_dir(&root).unwrap();
        let mut project = Project::open(root.to_str().unwrap()).unwrap();
        fs::rename(&root, dir.path().join("old")).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), "replacement").unwrap();
        assert_eq!(project.preview("file", 1).unwrap_err(), Fault::Changed);
    }
}
