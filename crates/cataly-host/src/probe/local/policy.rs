//! An offer and its worker share one irrevocable set of filesystem watches.
use crate::project::{open_local_dir, proc_path, unchanged};
use cataly_protocol::Fault;
use rustix::fs::{
    self, Access, AtFlags, CWD, FileType, Mode, OFlags, ResolveFlags, Stat,
    inotify::{self, CreateFlags, WatchFlags},
};
use rustix::io::Errno;
use std::{
    mem::MaybeUninit,
    os::fd::OwnedFd,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::Notify;

pub(super) struct Policy {
    watch: Arc<Watch>,
    observer: Mutex<Weak<UnixStream>>,
}

struct Watch {
    entries: Vec<Entry>,
    events: OwnedFd,
    invalid: Mutex<bool>,
    changed: Notify,
}

struct Entry {
    path: PathBuf,
    parent: i32,
    // Keep the inode alive even if unlinked; its number cannot be recycled.
    _pin: OwnedFd,
    stamp: Stat,
}

fn open(path: &Path) -> rustix::io::Result<OwnedFd> {
    fs::openat2(
        CWD,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    )
}

fn executable(st: &Stat, host: &Stat) -> bool {
    // Like the desktop's host check, allow a writable developer group only
    // when it already owns that access to the running binary.
    FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
        && (st.st_uid == 0 || st.st_uid == rustix::process::geteuid().as_raw())
        && st.st_mode & 0o6002 == 0
        && (st.st_mode & 0o020 == 0
            || (st.st_uid == host.st_uid && st.st_gid == host.st_gid && host.st_mode & 0o020 != 0))
}

impl Entry {
    fn capture(events: &OwnedFd, path: &Path, host: Option<&Stat>) -> Result<Self, Fault> {
        if !path.is_absolute() {
            return Err(Fault::InvalidPath);
        }
        let parent = path.parent().ok_or(Fault::InvalidPath)?;
        let identity = WatchFlags::MASK_ADD
            | WatchFlags::MOVE_SELF
            | WatchFlags::DELETE_SELF
            | WatchFlags::ATTRIB;
        // A moved ancestor does not generate MOVE_SELF on its descendants.
        let directory = identity | WatchFlags::ONLYDIR | WatchFlags::DONT_FOLLOW;
        for ancestor in parent.ancestors().skip(1) {
            inotify::add_watch(events, ancestor, directory).map_err(|_| Fault::Denied)?;
        }
        // DELETE_SELF can be delayed while the inode is pinned. Also watch
        // the directory entry, including an atomic replacement by rename.
        let parent = inotify::add_watch(
            events,
            parent,
            directory | WatchFlags::DELETE | WatchFlags::MOVE,
        )
        .map_err(|_| Fault::Denied)?;
        let pin = if host.is_some() {
            open(path).map_err(|_| Fault::Denied)?
        } else {
            open_local_dir(path.to_str().ok_or(Fault::InvalidPath)?)?
        };
        let pinned = proc_path(&pin);
        let mask = if host.is_some() {
            identity | WatchFlags::MODIFY | WatchFlags::CLOSE_WRITE
        } else {
            identity
        };
        inotify::add_watch(events, pinned.as_str(), mask).map_err(|_| Fault::Denied)?;
        let stamp = fs::fstat(&pin).map_err(|_| Fault::Denied)?;
        if let Some(host) = host {
            if !executable(&stamp, host)
                || !matches!(
                    fs::getxattr_query(pinned.as_str(), c"security.capability"),
                    Err(Errno::NODATA | Errno::OPNOTSUPP)
                )
            {
                return Err(Fault::Denied);
            }
            // Check the pinned inode via procfs. rustix accessat rejects
            // EMPTY_PATH on backends without a direct faccessat2 binding.
            fs::accessat(CWD, pinned.as_str(), Access::EXEC_OK, AtFlags::EACCESS)
                .map_err(|_| Fault::Denied)?;
        } else if stamp.st_uid != rustix::process::geteuid().as_raw()
            || stamp.st_mode & 0o7777 != 0o700
        {
            return Err(Fault::Denied);
        }
        Ok(Self {
            path: path.to_owned(),
            parent,
            _pin: pin,
            stamp,
        })
    }

    fn current(&self) -> bool {
        let Ok(now) = open(&self.path).and_then(fs::fstat) else {
            return false;
        };
        let old = &self.stamp;
        now.st_mode == old.st_mode
            && now.st_uid == old.st_uid
            && now.st_gid == old.st_gid
            && if FileType::from_raw_mode(old.st_mode) == FileType::Directory {
                // Saving a record changes the directory's size and timestamps.
                now.st_dev == old.st_dev && now.st_ino == old.st_ino
            } else {
                unchanged(old, &now)
            }
    }
}

impl Policy {
    pub(super) fn capture(
        guard: &Path,
        engine: &Path,
        archive: Option<&Path>,
    ) -> Result<Self, Fault> {
        let events = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)
            .map_err(|_| Fault::Unavailable)?;
        let host = fs::stat("/proc/self/exe").map_err(|_| Fault::Denied)?;
        let count = 1 + usize::from(guard != engine) + usize::from(archive.is_some());
        let mut entries = Vec::with_capacity(count);
        entries.push(Entry::capture(&events, guard, Some(&host))?);
        if guard != engine {
            entries.push(Entry::capture(&events, engine, Some(&host))?);
        }
        if let Some(dir) = archive {
            entries.push(Entry::capture(&events, dir, None)?);
        }
        let policy = Self {
            watch: Arc::new(Watch {
                entries,
                events,
                invalid: Mutex::new(false),
                changed: Notify::new(),
            }),
            observer: Mutex::new(Weak::new()),
        };
        policy.verify()?;
        Ok(policy)
    }

    pub(super) fn verify(&self) -> Result<(), Fault> {
        self.watch.verify()
    }

    // One blocking-pool poll per active policy, not per job. Only waiters
    // hold the lifeline, so runtime shutdown never waits on the policy owner.
    fn subscribe(&self) -> std::io::Result<Arc<UnixStream>> {
        let mut observer = self
            .observer
            .lock()
            .map_err(|_| std::io::ErrorKind::Other)?;
        if let Some(active) = observer.upgrade() {
            return Ok(active);
        }
        let (sender, lifetime) = UnixStream::pair()?;
        let sender = Arc::new(sender);
        *observer = Arc::downgrade(&sender);
        let watch = self.watch.clone();
        tokio::task::spawn_blocking(move || watch.observe(lifetime));
        Ok(sender)
    }

    pub(super) async fn revoked(&self) {
        // Subscribe before verifying: another synchronous reader can drain
        // the kernel queue, but cannot consume an irreversible revocation.
        let changed = self.watch.changed.notified();
        let Ok(_active) = self.subscribe() else {
            self.watch.invalidate();
            return;
        };
        if super::lease::blocking(|| self.verify()).is_ok() {
            changed.await;
        }
    }
}

