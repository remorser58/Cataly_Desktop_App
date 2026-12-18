//! One writer per private receipt directory. Take ownership before the
//! startup inventory, not on the first send after an old clean snapshot.
use crate::probe::receipt::storage;
use cataly_protocol::Fault;
#[cfg(target_os = "linux")]
use cataly_protocol::RecoveryRecord;
#[cfg(target_os = "linux")]
use std::cell::Cell;
use std::{fs::File, io, path::Path};

// Darwin only copies offline records, so it never reserves receipt slots.
pub(in crate::probe::local) struct Writer<'a> {
    path: &'a str,
    lock: File,
    #[cfg(target_os = "linux")]
    remaining: Cell<Option<usize>>,
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        // An in-flight fork may retain the open file description until
        // exec. The directory lease ends with this owner, not that child.
        let _ = self.lock.unlock();
    }
}

impl<'a> Writer<'a> {
    pub(in crate::probe::local) fn acquire(dir: &'a Path) -> Result<Self, Fault> {
        let path = dir.to_str().ok_or(Fault::InvalidPath)?;
        let (fd, stamp) = storage::pin_dir(path).map_err(|_| Fault::Storage)?;
        let lock = storage::directory_file(&fd, &stamp).map_err(|_| Fault::Storage)?;
        lock.try_lock()
            .map_err(|err| match io::Error::from(err).kind() {
                io::ErrorKind::WouldBlock => Fault::Busy,
                _ => Fault::Storage,
            })?;
        let writer = Self {
            path,
            lock,
            #[cfg(target_os = "linux")]
            remaining: Cell::new(None),
        };
        writer.verify()?;
        Ok(writer)
    }

    #[cfg(target_os = "linux")]
    pub(in crate::probe::local) fn startup(&self) -> Result<Vec<RecoveryRecord>, Fault> {
        // A reservation may precede its file by an entire turn. A second scan
        // would give those slots back, so even a failed startup is final.
        if self.remaining.get().is_some() {
            return Err(Fault::Busy);
        }
        self.remaining.set(Some(0));
        let (records, scanned) = super::startup(self.path())?;
        self.verify()?;
        self.remaining.set(Some(super::MAX_SCAN - scanned));
        Ok(records)
    }

    #[cfg(target_os = "linux")]
    pub(in crate::probe::local) fn reserve(&self, count: usize) -> Result<(), Fault> {
        let remaining = self
            .remaining
            .get()
            .and_then(|slots| slots.checked_sub(count))
            .ok_or(Fault::Capacity)?;
        self.remaining.set(Some(remaining));
        Ok(())
    }

    pub(in crate::probe::local) fn path(&self) -> &Path {
        Path::new(self.path)
    }
    pub(in crate::probe::local) fn verify(&self) -> Result<(), Fault> {
        self.pin().map(drop)
    }

    pub(in crate::probe::local) fn pin(&self) -> Result<std::os::fd::OwnedFd, Fault> {
        let (dir, current) = storage::pin_dir(self.path).map_err(|_| Fault::Storage)?;
        let held = rustix::fs::fstat(&self.lock).map_err(|_| Fault::Storage)?;
        if (current.st_dev, current.st_ino) != (held.st_dev, held.st_ino) {
            return Err(Fault::Changed);
        }
        Ok(dir)
    }
}

#[cfg(target_os = "linux")]
#[test]
fn reservations_count_ignored_entries_and_cannot_be_refilled() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    std::fs::write(dir.path().join("ignored"), b"").unwrap();
    let writer = Writer::acquire(dir.path()).unwrap();
    assert_eq!(writer.reserve(1), Err(Fault::Capacity));
    assert!(writer.startup().unwrap().is_empty());
    assert_eq!(writer.reserve(usize::MAX), Err(Fault::Capacity));
    writer.reserve(super::MAX_SCAN - 2).unwrap();
    assert_eq!(writer.reserve(2), Err(Fault::Capacity));
    assert!(writer.startup().is_err());
    writer.reserve(1).unwrap();
    assert_eq!(writer.reserve(1), Err(Fault::Capacity));
}

#[test]
fn competing_writer_and_replacement_do_not_inherit_authority() {
    use std::os::unix::fs::DirBuilderExt;
    let root = tempfile::tempdir().unwrap();
    // Darwin's temporary directory is reached through the /var alias.
    let path = root.path().canonicalize().unwrap().join("records");
    let create = || {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap()
    };
    create();
    let first = Writer::acquire(&path).unwrap();
    assert!(matches!(Writer::acquire(&path), Err(Fault::Busy)));
    assert!(super::recovery(&path).unwrap().is_empty());
    let inherited = first.lock.try_clone().unwrap();
    drop(first);
    let next = Writer::acquire(&path).unwrap();
    drop(inherited);
    assert!(matches!(Writer::acquire(&path), Err(Fault::Busy)));
    std::fs::rename(&path, root.path().join("old")).unwrap();
    create();
    assert_eq!(next.verify(), Err(Fault::Changed));
    #[cfg(target_os = "linux")]
    {
        assert!(matches!(next.startup(), Err(Fault::Changed)));
        assert_eq!(next.reserve(1), Err(Fault::Capacity));
    }
}
