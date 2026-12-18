//! Stage beside the destination. Only the final NOREPLACE rename makes the
//! snapshot visible at its requested name; absolute paths never direct writes.
use crate::probe::receipt::storage;
use crate::project::{unchanged, valid_abs};
use rustix::fs::{self, AtFlags, Dir, Mode, OFlags, RenameFlags, ResolveFlags, Stat};
use rustix::io::Errno;
use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};

// Write several files before asking the journal to commit. Keep the
// original descriptors for delayed write errors, bounded independently
// of the receipt count. Every file is still synced before publication.
const SYNC_BATCH: usize = 32;

pub(super) struct Stage {
    parent: File,
    dir: OwnedFd,
    path: PathBuf,
    target: PathBuf,
    files: RefCell<Vec<(String, Stat)>>,
    pending: RefCell<Vec<File>>,
    published: Cell<bool>,
}

// Independent files have independent durability barriers. Allow up to
// four concurrent syncs for a batch, including the calling thread. The
// scope joins all writers even when a barrier or thread creation fails.
fn sync_batch(files: &[File]) -> io::Result<()> {
    let sync = |group: &[File]| group.iter().try_for_each(File::sync_all);
    if files.len() < 8 {
        return sync(files);
    }
    std::thread::scope(|scope| {
        let (local, rest) = files.split_at(files.len().div_ceil(4));
        let mut workers = Vec::with_capacity(3);
        for group in rest.chunks(local.len()) {
            workers.push(std::thread::Builder::new().spawn_scoped(scope, move || sync(group))?);
        }
        sync(local)?;
        for worker in workers {
            worker
                .join()
                .map_err(|_| io::Error::other("sync worker failed"))??;
        }
        Ok(())
    })
}

fn leaf(path: &Path) -> &OsStr {
    path.file_name().expect("validated non-root path")
}

fn resolve() -> ResolveFlags {
    ResolveFlags::BENEATH | ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS
}

fn remove_if_unchanged(dir: &impl AsFd, name: &OsStr, st: &Stat, flags: AtFlags) {
    if fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|now| unchanged(st, &now)) {
        let _ = fs::unlinkat(dir, name, flags);
    }
}

