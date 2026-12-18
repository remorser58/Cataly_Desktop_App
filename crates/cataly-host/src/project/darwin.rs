//! Darwin has neither `openat2` nor `O_PATH`. Never resolve a relative path
//! containing separators in a single `statat` or `openat` call: only the last
//! component would be protected by `SYMLINK_NOFOLLOW` or `NOFOLLOW`.

use super::{Project, check_rel, fault, kind};
use cataly_protocol::Fault;
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, Stat};
use rustix::io::{self, Errno};
use std::os::fd::OwnedFd;

fn read_flags() -> OFlags {
    OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC
}

pub(super) fn open_root(path: &str) -> Result<OwnedFd, Fault> {
    let flags = read_flags() | OFlags::DIRECTORY | OFlags::NOFOLLOW_ANY;
    let fd = fs::open(path, flags, Mode::empty()).map_err(fault)?;
    let volume = fs::fstatfs(&fd).map_err(fault)?;
    let ty = volume.f_fstypename.map(|c| c as u8);
    // A local flag alone can also describe a user-space filesystem. Do not
    // rely on translated owner IDs for private receipts on external media.
    let forbidden = libc::MNT_IGNORE_OWNERSHIP | libc::MNT_UNION;
    if volume.f_flags & (libc::MNT_LOCAL | forbidden) as u32 != libc::MNT_LOCAL as u32
        || !(ty.starts_with(b"apfs\0") || ty.starts_with(b"hfs\0"))
    {
        return Err(Fault::Unsupported);
    }
    if fs::getpath(&fd).map_err(fault)?.as_bytes() != path.as_bytes() {
        return Err(Fault::Denied);
    }
    Ok(fd)
}

fn lookup(e: Errno) -> Fault {
    if e == Errno::NOENT {
        Fault::Missing
    } else {
        fault(e)
    }
}

// A receipt already has a pinned parent. A nested project lookup owns its
// final parent until open, without cloning a descriptor for a top-level file.
pub(crate) struct Leaf<'a> {
    root: &'a OwnedFd,
    parent: Option<OwnedFd>,
    name: &'a str,
}

impl<'a> Leaf<'a> {
    pub(crate) fn new(root: &'a OwnedFd, name: &'a str) -> io::Result<Self> {
        if name.contains('/') || check_rel(name).is_err() {
            return Err(Errno::INVAL);
        }
        Ok(Self {
            root,
            parent: None,
            name,
        })
    }

    fn dir(&self) -> &OwnedFd {
        self.parent.as_ref().unwrap_or(self.root)
    }

    pub(crate) fn stat(&self) -> io::Result<Stat> {
        let st = fs::statat(self.dir(), self.name, AtFlags::SYMLINK_NOFOLLOW)?;
        if kind(&st) == FileType::Symlink {
            return Err(Errno::LOOP);
        }
        if st.st_dev != fs::fstat(self.root)?.st_dev {
            return Err(Errno::XDEV);
        }
        Ok(st)
    }

    // Both consumers check regularity before open and recheck descriptor
    // identity and metadata before reading. Never block on a substituted FIFO.
    pub(crate) fn open(self) -> io::Result<OwnedFd> {
        fs::openat(
            self.dir(),
            self.name,
            read_flags() | OFlags::NOFOLLOW,
            Mode::empty(),
        )
    }
}

impl Project {
    // Bind the kernel's spelling to the requested name too: case-insensitive
    // aliases must not change the result of review's private-path checks.
    pub(super) fn check_path(&self, fd: &OwnedFd, path: &str) -> Result<(), Fault> {
        let actual = fs::getpath(fd).map_err(fault)?;
        let rel = actual
            .as_bytes()
            .strip_prefix(self.root.trim_end_matches('/').as_bytes())
            .and_then(|s| s.strip_prefix(b"/"));
        if rel != Some(path.as_bytes()) {
            return Err(Fault::Changed);
        }
        Ok(())
    }

    pub(super) fn directory(&self, path: &str) -> Result<OwnedFd, Fault> {
        let flags = read_flags() | OFlags::DIRECTORY | OFlags::NOFOLLOW;
        if path == "." {
            return fs::openat(&self.fd, ".", flags, Mode::empty()).map_err(fault);
        }
        check_rel(path)?;
        let dev = fs::fstat(&self.fd).map_err(fault)?.st_dev;
        let volume = fs::fstatfs(&self.fd).map_err(fault)?;
        let mut dir = None;
        for part in path.split('/') {
            let base = dir.as_ref().unwrap_or(&self.fd);
            let child = fs::openat(base, part, flags, Mode::empty()).map_err(lookup)?;
            // Also check the mount point: firmlinks may share a visible dev.
            if fs::fstat(&child).map_err(fault)?.st_dev != dev
                || fs::fstatfs(&child).map_err(fault)?.f_mntonname != volume.f_mntonname
            {
                return Err(Fault::Denied);
            }
            dir = Some(child);
        }
        let dir = dir.ok_or(Fault::InvalidPath)?;
        self.check_path(&dir, path)?;
        Ok(dir)
    }

    pub(super) fn pin_file<'a>(&'a self, path: &'a str) -> Result<(Leaf<'a>, Stat), Fault> {
        let (parent, name) = match path.rsplit_once('/') {
            Some((dir, name)) => (Some(self.directory(dir)?), name),
            None => (None, path),
        };
        let mut leaf = Leaf::new(&self.fd, name).map_err(|_| Fault::InvalidPath)?;
        leaf.parent = parent;
        let st = leaf.stat().map_err(lookup)?;
        Ok((leaf, st))
    }
}

#[test]
fn long_unicode_names_produce_a_partial_listing_that_fits_the_wire() {
    let temp = tempfile::tempdir_in("/private/tmp").unwrap();
    let root = temp.path().canonicalize().unwrap();
    // Below 255 UTF-16 units per component, but over 192 KiB with JSON
    // entry headers if the host stops only at 256 directory entries.
    let prefix = "界".repeat(251);
    for index in 0..cataly_protocol::MAX_ENTRIES {
        std::fs::File::create(root.join(format!("{prefix}{index}"))).unwrap();
    }
    let mut project = Project::open(root.to_str().unwrap()).unwrap();
    let listing = project.list("").unwrap();
    assert!(matches!(
        &listing,
        cataly_protocol::Reply::Listing { partial: true, entries, .. } if !entries.is_empty()
    ));
    cataly_protocol::respond(&mut std::io::sink(), 1, listing).unwrap();
}
