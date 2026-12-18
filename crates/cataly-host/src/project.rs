//! Read-only project browser over untrusted (T0) files.
//!
//! The root directory is pinned once by file descriptor. Linux uses `openat2`
//! and reopens regular files through `O_PATH` descriptors. Darwin walks pinned
//! directories one component at a time and rechecks the opened file by name.

#[cfg(target_os = "macos")]
pub(crate) mod darwin;
mod page;
pub(super) mod review;
use std::fs::File;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::fd::OwnedFd;

use cataly_protocol::{Entry, Fault, MAX_ENTRIES, Reply};
#[cfg(target_os = "macos")]
use darwin::open_root;
use rustix::fs::{self, AtFlags, Dir, FileType, Stat};
#[cfg(target_os = "linux")]
use rustix::fs::{CWD, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;

const MAX_PATH: usize = 4096;
const MAX_SCAN: usize = MAX_ENTRIES * 16;
// Darwin names can exceed 255 bytes. In the 192 KiB JSON reply, allow 2x
// escaping of names and both 4 KiB paths, plus 256 entry headers and framing.
const MAX_NAME_BYTES: usize = 80 * 1024;
// Local filesystems supported by this preview. Do not read device trees,
// network mounts, or FUSE handlers just because their entries look regular.
#[cfg(target_os = "linux")]
const LOCAL_FS: &[u64] = &[
    0xef53,
    0x9123_683e,
    0x5846_5342, // ext, btrfs, XFS
    0x0102_1994,
    0x794c_7630,
    0x2fc1_2fc1,
    0xf2f5_2010, // tmpfs, overlay, ZFS, f2fs
];

pub(super) struct Project {
    fd: OwnedFd,
    root: String,
    selected: Option<Selection>,
    review: Option<review::Review>,
}

// One cursor per connection, not one buffer or index per page.
struct Selection {
    path: String,
    version: Stat,
    index: u64,
    cursor: u64,
    more: bool,
}

fn fault(e: Errno) -> Fault {
    match e {
        Errno::NOSYS | Errno::INVAL | Errno::TOOBIG => Fault::Unsupported,
        Errno::LOOP | Errno::XDEV | Errno::ACCESS | Errno::PERM => Fault::Denied,
        Errno::AGAIN => Fault::Changed,
        Errno::NOTDIR | Errno::NAMETOOLONG => Fault::InvalidPath,
        _ => Fault::Unavailable,
    }
}

fn bad_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{2028}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

/// Validates a non-empty relative path: no empty, `.` or `..` components,
/// no control or bidi characters, bounded length.
fn check_rel(p: &str) -> Result<(), Fault> {
    let bad = |c: &str| c.is_empty() || c == "." || c == ".." || c.chars().any(bad_char);
    if p.len() > MAX_PATH || p.starts_with('/') || p.split('/').any(bad) {
        return Err(Fault::InvalidPath);
    }
    Ok(())
}

pub(crate) fn valid_abs(p: &str) -> bool {
    p.len() <= MAX_PATH
        && p.strip_prefix('/')
            .is_some_and(|r| r.is_empty() || check_rel(r).is_ok())
}

fn kind(st: &Stat) -> FileType {
    FileType::from_raw_mode(st.st_mode)
}

fn same(a: &Stat, b: &Stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}

pub(crate) fn unchanged(a: &Stat, b: &Stat) -> bool {
    same(a, b)
        && a.st_size == b.st_size
        && a.st_mtime == b.st_mtime
        && a.st_mtime_nsec == b.st_mtime_nsec
        && a.st_ctime == b.st_ctime
        && a.st_ctime_nsec == b.st_ctime_nsec
}

#[cfg(target_os = "linux")]
pub(crate) fn proc_path(fd: &impl AsRawFd) -> String {
    format!("/proc/self/fd/{}", fd.as_raw_fd())
}

#[cfg(target_os = "linux")]
fn open_root(path: &str) -> Result<OwnedFd, Fault> {
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let resolve = ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS;
    fs::openat2(CWD, path, flags, Mode::empty(), resolve).map_err(fault)
}

#[cfg(target_os = "linux")]
pub(crate) fn local_filesystem(fd: &impl std::os::fd::AsFd) -> Result<bool, Fault> {
    let fs_type = fs::fstatfs(fd).map_err(fault)?.f_type as u64 & 0xFFFF_FFFF;
    Ok(LOCAL_FS.contains(&fs_type))
}

pub(crate) fn open_local_dir(path: &str) -> Result<OwnedFd, Fault> {
    if !valid_abs(path) {
        return Err(Fault::InvalidPath);
    }
    let fd = open_root(path)?;
    #[cfg(target_os = "linux")]
    if !local_filesystem(&fd)? {
        return Err(Fault::Unsupported);
    }
    Ok(fd)
}

impl Project {
    pub(super) fn open(path: &str) -> Result<Self, Fault> {
        let trimmed = path
            .strip_suffix('/')
            .filter(|t| !t.is_empty())
            .unwrap_or(path);
        let fd = open_local_dir(trimmed)?;
        #[cfg(target_os = "linux")]
        let root = Self::link(&fd)?;
        #[cfg(target_os = "macos")]
        let root = trimmed.to_owned();
        Ok(Self {
            fd,
            root,
            selected: None,
            review: None,
        })
    }

    pub(super) fn list(&mut self, dir: &str) -> Result<Reply, Fault> {
        self.selected = None;
        if !dir.is_empty() {
            check_rel(dir)?;
        }
        self.verify()?;
        let target = if dir.is_empty() { "." } else { dir };
        #[cfg(target_os = "linux")]
        let dfd = self.beneath(
            target,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NONBLOCK,
        )?;
        #[cfg(target_os = "macos")]
        let dfd = self.directory(target)?;
        #[cfg(target_os = "macos")]
        let before = fs::fstat(&dfd).map_err(fault)?;
        let mut reader = Dir::new(dfd).map_err(fault)?;
        let (mut entries, mut partial, mut scanned) = (Vec::new(), false, 0usize);
        let mut remaining = MAX_NAME_BYTES;
        while let Some(item) = reader.read() {
            scanned += 1;
            let (true, Ok(e)) = (scanned <= MAX_SCAN && entries.len() < MAX_ENTRIES, item) else {
                partial = true;
                break;
            };
            let raw = e.file_name();
            if matches!(raw.to_bytes(), b"." | b"..") {
                continue;
            }
            let Some(name) = raw.to_str().ok().filter(|n| check_rel(n).is_ok()) else {
                partial = true;
                continue;
            };
            let ty = match e.file_type() {
                FileType::Unknown => {
                    fs::statat(reader.fd().map_err(fault)?, raw, AtFlags::SYMLINK_NOFOLLOW)
                        .map_or(FileType::Unknown, |s| kind(&s))
                }
                t => t,
            };
            match ty {
                FileType::Directory | FileType::RegularFile => {
                    if name.len() > remaining {
                        partial = true;
                        break;
                    }
                    remaining -= name.len();
                    entries.push(Entry {
                        name: name.to_owned(),
                        directory: ty == FileType::Directory,
                    });
                }
                _ => partial = true,
            }
        }
        #[cfg(target_os = "macos")]
        {
            let current = self.directory(target).map_err(|_| Fault::Changed)?;
            if !unchanged(&before, &fs::fstat(&current).map_err(fault)?) {
                return Err(Fault::Changed);
            }
            self.verify()?;
        }
        entries.sort_by(|a, b| {
            b.directory
                .cmp(&a.directory)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(Reply::Listing {
            root: self.root.clone(),
            dir: dir.to_owned(),
            entries,
            partial,
        })
    }

    pub(super) fn preview(&mut self, path: &str, id: u64) -> Result<Reply, Fault> {
        self.selected = None;
        check_rel(path)?;
        self.read_page(path, id, 0, None)
    }

    pub(super) fn turn(&mut self, cursor: u64, forward: bool, id: u64) -> Result<Reply, Fault> {
        let old = self.selected.take().ok_or(Fault::Changed)?;
        if old.cursor != cursor {
            return Err(Fault::Changed);
        }
        let index = if forward && old.more {
            old.index + 1
        } else if !forward && old.index > 0 {
            old.index - 1
        } else {
            return Err(Fault::InvalidPath);
        };
        self.read_page(&old.path, id, index, Some(&old.version))
    }

    fn read_page(
        &mut self,
        path: &str,
        id: u64,
        index: u64,
        expected: Option<&Stat>,
    ) -> Result<Reply, Fault> {
        let (after, offset, text) = self.read_checked(path, index, expected, false)?;
        let total = after.st_size as u64;
        let more = offset + (text.len() as u64) < total;
        if more || index != 0 {
            self.selected = Some(Selection {
                path: path.into(),
                version: after,
                index,
                cursor: id,
                more,
            });
        }
        Ok(Reply::Preview {
            path: path.into(),
            text,
            offset,
            total,
            cursor: id,
        })
    }

    fn read_checked(
        &self,
        path: &str,
        index: u64,
        expected: Option<&Stat>,
        whole: bool,
    ) -> Result<(Stat, u64, String), Fault> {
        self.verify()?;
        let (pinned, st) = self.pin_file(path).map_err(|e| {
            if expected.is_some() {
                Fault::Changed
            } else {
                e
            }
        })?;
        if expected.is_some_and(|v| !unchanged(v, &st)) {
            return Err(Fault::Changed);
        }
        if kind(&st) != FileType::RegularFile {
            return Err(Fault::Unsupported);
        }
        let total = u64::try_from(st.st_size).map_err(|_| Fault::Unsupported)?;
        if whole && total > cataly_protocol::MAX_TEXT as u64 {
            return Err(Fault::TooLarge);
        }
        #[cfg(target_os = "linux")]
        let fd = {
            let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK;
            fs::open(proc_path(&pinned), flags, Mode::empty()).map_err(fault)?
        };
        #[cfg(target_os = "macos")]
        let fd = pinned.open().map_err(fault)?;
        let before = fs::fstat(&fd).map_err(fault)?;
        if !unchanged(&st, &before) || kind(&before) != FileType::RegularFile {
            return Err(Fault::Changed);
        }
        #[cfg(target_os = "macos")]
        self.check_path(&fd, path)?;
        let file = File::from(fd);
        let (offset, text) = page::read(&file, total, index)?;
        let after = fs::fstat(&file).map_err(fault)?;
        let (_, current) = self.pin_file(path).map_err(|_| Fault::Changed)?;
        if !unchanged(&before, &after) || !unchanged(&after, &current) {
            return Err(Fault::Changed);
        }
        self.verify()?;
        Ok((after, offset, text))
    }

    #[cfg(target_os = "linux")]
    fn pin_file(&self, path: &str) -> Result<(OwnedFd, Stat), Fault> {
        let pinned = self.beneath(path, OFlags::PATH)?;
        let st = fs::fstat(&pinned).map_err(fault)?;
        Ok((pinned, st))
    }

    #[cfg(target_os = "linux")]
    fn beneath(&self, rel: &str, flags: OFlags) -> Result<OwnedFd, Fault> {
        let resolve = ResolveFlags::BENEATH
            | ResolveFlags::NO_SYMLINKS
            | ResolveFlags::NO_MAGICLINKS
            | ResolveFlags::NO_XDEV;
        let flags = flags | OFlags::CLOEXEC;
        fs::openat2(&self.fd, rel, flags, Mode::empty(), resolve).map_err(|e| {
            if e == Errno::NOENT {
                Fault::Missing
            } else {
                fault(e)
            }
        })
    }

    /// The kernel's current path for a pinned descriptor.
    #[cfg(target_os = "linux")]
    fn link(fd: &OwnedFd) -> Result<String, Fault> {
        let s = fs::readlinkat(CWD, proc_path(fd), Vec::new())
            .map_err(fault)?
            .into_string()
            .map_err(|_| Fault::Unsupported)?;
        if valid_abs(&s) {
            Ok(s)
        } else {
            Err(Fault::Changed)
        }
    }

    /// Ensures the displayed root path still names the pinned directory.
    fn verify(&self) -> Result<(), Fault> {
        Self::verify_root(&self.fd, &self.root)
    }

    fn verify_root(fd: &OwnedFd, root: &str) -> Result<(), Fault> {
        let fresh = open_root(root).map_err(|_| Fault::Changed)?;
        let pinned = fs::fstat(fd).map_err(fault)?;
        let current = fs::fstat(&fresh).map_err(fault)?;
        if !same(&pinned, &current) {
            return Err(Fault::Changed);
        }
        #[cfg(target_os = "linux")]
        if Self::link(fd)? != root {
            return Err(Fault::Changed);
        }
        Ok(())
    }
}