impl Watch {
    fn observe(&self, lifetime: UnixStream) {
        use rustix::event::{PollFd, PollFlags, poll};
        let mut fds = [
            PollFd::new(&lifetime, PollFlags::IN),
            PollFd::new(&self.events, PollFlags::IN),
        ];
        loop {
            match poll(&mut fds, None) {
                Err(Errno::INTR) => continue,
                Ok(_) if !fds[0].revents().is_empty() => return,
                Ok(_) if fds[1].revents() == PollFlags::IN => {
                    if self.verify().is_err() {
                        return;
                    }
                }
                _ => {
                    self.invalidate();
                    return;
                }
            }
        }
    }

    fn invalidate(&self) {
        *self.invalid.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.changed.notify_waiters();
    }

    fn quiet(&self) -> bool {
        let mut buf = [MaybeUninit::uninit(); 1024];
        let mut reader = inotify::Reader::new(&self.events, &mut buf);
        // Do not let an uncontrolled stream of sibling events block a grant.
        for _ in 0..16_384 {
            match reader.next() {
                Err(Errno::AGAIN) => return true,
                Err(_) => return false,
                Ok(event) => {
                    // All self events, lost watches, unmounts and queue
                    // overflow are unnamed. Ignore only unrelated children.
                    let Some(name) = event.file_name() else {
                        return false;
                    };
                    if self.entries.iter().any(|entry| {
                        event.wd() == entry.parent
                            && entry
                                .path
                                .file_name()
                                .is_some_and(|n| n.as_encoded_bytes() == name.to_bytes())
                    }) {
                        return false;
                    }
                }
            }
        }
        false
    }

