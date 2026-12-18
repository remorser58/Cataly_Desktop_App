use std::fs::File;
#[cfg(target_os = "linux")]
use std::io::Write;
use std::io::{self, ErrorKind, Read};
use std::os::fd::OwnedFd;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;

use rustix::fs::{FileType, Mode, OFlags, RawMode, Stat, fstat};
#[cfg(target_os = "linux")]
use rustix::fs::{ResolveFlags, open, openat2};
use rustix::process::geteuid;

#[cfg(target_os = "macos")]
use crate::project::darwin::Leaf;
#[cfg(target_os = "linux")]
use crate::project::proc_path;
use crate::project::{open_local_dir, unchanged, valid_abs};

#[cfg(target_os = "linux")]
fn resolve() -> ResolveFlags {
    ResolveFlags::NO_XDEV
        | ResolveFlags::NO_SYMLINKS
        | ResolveFlags::NO_MAGICLINKS
        | ResolveFlags::BENEATH
}

fn owned(st: &Stat, kind: FileType, mode: RawMode) -> bool {
    FileType::from_raw_mode(st.st_mode) == kind
        && st.st_mode & 0o7777 == mode
        && st.st_uid == geteuid().as_raw()
}

fn receipt_ok(st: &Stat) -> bool {
    owned(st, FileType::RegularFile, 0o600) && st.st_nlink == 1
}

// The initial stamp has already passed receipt_ok. Compare the same private
// file attributes without looking up the effective user again on each fstat.
fn same_receipt(st: &Stat, now: &Stat) -> bool {
    unchanged(st, now)
        && st.st_mode == now.st_mode
        && st.st_uid == now.st_uid
        && st.st_nlink == now.st_nlink
}

