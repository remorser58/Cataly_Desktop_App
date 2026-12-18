//! Interactive local OMP conversations and separately approved one-shot operations.
#[cfg(not(target_os = "linux"))]
fn main() -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "local chat requires Linux",
    ))
}

#[cfg(target_os = "linux")]
#[path = "local_chat/mod.rs"]
mod local_chat;

#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    use cataly_core::valid_session;
    use cataly_protocol::{HostLaunch, MAX_DRAFT_FILES, SpawnedHost, valid_entry_id};
    use local_chat::Mode;
    use std::{
        ffi::OsStr,
        io::{self, IsTerminal},
        path::Path,
        time::Duration,
    };

    const USAGE: &str = "usage: local_chat /abs/host /abs/sandlock /abs/omp 11434 local-model /abs/records [--save-once | --resume SESSION_UUID | --draft [--project /abs/project --replace relative/file [--replace relative/file ...] (up to 4 files) [--verify-with /absolute/tool]] | [--branch /abs/session.jsonl LEAF] [--project /abs/project]]";

    fn absolute(path: &OsStr) -> io::Result<&str> {
        path.to_str()
            .filter(|s| Path::new(s).is_absolute())
            .ok_or_else(|| io::Error::other("absolute UTF-8 path required"))
    }

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [host, sandlock, omp, port, model, records, options @ ..] = args.as_slice() else {
        return Err(io::Error::other(USAGE));
    };
    if ![host, sandlock, omp, records]
        .iter()
        .all(|path| Path::new(path).is_absolute())
    {
        return Err(io::Error::other("absolute paths required"));
    }
    let mut project = None;
    let mut branch = None;
    let mut paths = Vec::new();
    let canonical_tool;
    let mode = match options {
        [flag] if flag == "--draft" => Mode::Draft {
            replace: None,
            verify_with: None,
        },
        [draft, project, root, files @ ..] if draft == "--draft" && project == "--project" => {
            let (files, verify_with) = match files {
                [files @ .., flag, tool] if flag == "--verify-with" => {
                    let tool = absolute(tool)?;
                    if tool.chars().any(char::is_control) {
                        return Err(io::Error::other(USAGE));
                    }
                    canonical_tool = Path::new(tool).canonicalize()?;
                    (files, Some(absolute(canonical_tool.as_os_str())?))
                }
                _ => (files, None),
            };
            if files.is_empty() || files.len() > 2 * MAX_DRAFT_FILES as usize {
                return Err(io::Error::other(USAGE));
            }
            for pair in files.chunks(2) {
                let [flag, file] = pair else {
                    return Err(io::Error::other(USAGE));
                };
                if flag != "--replace" {
                    return Err(io::Error::other(USAGE));
                }
                let path = file
                    .to_str()
                    .filter(|p| {
                        !p.chars().any(char::is_control)
                            && p.split('/').all(|c| !matches!(c, "" | "." | ".."))
                    })
                    .ok_or_else(|| io::Error::other("relative UTF-8 file path required"))?;
                if paths.contains(&path) {
                    return Err(io::Error::other("duplicate replacement path"));
                }
                paths.push(path);
            }
            Mode::Draft {
                replace: Some((absolute(root)?, &paths)),
                verify_with,
            }
        }
        [flag] if flag == "--save-once" => Mode::Save {
            records: Path::new(records),
            resume: None,
        },
        [flag, session] if flag == "--resume" => Mode::Save {
            records: Path::new(records),
            resume: Some(
                session
                    .to_str()
                    .filter(|id| valid_session(id))
                    .ok_or_else(|| io::Error::other("expected a saved session UUID, not a path"))?,
            ),
        },
        _ => Mode::Chat,
    };
    let mut remaining = if matches!(mode, Mode::Chat) {
        options
    } else {
        &[]
    };
    while !remaining.is_empty() {
        remaining = match remaining {
            [flag, path, leaf, rest @ ..] if flag == "--branch" && branch.is_none() => {
                let leaf = leaf
                    .to_str()
                    .filter(|id| valid_entry_id(id))
                    .ok_or_else(|| {
                        io::Error::other("expected an eight-digit lowercase hex leaf")
                    })?;
                branch = Some((absolute(path)?, leaf));
                rest
            }
            [flag, path, rest @ ..] if flag == "--project" && project.is_none() => {
                project = Some(absolute(path)?);
                rest
            }
            _ => return Err(io::Error::other(USAGE)),
        };
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other("terminal stdin and stdout required"));
    }
    let SpawnedHost {
        mut child,
        connection,
        hints,
        ..
    } = HostLaunch::Local {
        guard: Path::new(sandlock),
        engine: Path::new(omp),
        port: port.to_str().ok_or_else(|| io::Error::other(USAGE))?,
        model: model.to_str().ok_or_else(|| io::Error::other(USAGE))?,
        records: Path::new(records),
        keep_history: matches!(mode, Mode::Save { .. }),
        standby: false,
    }
    .spawn(Path::new(host))?;
    // Draft generation can be silent until OMP has the entire call set.
    // Include the same per-file allowance as the host's outer turn clock.
    let decisions = if matches!(mode, Mode::Draft { .. }) {
        paths.len().max(1) as u32
    } else {
        0
    };
    // Drop both sockets before waiting, even if hint setup fails.
    let chat = (move || {
        let hints = hints.ok_or_else(|| io::Error::other("missing local host hints"))?;
        hints.set_read_timeout(Some(
            Duration::from_secs(150) + cataly_protocol::APPROVAL_WINDOW * decisions,
        ))?;
        local_chat::run(connection, hints, project, branch, mode)
    })();
    let waited = child.wait();
    chat?;
    let status = waited?;
    if !status.success() {
        return Err(io::Error::other(format!("host exited with {status}")));
    }
    Ok(())
}
