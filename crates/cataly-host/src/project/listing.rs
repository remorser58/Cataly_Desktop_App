//! Resumable directory pages. A project holds at most one stream: a single
//! pinned directory descriptor read forward once, never rescanned per page.
//! Each page is bounded like a legacy listing and sorted only within itself.

use super::{MAX_ENTRIES, MAX_NAME_BYTES, MAX_SCAN, Project, check_rel, fault, kind, unchanged};
use cataly_protocol::{Entry, Fault, Reply};
#[cfg(target_os = "linux")]
use rustix::fs::OFlags;
use rustix::fs::{self, AtFlags, Dir, DirEntry, FileType, Stat};
use std::os::fd::OwnedFd;

pub(super) enum Row<'a> {
    /// `.` and `..`.
    Hidden,
    /// An unsupported name, link, or special file.
    Unsupported,
    Entry(&'a str, bool),
}

/// Classifies one raw row of `reader`; shared by legacy listings and pages.
pub(super) fn classify<'a>(reader: &Dir, e: &'a DirEntry) -> Result<Row<'a>, Fault> {
    let raw = e.file_name();
    if matches!(raw.to_bytes(), b"." | b"..") {
        return Ok(Row::Hidden);
    }
    let Some(name) = raw.to_str().ok().filter(|n| check_rel(n).is_ok()) else {
        return Ok(Row::Unsupported);
    };
    let ty = match e.file_type() {
        FileType::Unknown => {
            fs::statat(reader.fd().map_err(fault)?, raw, AtFlags::SYMLINK_NOFOLLOW)
                .map_or(FileType::Unknown, |s| kind(&s))
        }
        t => t,
    };
    Ok(match ty {
        FileType::Directory => Row::Entry(name, true),
        FileType::RegularFile => Row::Entry(name, false),
        _ => Row::Unsupported,
    })
}

pub(super) fn sort(entries: &mut [Entry]) {
    // Names are unique within one directory.
    entries.sort_unstable_by(|a, b| {
        b.directory
            .cmp(&a.directory)
            .then_with(|| a.name.cmp(&b.name))
    });
}

/// Built on the stack for each new scan; boxed and parked in the project only
/// when the stream continues, then reused in place by every later page.
pub(super) struct Listing {
    reader: Dir,
    /// Set only when parked: a one-page scan never copies its path.
    dir: String,
    /// Directory metadata when the stream started; every page rechecks it.
    version: Stat,
    cursor: u64,
    /// Sticky: once a row was skipped, every later page reports it.
    skipped: bool,
    /// A row read but not returned because its page ran out of name bytes.
    pending: Option<Entry>,
}

impl Listing {
    /// Fills one page; returns whether the stream may continue.
    fn fill(&mut self, entries: &mut Vec<Entry>) -> Result<bool, Fault> {
        let mut remaining = MAX_NAME_BYTES;
        if let Some(entry) = self.pending.take() {
            remaining -= entry.name.len();
            entries.push(entry);
        }
        let mut scanned = 0;
        loop {
            if entries.len() == MAX_ENTRIES || scanned == MAX_SCAN {
                return Ok(true);
            }
            let Some(item) = self.reader.read() else {
                return Ok(false);
            };
            scanned += 1;
            let e = item.map_err(fault)?;
            match classify(&self.reader, &e)? {
                Row::Hidden => {}
                Row::Unsupported => self.skipped = true,
                Row::Entry(name, directory) => {
                    let entry = Entry {
                        name: name.to_owned(),
                        directory,
                    };
                    if name.len() > remaining {
                        self.pending = Some(entry);
                        return Ok(true);
                    }
                    remaining -= name.len();
                    entries.push(entry);
                }
            }
        }
    }
}

fn target(dir: &str) -> &str {
    if dir.is_empty() { "." } else { dir }
}

impl Project {
    /// Starts (`cursor: None`) or continues the project's directory stream.
    /// A mismatched cursor or directory leaves the current stream intact.
    pub(crate) fn directory_page(
        &mut self,
        dir: String,
        cursor: Option<u64>,
        id: u64,
    ) -> Result<Reply, Fault> {
        let Some(cursor) = cursor else {
            self.listing = None;
            let mut listing = self.start(&dir)?;
            let (entries, more) = self.page(&mut listing, &dir)?;
            let skipped = listing.skipped;
            if more {
                listing.dir.clone_from(&dir);
                listing.cursor = id;
                self.listing = Some(Box::new(listing));
            }
            return Ok(self.reply(dir, entries, more.then_some(id), skipped));
        };
        let mut listing = self
            .listing
            .take_if(|l| l.cursor == cursor && l.dir == dir)
            .ok_or(Fault::Changed)?;
        self.check_listing(&listing, &dir)?;
        let (entries, more) = self.page(&mut listing, &dir)?;
        let skipped = listing.skipped;
        if more {
            listing.cursor = id;
            self.listing = Some(listing);
        }
        Ok(self.reply(dir, entries, more.then_some(id), skipped))
    }

    /// Reads one page, then rechecks the directory and root.
    fn page(&self, listing: &mut Listing, dir: &str) -> Result<(Vec<Entry>, bool), Fault> {
        let mut entries = Vec::new();
        let more = listing.fill(&mut entries)?;
        self.check_listing(listing, dir)?;
        sort(&mut entries);
        Ok((entries, more))
    }

    fn reply(&self, dir: String, entries: Vec<Entry>, next: Option<u64>, skipped: bool) -> Reply {
        Reply::DirectoryPage {
            root: self.root.clone(),
            dir,
            entries,
            next,
            skipped,
        }
    }

    pub(crate) fn close_directory(&mut self, cursor: u64) -> Result<Reply, Fault> {
        self.listing
            .take_if(|l| l.cursor == cursor)
            .map(|_| Reply::Released)
            .ok_or(Fault::Changed)
    }

    fn start(&self, dir: &str) -> Result<Listing, Fault> {
        if !dir.is_empty() {
            check_rel(dir)?;
        }
        self.verify()?;
        #[cfg(target_os = "linux")]
        let dfd = self.beneath(
            target(dir),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NONBLOCK,
        )?;
        #[cfg(target_os = "macos")]
        let dfd = self.directory(target(dir))?;
        let version = fs::fstat(&dfd).map_err(fault)?;
        Ok(Listing {
            reader: Dir::new(dfd).map_err(fault)?,
            dir: String::new(),
            version,
            cursor: 0,
            skipped: false,
            pending: None,
        })
    }

    #[cfg(target_os = "linux")]
    fn reopen(&self, dir: &str) -> Result<OwnedFd, Fault> {
        self.beneath(target(dir), OFlags::PATH | OFlags::DIRECTORY)
    }

    #[cfg(target_os = "macos")]
    fn reopen(&self, dir: &str) -> Result<OwnedFd, Fault> {
        self.directory(target(dir))
    }

    /// The root path still names the pinned root, the directory path still
    /// names the streamed directory, and neither descriptor saw a change.
    fn check_listing(&self, listing: &Listing, dir: &str) -> Result<(), Fault> {
        self.verify()?;
        let fresh = self.reopen(dir).map_err(|_| Fault::Changed)?;
        let current = fs::fstat(&fresh).map_err(|_| Fault::Changed)?;
        let held = listing.reader.fd().map_err(|_| Fault::Changed)?;
        let held = fs::fstat(held).map_err(|_| Fault::Changed)?;
        if !unchanged(&listing.version, &current) || !unchanged(&listing.version, &held) {
            return Err(Fault::Changed);
        }
        Ok(())
    }
}
