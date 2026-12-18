//! Linux Workspace bursts only. Never share extracted code between workers.
use super::{Failure, Registry, private_home};
use cataly_core::pressure::{HEADROOM, PER_STARTING};
use cataly_protocol::MAX_JOBS;
use rustix::fs::{StatFs, fstat, fstatfs};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::Ordering;

const ROOT: &str = "/dev/shm";
// OMP 19.8.2 expands ~170 MB per private home. Budget one extra startup
// allowance per slot for the entire registry, even for partially filled queues.
const HOMES: u64 = PER_STARTING * MAX_JOBS as u64;
const MEMORY: u64 = HEADROOM + 2 * HOMES;
const SPACE: u64 = HEADROOM + HOMES;

fn mount(path: &str) -> Option<StatFs> {
    let dir = crate::project::open_local_dir(path).ok()?;
    let stat = fstat(&dir).ok()?;
    let fs = fstatfs(&dir).ok()?;
    usable(stat.st_uid, stat.st_mode, fs.f_flags as u64).then_some(fs)
}

fn usable(uid: u32, mode: u32, flags: u64) -> bool {
    uid == 0 && mode & libc::S_ISVTX != 0 && flags & (libc::ST_NOEXEC | libc::ST_RDONLY) == 0
}

fn tmpfs(fs: &StatFs) -> bool {
    fs.f_type as u64 == libc::TMPFS_MAGIC as u64
}

impl Registry {
    pub(super) fn queued_home(&self, available: Option<u64>) -> Result<tempfile::TempDir, Failure> {
        if self.workspace && !self.scratch_failed.load(Ordering::Relaxed) && eligible(available) {
            match super::super::private_home_in(ROOT) {
                // Only a clean pre-launch failure can use the original root.
                Err(Failure::Profile) => self.scratch_failed.store(true, Ordering::Relaxed),
                result => return result,
            }
        }
        private_home()
    }

    // A mount may satisfy statfs but still forbid the engine's executable
    // mappings. Change future choices, never replay an attempted launch.
    pub(super) fn failed_start(&self, home: &Path) {
        if home.parent() == Some(Path::new(ROOT)) {
            self.scratch_failed.store(true, Ordering::Relaxed);
        }
    }
}

fn eligible(available: Option<u64>) -> bool {
    available.is_some_and(|bytes| bytes >= MEMORY)
        && mount("/tmp").is_some_and(|fs| !tmpfs(&fs))
        && mount(ROOT).is_some_and(|fs| tmpfs(&fs) && space_for_homes(fs.f_bavail, fs.f_bsize))
}

fn space_for_homes(blocks: u64, size: impl TryInto<u64>) -> bool {
    size.try_into()
        .is_ok_and(|size| size > 0 && blocks >= SPACE.div_ceil(size))
}

// Recheck the actual home in the exec child, not available capacity: other
// launches can consume the reserve between the decision and exec.
pub(super) fn valid_home(home: &Path) -> bool {
    home.parent() == Some(Path::new(ROOT))
        && mount(ROOT).is_some_and(|fs| tmpfs(&fs))
        && home.symlink_metadata().is_ok_and(|metadata| {
            metadata.is_dir()
                && metadata.uid() == rustix::process::getuid().as_raw()
                && metadata.mode() & 0o7777 == 0o700
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_scratch_launch_disables_only_that_connection() {
        let registry = Registry {
            workspace: true,
            ..Registry::default()
        };
        registry.failed_start(Path::new("/tmp/cataly-probe-a"));
        assert!(!registry.scratch_failed.load(Ordering::Relaxed));
        registry.failed_start(Path::new("/dev/shm/cataly-probe-b"));
        let home = registry.queued_home(Some(u64::MAX)).unwrap();
        assert_eq!(home.path().parent(), Some(Path::new("/tmp")));
        home.close().unwrap();
        assert!(registry.scratch_failed.load(Ordering::Relaxed));
    }

    #[test]
    fn unavailable_or_restricted_scratch_never_overrides_the_default() {
        assert!(!eligible(None));
        assert!(!eligible(Some(MEMORY - 1)));
        assert!(!usable(1, 0o1777, 0));
        assert!(!usable(0, 0o777, 0));
        assert!(!usable(0, 0o1777, libc::ST_NOEXEC));
        assert!(!usable(0, 0o1777, libc::ST_RDONLY));
        assert!(usable(0, 0o1777, libc::ST_NOSUID | libc::ST_NODEV));
        assert!(!space_for_homes(u64::MAX, -1));
        assert!(!space_for_homes(1, 0));
        assert!(!space_for_homes(SPACE / 4096 - 1, 4096));
        assert!(space_for_homes(SPACE / 4096, 4096));
        assert!(!valid_home(Path::new("/dev/shm-other/cataly-probe-abcd")));
        assert!(!valid_home(Path::new("/dev/shm/a/cataly-probe-abcd")));
    }
}
