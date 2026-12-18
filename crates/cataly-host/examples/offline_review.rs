//! An isolated, model-free walkthrough using the shared files host.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "the files host requires Linux or macOS",
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() -> std::io::Result<()> {
    use cataly_protocol::{Fault, HostLaunch, Reply, Request, ReviewSide};
    use std::{
        fs,
        io::{self, Write},
        os::unix::fs::symlink,
        path::Path,
    };

    let mut args = std::env::args_os().skip(1);
    let (Some(host), None) = (
        args.next().filter(|arg| Path::new(arg).is_absolute()),
        args.next(),
    ) else {
        return Err(io::Error::other(
            "expected one absolute host executable path",
        ));
    };

    // Resolve the trusted temporary parent only, never paths inside the project.
    let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
    let root = dir.path();
    fs::create_dir(root.join("notes"))?;
    let name = "notes/demo.txt";
    let file = root.join(name);
    fs::write(&file, "제목\r\n첫 번째 줄\r\n")?;
    symlink("notes", root.join("alias"))?;
    symlink(name, root.join("shortcut.txt"))?;
    let path = root
        .to_str()
        .ok_or_else(|| io::Error::other("temporary path is not UTF-8"))?
        .to_owned();

    let mut host = HostLaunch::Files.spawn(Path::new(&host))?;
    let mut out = io::stdout().lock();
    let unexpected = |step: &str, reply| match reply {
        Reply::Error(fault) => io::Error::other(format!("{step} returned {fault:?}")),
        _ => io::Error::other(format!("{step} returned an unexpected reply")),
    };

    let demo = (|| -> io::Result<()> {
        let connection = &mut host.connection;
        connection.negotiate()?;
        match connection.call(Request::Open { path })? {
            Reply::Listing { .. } => {}
            reply => return Err(unexpected("Open", reply)),
        }
        // Even an in-project target cannot be reached through a link.
        for path in ["alias/demo.txt", "shortcut.txt"] {
            match connection.call(Request::Preview { path: path.into() })? {
                Reply::Error(Fault::Denied | Fault::InvalidPath) => {
                    writeln!(out, "Refused {path}")?
                }
                reply => return Err(unexpected("Preview through a symlink", reply)),
            }
        }
        let baseline = match connection.call(Request::Baseline {
            paths: vec![name.into()],
        })? {
            Reply::Review { baseline, .. } => baseline,
            reply => return Err(unexpected("Baseline", reply)),
        };
        writeln!(out, "Captured baseline for {name}")?;

        fs::write(&file, "제목\r\n두 번째 줄\r\n")?;
        let (revision, files) = match connection.call(Request::Compare { baseline })? {
            Reply::Review {
                revision, files, ..
            } => (revision, files),
            reply => return Err(unexpected("Compare", reply)),
        };
        let index = files
            .iter()
            .position(|entry| entry.path == name && entry.changed == Some(true))
            .ok_or_else(|| io::Error::other("comparison did not report the synthetic change"))?;
        let index = u32::try_from(index).map_err(io::Error::other)?;

        match connection.call(Request::ReadReview {
            revision,
            index,
            side: ReviewSide::Diff,
        })? {
            Reply::Preview { text, .. } => writeln!(out, "Diff for {name}\n{text}")?,
            reply => return Err(unexpected("ReadReview", reply)),
        }

        let sha256 = match connection.call(Request::PrepareReview {
            revision,
            indices: vec![index],
            instruction: "Review the changed Korean line and preserve CRLF line endings.".into(),
        })? {
            Reply::ReviewBundle {
                revision: prepared,
                sha256,
                ..
            } if prepared == revision => sha256,
            reply => return Err(unexpected("PrepareReview", reply)),
        };
        match connection.call(Request::VerifyReview { revision, sha256 })? {
            Reply::Verified => writeln!(out, "Verified the prepared review")?,
            reply => return Err(unexpected("VerifyReview", reply)),
        }

        fs::write(&file, "제목\r\n세 번째 줄\r\n")?;
        match connection.call(Request::VerifyReview { revision, sha256 })? {
            Reply::Error(Fault::Changed) => writeln!(out, "Detected the subsequent file change"),
            reply => Err(unexpected("VerifyReview after mutation", reply)),
        }?;
        match connection.call(Request::ReleaseReview { baseline })? {
            Reply::Released => writeln!(out, "Released the review"),
            reply => Err(unexpected("ReleaseReview", reply)),
        }
    })();
    let waited = host.shutdown();
    demo?;
    let status = waited?;
    if !status.success() {
        return Err(io::Error::other(format!("host exited with {status}")));
    }
    out.flush()
}
