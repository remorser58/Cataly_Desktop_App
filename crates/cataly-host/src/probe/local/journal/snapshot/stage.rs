//! Stage beside the destination. Only the final NOREPLACE rename makes the
//! snapshot visible at its requested name; absolute paths never direct writes.
//! Darwin publishes through renameatx_np(RENAME_EXCL) and fails without it.
use crate::probe::receipt::storage;
use crate::project::{unchanged, valid_abs};
#[cfg(target_os = "linux")]
use rustix::fs::ResolveFlags;
use rustix::fs::{self, AtFlags, Dir, Mode, OFlags, RenameFlags, Stat};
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
    let sync = |group: &[File]| {
        group
            .iter()
            .try_for_each(|file| fs::fsync(file).map_err(io::Error::from))
    };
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

// Darwin's fsync may leave file data in the drive cache. One full barrier on
// a directory flushes it for every file synced before, then commits names.
fn barrier(dir: &File) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    fs::fsync(dir)?;
    #[cfg(target_os = "macos")]
    fs::fcntl_fullfsync(dir)?;
    Ok(())
}

// Callers pass one validated component. Linux resolves it strictly beneath
// the held directory. Darwin has no openat2: the callers' NOFOLLOW guards the
// only lookup, and bound() or check_at rechecks device, spelling and links.
fn open_at(dir: &impl AsFd, name: &str, flags: OFlags, mode: Mode) -> io::Result<OwnedFd> {
    #[cfg(target_os = "linux")]
    let fd = fs::openat2(
        dir,
        name,
        flags,
        mode,
        ResolveFlags::BENEATH | ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS,
    )?;
    #[cfg(target_os = "macos")]
    let fd = fs::openat(dir, name, flags, mode)?;
    Ok(fd)
}

// Linux pins even if a restrictive umask left the directory unreadable.
// Darwin has no O_PATH; such a directory is left empty and nothing publishes.
fn pin_flags() -> OFlags {
    #[cfg(target_os = "linux")]
    let access = OFlags::PATH;
    #[cfg(target_os = "macos")]
    let access = OFlags::RDONLY;
    access | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW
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
        // HFS+ may rewrite a newly created Unicode leaf into decomposed
        // form. Refuse before staging, not after a visible rename whose
        // spelling would fail the required exact binding check.
        #[cfg(target_os = "macos")]
        if !leaf(target).is_ascii()
            && fs::fstatfs(&parent)?
                .f_fstypename
                .map(|c| c as u8)
                .starts_with(b"hfs\0")
        {
            return Err(ErrorKind::InvalidInput.into());
        }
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
        // If the name is already gone or replaced by a link, don't remove it.
        let dir = open_at(&parent, &name, pin_flags(), Mode::empty())?;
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
        let mut file = match open_at(&self.dir, name, flags, Mode::RUSR | Mode::WUSR) {
            // Two source names can fold together on the destination volume.
            // The requested destination itself is still absent.
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                return Err(ErrorKind::InvalidData.into());
            }
            result => File::from(result?),
        };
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
        barrier(&storage::directory_file(&self.dir, &fs::fstat(&self.dir)?)?)?;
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
        barrier(&self.parent)?;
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
    use std::io::ErrorKind;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
    use std::path::{Path, PathBuf};

    // Darwin's temporary directory is reached through the /var alias, which
    // the pinned lookups refuse. Use the spelling the kernel reports.
    fn temp() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        (dir, root)
    }

    fn private(path: &Path) {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn published_snapshot_is_private_complete_and_outlives_the_stage() {
        let (_dir, root) = temp();
        let base = root.join("private");
        private(&base);
        let target = base.join("snapshot");
        let stage = Stage::new(&target).unwrap();
        let path = stage.path().to_owned();
        assert_eq!(path.parent(), Some(base.as_path()));
        stage.put("a.check", b"one").unwrap();
        stage.put("b.check", b"two").unwrap();
        stage.publish().unwrap();
        assert_eq!(
            stage.publish().unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert!(stage.put("c.check", b"late").is_err());
        drop(stage);
        assert!(!path.exists());
        assert_eq!(mode(&target), 0o700);
        for (name, data) in [("a.check", b"one"), ("b.check", b"two")] {
            assert_eq!(fs::read(target.join(name)).unwrap(), data);
            assert_eq!(mode(&target.join(name)), 0o600);
        }
        assert_eq!(fs::read_dir(&target).unwrap().count(), 2);
        assert_eq!(fs::read_dir(&base).unwrap().count(), 1);
    }

    #[test]
    fn late_dangling_link_at_the_target_is_never_replaced() {
        let (_dir, root) = temp();
        let base = root.join("private");
        private(&base);
        let target = base.join("snapshot");
        let stage = Stage::new(&target).unwrap();
        let path = stage.path().to_owned();
        stage.put("record", b"one").unwrap();
        symlink(base.join("absent"), &target).unwrap();
        assert!(stage.publish().is_err());
        drop(stage);
        assert_eq!(fs::read_link(&target).unwrap(), base.join("absent"));
        assert!(!path.exists());
        assert!(!base.join("absent").exists());
    }

    #[test]
    fn aliased_linked_or_shared_parents_are_refused_before_any_write() {
        let (_dir, root) = temp();
        let base = root.join("private");
        private(&base);
        let shared = root.join("shared");
        private(&shared);
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&base, root.join("link")).unwrap();
        for target in [
            root.join("PRIVATE").join("snapshot"),
            root.join("link").join("snapshot"),
            shared.join("snapshot"),
            base.join("..").join("private").join("snapshot"),
            PathBuf::from("snapshot"),
            base.clone(),
        ] {
            assert!(Stage::new(&target).is_err(), "{target:?}");
        }
        // A case-insensitive volume resolves a different spelling to an
        // existing entry; that is a collision, not a new name.
        private(&base.join("snapshot"));
        if base.join("SNAPSHOT").symlink_metadata().is_ok() {
            let err = Stage::new(&base.join("SNAPSHOT")).err().unwrap();
            assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        }
        assert_eq!(fs::read_dir(&base).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&shared).unwrap().count(), 0);
    }

    #[test]
    fn late_collision_never_replaces_even_an_empty_directory() {
        let (_dir, root) = temp();
        let base = root.join("private");
        private(&base);
        let target = base.join("snapshot");
        let stage = Stage::new(&target).unwrap();
        let path = stage.path().to_owned();
        stage.put("record", b"one").unwrap();
        assert_eq!(
            stage.put("record", b"two").unwrap_err().kind(),
            ErrorKind::InvalidData
        );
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
        let (_dir, root) = temp();
        let base = root.join("private");
        private(&base);
        let target = base.join("snapshot");
        let stage = Stage::new(&target).unwrap();
        let moved = root.join("moved");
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
        let (_dir, root) = temp();
        let base = root.join("private");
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