impl Stage {
    pub(super) fn new(target: &Path) -> io::Result<Self> {
        if !target.to_str().is_some_and(valid_abs) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let base = target.parent().ok_or(ErrorKind::InvalidInput)?;
        let (fd, stamp) = storage::pin_dir(base.to_str().ok_or(ErrorKind::InvalidInput)?)?;
        let parent = storage::directory_file(&fd, &stamp)?;
        drop(fd);
        match fs::statat(&parent, leaf(target), AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => {}
            Err(err) => return Err(err.into()),
            Ok(_) => return Err(ErrorKind::AlreadyExists.into()),
        }

        let name = format!(".cataly-{}", crate::probe::session_id()?);
        let path = base.join(&name);
        if name.contains('/') || path == target || !path.to_str().is_some_and(valid_abs) {
            return Err(ErrorKind::InvalidInput.into());
        }
        fs::mkdirat(&parent, &name, Mode::from_raw_mode(0o700))?;
        // Pin even if a restrictive umask left the directory unreadable. If
        // the name is already gone or replaced by a link, don't remove it.
        let dir = fs::openat2(
            &parent,
            &name,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
            resolve(),
        )?;
        let stage = Self {
            parent,
            dir,
            path,
            target: target.to_owned(),
            files: RefCell::default(),
            pending: RefCell::default(),
            published: Cell::new(false),
        };
        stage.verify(&stage.path)?;
        Ok(stage)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    // Both absolute bindings must still agree with the descriptors we own,
    // including the edge between them (the child alone could have moved).
    fn bound(&self, path: &Path) -> io::Result<Stat> {
        let parent = path
            .parent()
            .and_then(Path::to_str)
            .ok_or(ErrorKind::InvalidInput)?;
        let (_, base) = storage::pin_dir(parent)?;
        let (_, named) = storage::pin_dir(path.to_str().ok_or(ErrorKind::InvalidInput)?)?;
        let held = fs::fstat(&self.dir)?;
        let child = fs::statat(&self.parent, leaf(path), AtFlags::SYMLINK_NOFOLLOW)?;
        if !unchanged(&base, &fs::fstat(&self.parent)?)
            || !unchanged(&named, &held)
            || !unchanged(&child, &held)
        {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(held)
    }

    pub(super) fn put(&self, name: &str, data: &[u8]) -> io::Result<()> {
        if self.published.get() || matches!(name, "" | "." | "..") || name.contains('/') {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.bound(&self.path)?;
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let mut file = File::from(fs::openat2(
            &self.dir,
            name,
            flags,
            Mode::RUSR | Mode::WUSR,
            resolve(),
        )?);
        let write = (|| {
            storage::check_at(&self.dir, name, &fs::fstat(&file)?)?;
            file.write_all(data)
        })();
        let stamp = fs::fstat(&file)?;
        if let Err(err) = write.and_then(|()| storage::check_at(&self.dir, name, &stamp)) {
            remove_if_unchanged(&self.dir, OsStr::new(name), &stamp, AtFlags::empty());
            return Err(err);
        }
        self.files.borrow_mut().push((name.to_owned(), stamp));
        self.pending.borrow_mut().push(file);
        if self.pending.borrow().len() == SYNC_BATCH {
            self.sync_files()?;
        }
        Ok(())
    }

    fn sync_files(&self) -> io::Result<()> {
        let mut pending = self.pending.borrow_mut();
        sync_batch(&pending)?;
        pending.clear();
        Ok(())
    }

    fn verify(&self, path: &Path) -> io::Result<()> {
        let before = self.bound(path)?;
        let files = self.files.borrow();
        // Check for additions as well as substitutions. Bound the walk by the
        // number of successful exclusive creates, not by untrusted contents.
        let mut remaining = files.len();
        let mut entries = Dir::new(storage::directory_file(&self.dir, &before)?)?;
        while let Some(entry) = entries.read() {
            if !matches!(entry?.file_name().to_bytes(), b"." | b"..") {
                remaining = remaining.checked_sub(1).ok_or(ErrorKind::InvalidData)?;
            }
        }
        for (name, stamp) in files.iter() {
            storage::check_at(&self.dir, name, stamp)?;
        }
        if remaining != 0 || !unchanged(&before, &self.bound(path)?) {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    pub(super) fn publish(&self) -> io::Result<()> {
        if self.published.get() {
            return Err(ErrorKind::AlreadyExists.into());
        }
        self.sync_files()?;
        storage::directory_file(&self.dir, &fs::fstat(&self.dir)?)?.sync_all()?;
        self.verify(&self.path)?;
        fs::renameat_with(
            &self.parent,
            leaf(&self.path),
            &self.parent,
            leaf(&self.target),
            RenameFlags::NOREPLACE,
        )?;
        // The records may now be in use. Report any durability or binding
        // failure, but never dismantle a visible snapshot on the way out.
        self.published.set(true);
        self.parent.sync_all()?;
        self.verify(&self.target)
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if self.published.get() {
            return;
        }
        for (name, stamp) in self.files.get_mut() {
            remove_if_unchanged(&self.dir, OsStr::new(name), stamp, AtFlags::empty());
        }
        if let Ok(stamp) = fs::fstat(&self.dir) {
            remove_if_unchanged(&self.parent, leaf(&self.path), &stamp, AtFlags::REMOVEDIR);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Stage;
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
    use std::path::Path;

    fn private(path: &Path) {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }

    #[test]
    fn late_collision_never_replaces_even_an_empty_directory() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("private");
        private(&base);
        let target = base.join("snapshot");
        let stage = Stage::new(&target).unwrap();
        let path = stage.path().to_owned();
        stage.put("record", b"one").unwrap();
        assert!(stage.put("record", b"two").is_err());
        assert_eq!(fs::read(path.join("record")).unwrap(), b"one");
        assert!(stage.put("../outside", b"bad").is_err());
        assert!(!base.join("outside").exists());
        private(&target);
        // Even an empty directory would be overwritten by plain rename.
        let winner = fs::metadata(&target).unwrap();
        assert!(stage.publish().is_err());
        drop(stage);
        assert_eq!(fs::metadata(&target).unwrap().ino(), winner.ino());
        assert!(!path.exists());
        assert!(!target.join("record").exists());
    }

    #[test]
    fn moving_parent_and_rehousing_stage_does_not_transfer_authority() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("private");
        private(&base);
        let target = base.join("snapshot");
        let stage = Stage::new(&target).unwrap();
        let moved = root.path().join("moved");
        fs::rename(&base, &moved).unwrap();
        private(&base);
        let old = moved.join(stage.path().file_name().unwrap());
        fs::rename(&old, stage.path()).unwrap();
        private(&old);
        fs::write(old.join("record"), b"unrelated").unwrap();
        assert!(stage.put("record", b"data").is_err());
        assert!(stage.publish().is_err());
        drop(stage);
        assert!(!target.exists());
        assert!(!moved.join("snapshot").exists());
        assert_eq!(fs::read(old.join("record")).unwrap(), b"unrelated");
    }

    #[test]
    fn replaced_leaf_and_untracked_entries_are_never_cleaned_recursively() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("private");
        private(&base);
        let target = base.join("snapshot");
        let stage = Stage::new(&target).unwrap();
        let path = stage.path().to_owned();
        stage.put("record", b"one").unwrap();
        stage.put("other", b"two").unwrap();
        let moved = base.join("moved");
        fs::rename(path.join("record"), &moved).unwrap();
        symlink(&moved, path.join("record")).unwrap();
        assert!(stage.put("record", b"bad").is_err());
        fs::write(path.join("extra"), b"unrelated").unwrap();
        assert!(stage.publish().is_err());
        drop(stage);
        assert!(!target.exists());
        assert!(path.join("record").is_symlink());
        assert_eq!(fs::read(&moved).unwrap(), b"one");
        assert_eq!(
            fs::metadata(&moved).unwrap().permissions().mode() & 0o7777,
            0o600
        );
        assert_eq!(fs::read(path.join("extra")).unwrap(), b"unrelated");
        assert!(!path.join("other").exists());
        symlink(base.join("absent"), &target).unwrap();
        assert!(Stage::new(&target).is_err());
    }
}