    fn verify(&self) -> Result<(), Fault> {
        // A synchronous check can consume the same event a worker awaits.
        // Serialize readers and latch the first failure for all waiters.
        let mut invalid = self.invalid.lock().map_err(|_| Fault::Changed)?;
        if *invalid {
            return Err(Fault::Changed);
        }
        if self.entries.iter().all(Entry::current) && self.quiet() {
            return Ok(());
        }
        *invalid = true;
        drop(invalid);
        self.changed.notify_waiters();
        Err(Fault::Changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, time::Duration};
    use tokio::time::timeout;

    fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("engine");
        fs::copy("/bin/false", &path).unwrap();
        chmod(&path, 0o700);
        (dir, path)
    }

    #[tokio::test]
    async fn a_permission_change_wakes_every_waiter_even_if_restored() {
        let (_dir, path) = fixture();
        let guard = Path::new("/bin/false").canonicalize().unwrap();
        let policy = Policy::capture(&guard, &path, None).unwrap();
        timeout(Duration::from_secs(2), async {
            tokio::join!(biased; policy.revoked(), policy.revoked(), async {
                chmod(&path, 0o600);
                chmod(&path, 0o700);
            });
        })
        .await
        .unwrap();
        assert_eq!(policy.verify(), Err(Fault::Changed));
    }

    #[tokio::test]
    async fn synchronous_verification_cannot_swallow_the_only_revocation() {
        let (_dir, path) = fixture();
        let policy = Policy::capture(&path, &path, None).unwrap();
        timeout(Duration::from_secs(2), async {
            tokio::join!(biased; policy.revoked(), async {
                // Drain inotify before this single-thread reactor can see it.
                chmod(&path, 0o600);
                chmod(&path, 0o700);
                assert_eq!(policy.verify(), Err(Fault::Changed));
            });
        })
        .await
        .unwrap();
    }

    #[test]
    fn executable_mtime_and_transient_parent_renames_revoke() {
        let (_dir, path) = fixture();
        let policy = Policy::capture(&path, &path, None).unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        assert_eq!(policy.verify(), Err(Fault::Changed));

        let nested = path.with_file_name("nested");
        fs::create_dir(&nested).unwrap();
        let engine = nested.join("engine");
        fs::rename(&path, &engine).unwrap();
        let policy = Policy::capture(&engine, &engine, None).unwrap();
        fs::rename(&nested, &path).unwrap();
        fs::rename(&path, &nested).unwrap();
        assert_eq!(policy.verify(), Err(Fault::Changed));
    }

    #[test]
    fn archive_children_can_change_but_the_directory_must_stay_private() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().canonicalize().unwrap();
        chmod(&archive, 0o700);
        let binary = Path::new("/bin/false").canonicalize().unwrap();
        let policy = Policy::capture(&binary, &binary, Some(&archive)).unwrap();
        let record = archive.join("record");
        fs::write(&record, "pending").unwrap();
        chmod(&record, 0o600);
        fs::rename(&record, archive.join("complete")).unwrap();
        policy.verify().unwrap();
        chmod(&archive, 0o750);
        assert!(matches!(
            Policy::capture(&binary, &binary, Some(&archive)),
            Err(Fault::Denied)
        ));
        chmod(&archive, 0o700);
        assert_eq!(policy.verify(), Err(Fault::Changed));
    }

    #[test]
    fn refuses_privileged_world_writable_or_non_executable_files() {
        let (_dir, path) = fixture();
        for mode in [0o4700, 0o2700, 0o702, 0o600] {
            chmod(&path, mode);
            assert!(matches!(
                Policy::capture(&path, &path, None),
                Err(Fault::Denied)
            ));
        }
    }
}
