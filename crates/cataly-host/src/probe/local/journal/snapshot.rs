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
                ErrorKind::Unsupported => "unsupported",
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

#[cfg(test)]
mod tests {
    use super::preserve;
    use std::fs::{self, File, Permissions};
    use std::io::ErrorKind;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    const RECEIPT: &str = "custom.check";

    fn private(path: &Path) {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }

    fn write_private(path: &Path, data: &[u8]) {
        fs::write(path, data).unwrap();
        fs::set_permissions(path, Permissions::from_mode(0o600)).unwrap();
    }

    // Canonical spelling: Darwin's temporary directory is behind /var.
    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap().join("private");
        private(&base);
        let src = base.join("records");
        private(&src);
        let body = format!(
            "{{\"state\":\"OfflineCheckV1\",\"session\":\"{}\",\"digest\":{:?}}}\n",
            "11111111-1111-4111-8111-111111111111", [7u8; 32]
        );
        write_private(&src.join(RECEIPT), body.as_bytes());
        (dir, base, src)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn restore_requires_the_retained_digest_and_never_publishes_a_mismatch() {
        let (_dir, base, src) = fixture();
        let snapshot = base.join("snapshot");
        let report = preserve(&src, None, Some(&snapshot), false).unwrap();
        assert_eq!((report.records, report.unresolved), (1, 1));
        let verified = preserve(&snapshot, Some(report.digest), None, false).unwrap();
        assert!(verified == report);

        let mut wrong = report.digest;
        wrong[31] ^= 1;
        let restored = base.join("restored");
        for dest in [None, Some(restored.as_path())] {
            let err = preserve(&snapshot, Some(wrong), dest, false).err().unwrap();
            assert_eq!(err.kind(), ErrorKind::InvalidData);
        }
        assert_eq!(names(&base), ["records", "snapshot"]);
        // Restoring over the live directory is a collision, not a merge.
        let err = preserve(&snapshot, Some(report.digest), Some(&src), false)
            .err()
            .unwrap();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        assert_eq!(names(&src), [RECEIPT]);
        let restored_report =
            preserve(&snapshot, Some(report.digest), Some(&restored), false).unwrap();
        assert!(restored_report == report);
        assert_eq!(
            fs::read(restored.join(RECEIPT)).unwrap(),
            fs::read(src.join(RECEIPT)).unwrap()
        );
    }

    #[test]
    fn nested_busy_or_unlisted_sources_leave_no_destination() {
        let (_dir, base, src) = fixture();
        let dest = base.join("snapshot");
        let nested = src.join("snapshot");
        let err = preserve(&src, None, Some(&nested), false).err().unwrap();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(names(&src), [RECEIPT]);

        let writer = File::open(&src).unwrap();
        writer.try_lock().unwrap();
        let err = preserve(&src, None, Some(&dest), false).err().unwrap();
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
        writer.unlock().unwrap();
        drop(writer);
        assert_eq!(names(&base), ["records"]);

        // A transcript is copied only on request and only with its receipt.
        let orphan = src.join("22222222-2222-4222-8222-222222222222.jsonl");
        write_private(&orphan, b"{}\n");
        for history in [false, true] {
            let err = preserve(&src, None, Some(&dest), history).err().unwrap();
            assert_eq!(err.kind(), ErrorKind::InvalidData);
        }
        assert_eq!(names(&base), ["records"]);
        fs::remove_file(&orphan).unwrap();
        preserve(&src, None, Some(&dest), true).unwrap();
        assert_eq!(names(&dest), [RECEIPT]);
    }
}