pub(in crate::probe) fn pin_dir(path: &str) -> io::Result<(OwnedFd, Stat)> {
    let dir = open_local_dir(path).map_err(|_| io::Error::from(ErrorKind::PermissionDenied))?;
    let st = fstat(&dir)?;
    if !owned(&st, FileType::Directory, 0o700) {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok((dir, st))
}

pub(in crate::probe) fn directory_file(dir: &OwnedFd, before: &Stat) -> io::Result<File> {
    let dot = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    #[cfg(target_os = "linux")]
    let file = File::from(openat2(dir, ".", dot, Mode::empty(), resolve())?);
    #[cfg(target_os = "macos")]
    let file = File::from(rustix::fs::openat(dir, ".", dot, Mode::empty())?);
    if !unchanged(before, &fstat(&file)?) {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

fn pin(path: &Path) -> io::Result<(OwnedFd, Stat, &str)> {
    let full = path
        .to_str()
        .filter(|s| valid_abs(s) && !s.ends_with('/'))
        .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
    let (parent, name) = full
        .rsplit_once('/')
        .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
    let parent = if parent.is_empty() { "/" } else { parent };
    let (dir, st) = pin_dir(parent)?;
    Ok((dir, st, name))
}

#[cfg(target_os = "linux")]
pub(in crate::probe) struct Pending {
    file: File,
    path: PathBuf,
    version: Stat,
}

fn check_name(path: &Path, expected: &Stat) -> io::Result<()> {
    let (dir, _, name) = pin(path)?;
    check_at(&dir, name, expected)
}

pub(in crate::probe) fn check_at(dir: &OwnedFd, name: &str, expected: &Stat) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let current = rustix::fs::statat(dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)?;
    #[cfg(target_os = "macos")]
    let current = Leaf::new(dir, name)?.stat()?;
    if !receipt_ok(&current) || !unchanged(expected, &current) {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
impl Drop for Pending {
    fn drop(&mut self) {
        // flock belongs to the open file description. A concurrent worker
        // between fork and exec can still hold a CLOEXEC duplicate after
        // close. Only this writer owns the lease, so end it explicitly.
        let _ = self.file.unlock();
    }
}

#[cfg(target_os = "linux")]
impl Pending {
    pub(in crate::probe) fn check(&self) -> io::Result<()> {
        check_name(&self.path, &self.version)
    }

    pub(in crate::probe) fn finish(mut self, terminal: &[u8]) -> io::Result<()> {
        self.check()?;
        self.file.write_all(terminal)?;
        self.file.sync_all()?;
        check_name(&self.path, &fstat(&self.file)?)
    }
}

#[cfg(target_os = "linux")]
pub(in crate::probe) fn create(path: &Path, pending: &[u8]) -> io::Result<Pending> {
    let (dir, before, name) = pin(path)?;
    let dir_sync = directory_file(&dir, &before)?;
    let flags = OFlags::WRONLY
        | OFlags::APPEND
        | OFlags::CREATE
        | OFlags::EXCL
        | OFlags::CLOEXEC
        | OFlags::NOFOLLOW
        | OFlags::NOCTTY;
    let file = File::from(openat2(
        &dir,
        name,
        flags,
        Mode::RUSR | Mode::WUSR,
        resolve(),
    )?);
    file.try_lock().map_err(io::Error::from)?;
    if !receipt_ok(&fstat(&file)?) {
        return Err(io::Error::from(ErrorKind::PermissionDenied));
    }
    (&file).write_all(pending)?;
    file.sync_all()?;
    dir_sync.sync_all()?;
    let version = fstat(&file)?;
    Ok(Pending {
        file,
        path: path.to_owned(),
        version,
    })
}

#[cfg(target_os = "linux")]
#[test]
fn inherited_descriptor_does_not_extend_a_completed_or_abandoned_lease() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    for finish in [false, true] {
        let path = dir.path().join(if finish { "done" } else { "abandoned" });
        let pending = create(&path, b"pending\n").unwrap();
        let inherited = pending.file.try_clone().unwrap();
        assert_eq!(read(&path, 32).unwrap_err().kind(), ErrorKind::WouldBlock);
        if finish {
            pending.finish(b"done\n").unwrap();
        } else {
            drop(pending);
        }
        let bytes = read(&path, 32).unwrap();
        assert_eq!(
            bytes,
            if finish {
                b"pending\ndone\n".as_slice()
            } else {
                b"pending\n".as_slice()
            }
        );
        drop(inherited);
    }
}

pub(in crate::probe) fn read(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let (dir, _, name) = pin(path)?;
    let (buf, st) = read_at(&dir, name, limit)?;
    check_name(path, &st)?;
    Ok(buf)
}

// A batch reader must recheck every name and the directory binding before
// accepting the batch. Never resolve an absolute path between entries.
pub(in crate::probe) fn read_at(
    dir: &OwnedFd,
    name: &str,
    limit: usize,
) -> io::Result<(Vec<u8>, Stat)> {
    #[cfg(target_os = "linux")]
    let node = {
        let flags = OFlags::PATH | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        openat2(dir, name, flags, Mode::empty(), resolve())?
    };
    #[cfg(target_os = "linux")]
    let st = fstat(&node)?;
    #[cfg(target_os = "macos")]
    let node = Leaf::new(dir, name)?;
    #[cfg(target_os = "macos")]
    let st = node.stat()?;
    if !receipt_ok(&st) {
        return Err(io::Error::from(ErrorKind::PermissionDenied));
    }
    #[cfg(target_os = "linux")]
    let file = {
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
        File::from(open(proc_path(&node), flags, Mode::empty())?)
    };
    #[cfg(target_os = "macos")]
    let file = File::from(node.open()?);
    let before = fstat(&file)?;
    if !same_receipt(&st, &before) {
        return Err(io::Error::from(ErrorKind::PermissionDenied));
    }
    file.try_lock_shared().map_err(io::Error::from)?;
    let size = usize::try_from(st.st_size).map_err(|_| ErrorKind::InvalidData)?;
    if size > limit {
        return Err(ErrorKind::InvalidData.into());
    }
    let cap = size as u64 + 1;
    let mut buf = Vec::with_capacity(size + 1);
    (&file).take(cap).read_to_end(&mut buf)?;
    if buf.len() != size || !same_receipt(&st, &fstat(&file)?) {
        return Err(io::Error::from(ErrorKind::InvalidData));
    }
    Ok((buf, st))
}

#[cfg(target_os = "macos")]
#[test]
fn batch_names_cannot_resolve_through_an_alias_or_escape_the_directory() {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    fs::set_permissions(&root, Permissions::from_mode(0o700)).unwrap();
    let path = root.join("record");
    fs::write(&path, b"private").unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
    symlink(".", root.join("alias")).unwrap();
    symlink("record", root.join("link")).unwrap();

    let (dir, _) = pin_dir(root.to_str().unwrap()).unwrap();
    let (data, version) = read_at(&dir, "record", 7).unwrap();
    assert_eq!(data, b"private");
    for name in ["alias/record", "link", path.to_str().unwrap()] {
        assert!(read_at(&dir, name, 7).is_err());
        assert!(check_at(&dir, name, &version).is_err());
    }
    assert!(read(&root.join("alias/record"), 7).is_err());
    fs::hard_link(&path, root.join("copy")).unwrap();
    assert!(read_at(&dir, "record", 7).is_err());
    assert!(check_at(&dir, "record", &version).is_err());
}
