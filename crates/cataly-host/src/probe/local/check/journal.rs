//! Evidence for one offline check, never a command or permission to replay it.
use crate::probe::receipt::storage;
#[cfg(target_os = "linux")]
use crate::probe::receipt::storage::Pending;
use cataly_core::valid_session;
#[cfg(target_os = "linux")]
use cataly_protocol::Fault;
use cataly_protocol::RecordState;
use serde::{Deserialize, Serialize};
use std::{
    io::{self, ErrorKind, Write},
    path::Path,
};

pub(in crate::probe::local) const LIMIT: usize = 1024;

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", deny_unknown_fields)]
enum Record<'a> {
    OfflineCheckV1 { session: &'a str, digest: [u8; 32] },
    Observed { session: &'a str, exit: i32 },
    Unknown { session: &'a str },
}

#[cfg(any(target_os = "linux", test))]
fn line(record: Record<'_>) -> io::Result<Vec<u8>> {
    let session = match &record {
        Record::OfflineCheckV1 { session, .. }
        | Record::Observed { session, .. }
        | Record::Unknown { session } => session,
    };
    if !valid_session(session) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut bytes = serde_json::to_vec(&record)?;
    bytes.push(b'\n');
    Ok(bytes)
}

#[cfg(target_os = "linux")]
pub(super) fn start(path: &Path, session: &str, digest: [u8; 32]) -> io::Result<Pending> {
    storage::create(path, &line(Record::OfflineCheckV1 { session, digest })?)
}

#[cfg(target_os = "linux")]
pub(super) fn finish(pending: Pending, session: &str, exit: Option<i32>) -> io::Result<()> {
    pending.finish(&line(match exit {
        Some(exit) => Record::Observed { session, exit },
        None => Record::Unknown { session },
    })?)
}

fn decode(line: &[u8]) -> io::Result<Record<'_>> {
    if !line.starts_with(b"{") || !line.ends_with(b"}") {
        return Err(ErrorKind::InvalidData.into());
    }
    serde_json::from_slice(line).map_err(|_| ErrorKind::InvalidData.into())
}

pub(in crate::probe::local) fn parse(bytes: &[u8]) -> io::Result<(&str, [u8; 32], RecordState)> {
    let mut lines = bytes
        .strip_suffix(b"\n")
        .ok_or(ErrorKind::InvalidData)?
        .split(|&b| b == b'\n');
    let head = lines.next().ok_or(ErrorKind::InvalidData)?;
    let Record::OfflineCheckV1 { session, digest } = decode(head)? else {
        return Err(ErrorKind::InvalidData.into());
    };
    if !valid_session(session) {
        return Err(ErrorKind::InvalidData.into());
    }
    let end = lines.next().map(decode).transpose()?;
    if lines.next().is_some() {
        return Err(ErrorKind::InvalidData.into());
    }
    let state = match end {
        None => RecordState::Pending,
        Some(Record::Unknown { session: id }) if id == session => RecordState::Unknown,
        Some(Record::Observed { session: id, exit }) if id == session => RecordState::Exited(exit),
        _ => return Err(ErrorKind::InvalidData.into()),
    };
    Ok((session, digest, state))
}

// Hold only the inode stamp between review and commit. The apply path
// rechecks the writer directory and this name before each exchange.
#[cfg(target_os = "linux")]
pub(in crate::probe::local) struct Proof {
    dir: std::os::fd::OwnedFd,
    name: String,
    version: rustix::fs::Stat,
}

#[cfg(target_os = "linux")]
impl Proof {
    pub(in crate::probe::local) fn pin(
        writer: &super::Writer<'_>,
        session: &str,
        manifest: [u8; 32],
    ) -> Result<Self, Fault> {
        let dir = writer.pin()?;
        let name = format!("{session}.check");
        let (data, version) = storage::read_at(&dir, &name, LIMIT).map_err(|_| Fault::Storage)?;
        let (id, digest, state) = parse(&data).map_err(|_| Fault::Storage)?;
        if id != session || manifest != digest || state != RecordState::Exited(0) {
            return Err(Fault::Changed);
        }
        let proof = Self { dir, name, version };
        proof.verify()?;
        Ok(proof)
    }

    pub(in crate::probe::local) fn verify(&self) -> Result<(), Fault> {
        storage::check_at(&self.dir, &self.name, &self.version).map_err(|_| Fault::Changed)
    }
}

fn report(bytes: &[u8], mut out: impl Write) -> io::Result<bool> {
    let (session, _, state) = parse(bytes)?;
    let status = match state {
        RecordState::Exited(exit) => {
            writeln!(
                out,
                "state=observed session={session} retry=never exit={exit}"
            )?;
            return Ok(exit == 0);
        }
        RecordState::Pending => "pending",
        _ => "unknown",
    };
    writeln!(out, "state={status} session={session} retry=never")?;
    Ok(false)
}

pub(crate) fn inspect(path: &Path) -> io::Result<bool> {
    report(&storage::read(path, LIMIT)?, io::stdout().lock())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::{fs, os::unix::fs::PermissionsExt};

    const ID: &str = "a1b2c3d4-0000-4000-8000-000000000000";
    const OTHER: &str = "a1b2c3d4-0000-4000-8000-000000000001";

    #[cfg(target_os = "linux")]
    fn private_dir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn abandoned_check_stays_pending_and_cannot_be_reused() {
        let dir = private_dir();
        let path = dir.path().join("custom-name");
        assert!(start(&path, "invalid", [0; 32]).is_err());
        let pending = start(&path, ID, [7; 32]).unwrap();
        assert!(inspect(&path).is_err());
        drop(pending);
        let before = storage::read(&path, LIMIT).unwrap();
        assert!(start(&path, OTHER, [8; 32]).is_err());
        assert_eq!(storage::read(&path, LIMIT).unwrap(), before);
        let mut out = Vec::new();
        assert!(!report(&before, &mut out).unwrap());
        assert_eq!(
            out,
            format!("state=pending session={ID} retry=never\n").as_bytes()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_observed_zero_succeeds() {
        for (exit, state, suffix) in [
            (None, "unknown", ""),
            (Some(23), "observed", " exit=23"),
            (Some(0), "observed", " exit=0"),
        ] {
            let dir = private_dir();
            let path = dir.path().join("check");
            finish(start(&path, ID, [255; 32]).unwrap(), ID, exit).unwrap();
            let mut out = Vec::new();
            let ok = report(&storage::read(&path, LIMIT).unwrap(), &mut out).unwrap();
            assert_eq!(ok, exit == Some(0));
            assert_eq!(
                out,
                format!("state={state} session={ID} retry=never{suffix}\n").as_bytes()
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn apply_requires_the_same_successful_check_even_after_preview() {
        let dir = private_dir();
        let writer = super::super::Writer::acquire(dir.path()).unwrap();
        let path = dir.path().join(format!("{ID}.check"));
        for exit in [None, Some(2), Some(0)] {
            let pending = start(&path, ID, [7; 32]).unwrap();
            finish(pending, ID, exit).unwrap();
            assert!(Proof::pin(&writer, ID, [5; 32]).is_err());
            let proof = Proof::pin(&writer, ID, [7; 32]);
            fs::rename(&path, dir.path().join("old")).unwrap();
            if exit == Some(0) {
                finish(start(&path, ID, [7; 32]).unwrap(), ID, exit).unwrap();
                assert_eq!(proof.unwrap().verify(), Err(Fault::Changed));
            } else {
                assert!(proof.is_err());
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn changed_pending_file_cannot_be_finalized() {
        let dir = private_dir();
        let path = dir.path().join("check");
        let pending = start(&path, ID, [3; 32]).unwrap();
        fs::write(&path, b"changed\n").unwrap();
        assert!(finish(pending, ID, Some(0)).is_err());
        assert!(inspect(&path).is_err());
    }

    #[test]
    fn reject_torn_foreign_or_malformed_records_before_printing() {
        let head = line(Record::OfflineCheckV1 {
            session: ID,
            digest: [3; 32],
        })
        .unwrap();
        let end = line(Record::Observed {
            session: ID,
            exit: 0,
        })
        .unwrap();
        let complete = [head.as_slice(), &end].concat();
        let reject = |bytes: &[u8]| {
            let mut out = Vec::new();
            assert!(report(bytes, &mut out).is_err());
            assert!(out.is_empty());
        };
        for cut in 0..complete.len() {
            if cut != head.len() {
                reject(&complete[..cut]);
            }
        }
        reject(&end);
        reject(&[complete.as_slice(), &end].concat());
        reject(&[head.as_slice(), &head].concat());
        for tail in [
            format!(r#"{{"state":"Observed","session":"{OTHER}","exit":0}}"#),
            format!(r#"{{"state":"Observed","session":"{ID}"}}"#),
            format!(r#"{{"state":"Observed","session":"{ID}","exit":0,"extra":1}}"#),
            format!(r#"{{"state":"Unknown","session":"{ID}","exit":0}}"#),
        ] {
            reject(&[head.as_slice(), tail.as_bytes(), b"\n"].concat());
        }
    }
}
