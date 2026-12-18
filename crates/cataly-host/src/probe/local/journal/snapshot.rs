//! Offline copies of the existing evidence, not another session store.
//! Only an independently retained digest can authorize a restore. A valid
//! snapshot can contain unresolved work and never resolves it by itself.
mod manifest;
mod stage;

use super::{Writer, inventory};
use cataly_protocol::Fault;
use manifest::Manifest;
use stage::Stage;
use std::{
    ffi::OsString,
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

#[derive(PartialEq, Eq)]
struct Report {
    digest: [u8; 32],
    records: usize,
    histories: usize,
    unresolved: usize,
}

fn lock_error(fault: Fault) -> io::Error {
    match fault {
        Fault::Busy => ErrorKind::WouldBlock,
        Fault::InvalidPath => ErrorKind::InvalidInput,
        Fault::Changed => ErrorKind::InvalidData,
        _ => ErrorKind::PermissionDenied,
    }
    .into()
}

fn scan(source: &Writer<'_>, history: bool, target: Option<&Stage>) -> io::Result<Report> {
    let mut manifest = Manifest::default();
    let records = inventory::snapshot(source.path(), history, |name, bytes| {
        manifest.add(name, bytes)?;
        if let Some(stage) = target {
            stage.put(name, bytes)?;
        }
        Ok(())
    })?;
    source.verify().map_err(lock_error)?;
    Ok(Report {
        digest: manifest.finish()?,
        records: records.len(),
        histories: records.iter().filter(|r| r.archived).count(),
        unresolved: inventory::unresolved(&records).len(),
    })
}

fn preserve(
    src: &Path,
    expected: Option<[u8; 32]>,
    dest: Option<&Path>,
    history: bool,
) -> io::Result<Report> {
    if dest.is_some_and(|path| path.starts_with(src)) {
        return Err(ErrorKind::InvalidInput.into());
    }
    // Freeze all cooperative writers from the first read to publication.
    // The inventory additionally checks the directory and each file version.
    let source = Writer::acquire(src).map_err(lock_error)?;
    let stage = dest.map(Stage::new).transpose()?;
    let staged = stage
        .as_ref()
        .map(|s| Writer::acquire(s.path()).map_err(lock_error))
        .transpose()?;
    let report = scan(&source, history, stage.as_ref())?;
    if expected.is_some_and(|digest| digest != report.digest) {
        return Err(ErrorKind::InvalidData.into());
    }
    if let (Some(writer), Some(stage)) = (staged, stage.as_ref()) {
        // Reopen the copy through the normal validators. Check byte identity
        // and recovery semantics before making the requested name visible.
        if scan(&writer, history, None)? != report {
            return Err(ErrorKind::InvalidData.into());
        }
        source.verify().map_err(lock_error)?;
        writer.verify().map_err(lock_error)?;
        stage.publish()?;
    }
    Ok(report)
}

fn digest(value: &str) -> io::Result<[u8; 32]> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut result = [0; 32];
    for (i, byte) in result.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[2 * i..2 * i + 2], 16)
            .map_err(|_| ErrorKind::InvalidInput)?;
    }
    Ok(result)
}

fn run(mode: &str, mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let first = args.next().ok_or(ErrorKind::InvalidInput)?;
    let history = first == "--with-history";
    let src = if history {
        args.next().ok_or(ErrorKind::InvalidInput)?
    } else {
        first
    };
    let expected = if mode == "backup-records" {
        None
    } else {
        let fingerprint = args.next().ok_or(ErrorKind::InvalidInput)?;
        Some(digest(
            fingerprint.to_str().ok_or(ErrorKind::InvalidInput)?,
        )?)
    };
    let dest = if mode == "verify-records" {
        None
    } else {
        Some(PathBuf::from(args.next().ok_or(ErrorKind::InvalidInput)?))
    };
    if args.next().is_some() {
        return Err(ErrorKind::InvalidInput.into());
    }
    let report = preserve(Path::new(&src), expected, dest.as_deref(), history)?;
    let mut out = io::stdout().lock();
    write!(
        out,
        "snapshot=verified records={} histories={} unresolved={} sha256=",
        report.records, report.histories, report.unresolved
    )?;
    for byte in report.digest {
        write!(out, "{byte:02x}")?;
    }
    writeln!(out, " retry=never")
}

pub(crate) fn cli(mode: &str, args: impl Iterator<Item = OsString>) -> ExitCode {
    match run(mode, args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let reason = match err.kind() {
                ErrorKind::WouldBlock => "busy",
                ErrorKind::AlreadyExists => "exists",
                ErrorKind::InvalidInput => "invalid-input",
                ErrorKind::InvalidData => "integrity",
                ErrorKind::FileTooLarge => "capacity",
                _ => "unavailable",
            };
            let _ = writeln!(
                io::stderr().lock(),
                "state=unverified reason={reason} retry=never"
            );
            ExitCode::from(2)
        }
    }
}
