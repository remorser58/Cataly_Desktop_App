//! Opt-in Linux bundle: one root-managed directory holding exactly OMP and
//! its native addon. Workers can then map the installed addon instead of
//! extracting a private copy. Every check runs on pinned descriptors; any
//! doubt returns `None` and keeps the default per-worker policy.

use rustix::fs::{CWD, Dir, FileType, Mode, OFlags, ResolveFlags, Stat, fstat, openat2};
use std::ffi::OsStr;
use std::fs::File;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Component, Path};

const ENGINE: &str = "omp";
#[cfg(target_arch = "x86_64")]
pub(super) const ADDON: &str = "pi_natives.linux-x64.node";
#[cfg(target_arch = "aarch64")]
pub(super) const ADDON: &str = "pi_natives.linux-arm64.node";
// No addon is published for other architectures; the empty name never opens.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(super) const ADDON: &str = "";

/// Pinned `O_PATH` engine and addon, in that order, only for a root-managed
/// bundle reached through a canonical path by an unprivileged host.
pub(super) fn open(engine: &Path) -> Option<(File, File)> {
    let euid = rustix::process::geteuid();
    if euid.is_root() || euid != rustix::process::getuid() {
        return None;
    }
    let parent = canonical(engine)?;
    let root = at(CWD, "/", OFlags::DIRECTORY, ResolveFlags::empty())?;
    validate(root, parent.components().skip(1), 0)
}

/// The same validator, anchored at a private test directory that holds the
/// pair and trusting the test's own account instead of root.
#[cfg(test)]
pub(super) fn open_fixture(dir: &Path) -> Option<(File, File)> {
    let anchor = at(CWD, dir, OFlags::DIRECTORY, ResolveFlags::empty())?;
    validate(
        anchor,
        std::iter::empty(),
        rustix::process::geteuid().as_raw(),
    )
}

// `/…/omp` spelled exactly: no empty, `.` or `..` component, no trailing
// slash. Returns the dedicated directory.
fn canonical(engine: &Path) -> Option<&Path> {
    let bytes = engine.as_os_str().as_encoded_bytes();
    let exact = bytes.first() == Some(&b'/')
        && !bytes
            .split(|&byte| byte == b'/')
            .skip(1)
            .any(|part| matches!(part, b"" | b"." | b".."));
    if !exact || engine.file_name() != Some(OsStr::new(ENGINE)) {
        return None;
    }
    engine.parent()
}

// One component per call. Without `O_NOFOLLOW`, `RESOLVE_NO_SYMLINKS` fails
// on a link instead of returning a descriptor to it.
fn at<P: rustix::path::Arg>(
    dir: impl AsFd,
    name: P,
    flags: OFlags,
    resolve: ResolveFlags,
) -> Option<OwnedFd> {
    openat2(
        dir,
        name,
        OFlags::PATH | OFlags::CLOEXEC | flags,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS | resolve,
    )
    .ok()
}

// Owned by the trusted account, writable by nobody else, on a local filesystem.
fn trusted(fd: &OwnedFd, owner: u32, kind: FileType) -> Option<Stat> {
    let stat = fstat(fd).ok()?;
    (FileType::from_raw_mode(stat.st_mode) == kind
        && stat.st_uid == owner
        && stat.st_mode & 0o022 == 0
        && crate::project::local_filesystem(fd).ok()?)
    .then_some(stat)
}

// A single name, no special bits, and on the directory's own mount: a
// file bind-mounted over the entry fails `RESOLVE_NO_XDEV`.
fn file(
    dir: &OwnedFd,
    name: &str,
    owner: u32,
    caller_owns: bool,
    need: u32,
) -> Option<(OwnedFd, u64)> {
    let fd = at(dir, name, OFlags::empty(), ResolveFlags::NO_XDEV)?;
    let stat = trusted(&fd, owner, FileType::RegularFile)?;
    (stat.st_nlink == 1 && stat.st_mode & 0o7000 == 0 && granted(stat.st_mode, caller_owns, need))
        .then_some((fd, stat.st_ino))
}

// rustix's faccessat accepts no `AT_EMPTY_PATH`, so a pinned descriptor has
// no effective-access query. Owner bits decide for the owner; otherwise
// either the group or the other class may apply, so both must grant `need`.
fn granted(mode: u32, caller_owns: bool, need: u32) -> bool {
    let bits = if caller_owns {
        need << 6
    } else {
        (need << 3) | need
    };
    mode & bits == bits
}

fn validate<'a>(
    mut dir: OwnedFd,
    parents: impl Iterator<Item = Component<'a>>,
    owner: u32,
) -> Option<(File, File)> {
    trusted(&dir, owner, FileType::Directory)?;
    for part in parents {
        let Component::Normal(name) = part else {
            return None;
        };
        dir = at(&dir, name, OFlags::DIRECTORY, ResolveFlags::empty())?;
        trusted(&dir, owner, FileType::Directory)?;
    }
    let caller_owns = owner == rustix::process::geteuid().as_raw();
    // Bun reads its own executable for the embedded payload. Mapping the
    // addon needs read access, not the execute bit.
    let (engine, engine_ino) = file(&dir, ENGINE, owner, caller_owns, 0o5)?;
    let (addon, addon_ino) = file(&dir, ADDON, owner, caller_owns, 0o4)?;
    only_pair(&dir, engine_ino, addon_ino)?;
    Some((engine.into(), addon.into()))
}

// List only the final, already checked directory. Stop at the first entry
// that is not one of the two pinned inodes.
fn only_pair(dir: &OwnedFd, engine: u64, addon: u64) -> Option<()> {
    let list = openat2(
        dir,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS | ResolveFlags::NO_XDEV,
    )
    .ok()?;
    if !crate::project::local_filesystem(&list).ok()? {
        return None;
    }
    let mut entries = Dir::new(list).ok()?;
    let mut seen = 0;
    while let Some(entry) = entries.read() {
        let entry = entry.ok()?;
        let name = entry.file_name().to_bytes();
        let expected = if name == b"." || name == b".." {
            continue;
        } else if name == ENGINE.as_bytes() {
            engine
        } else if name == ADDON.as_bytes() {
            addon
        } else {
            return None;
        };
        if entry.ino() != expected {
            return None;
        }
        seen += 1;
    }
    (seen == 2).then_some(())
}

// No addon name exists for other architectures.
#[cfg(all(test, any(target_arch = "x86_64", target_arch = "aarch64")))]
mod tests {
    use super::*;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::path::PathBuf;

    // A silently dropped bit would let a rejection pass for the wrong reason.
    fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
        assert_eq!(fs::symlink_metadata(path).unwrap().mode() & 0o7777, mode);
    }

    // `root/bundle` is the dedicated directory; `root` holds link targets.
    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("bundle");
        fs::create_dir(&dir).unwrap();
        chmod(&dir, 0o755);
        fs::write(dir.join(ENGINE), b"engine").unwrap();
        chmod(&dir.join(ENGINE), 0o755);
        fs::write(dir.join(ADDON), b"addon").unwrap();
        chmod(&dir.join(ADDON), 0o644);
        (root, dir)
    }

    #[test]
    fn exact_private_pair_is_pinned_in_order_but_not_root_managed() {
        let (_root, dir) = fixture();
        let (engine, addon) = open_fixture(&dir).expect("trusted fixture pair");
        let ino = |name| fs::metadata(dir.join(name)).unwrap().ino();
        assert_eq!(engine.metadata().unwrap().ino(), ino(ENGINE));
        assert_eq!(addon.metadata().unwrap().ino(), ino(ADDON));
        // Production trusts root alone and never runs as root.
        assert!(open(&dir.join(ENGINE)).is_none());
    }

    #[test]
    fn every_ancestor_must_be_protected_even_when_the_pair_is_valid() {
        let (root, dir) = fixture();
        chmod(root.path(), 0o700);
        let parent = root.path().join("installed");
        fs::create_dir(&parent).unwrap();
        chmod(&parent, 0o755);
        fs::rename(&dir, parent.join("version")).unwrap();
        let check = || {
            let fd = at(CWD, root.path(), OFlags::DIRECTORY, ResolveFlags::empty()).unwrap();
            validate(
                fd,
                Path::new("installed/version").components(),
                rustix::process::geteuid().as_raw(),
            )
        };
        let (engine, _) = check().expect("protected nested installation");
        assert_eq!(
            engine.metadata().unwrap().ino(),
            fs::metadata(parent.join("version/omp")).unwrap().ino()
        );
        chmod(&parent, 0o775);
        assert!(check().is_none());
        chmod(&parent, 0o755);
        fs::rename(&parent, &dir).unwrap();
        symlink(&dir, &parent).unwrap();
        assert!(check().is_none());
    }

    #[test]
    fn only_a_canonical_absolute_engine_path_is_considered() {
        assert_eq!(
            canonical(Path::new("/opt/cataly/omp")),
            Some(Path::new("/opt/cataly"))
        );
        for path in [
            "omp",
            "opt/omp",
            "/",
            "/omp/",
            "//opt/omp",
            "/opt//omp",
            "/opt/./omp",
            "/opt/../omp",
            "/opt/omp/.",
            "/opt/OMP",
            "/opt/omp.bin",
        ] {
            assert!(canonical(Path::new(path)).is_none(), "{path}");
        }
    }

    #[test]
    fn every_class_that_may_apply_must_grant_access() {
        // Root-managed pair, unprivileged caller: group or other may apply.
        assert!(granted(0o755, false, 0o5));
        assert!(granted(0o444, false, 0o4));
        for mode in [0o400, 0o440, 0o404] {
            assert!(!granted(mode, false, 0o4), "{mode:o}");
        }
        for mode in [0o711, 0o750, 0o705, 0o744] {
            assert!(!granted(mode, false, 0o5), "{mode:o}");
        }
        // The owner's own bits decide for the owner alone.
        assert!(granted(0o400, true, 0o4));
        assert!(granted(0o500, true, 0o5));
        assert!(!granted(0o044, true, 0o4));
        assert!(!granted(0o300, true, 0o5));
    }

    // Each case starts from an accepted pair, so only `mutate` disqualifies it.
    fn reject(case: &str, mutate: impl FnOnce(&Path, &Path)) {
        let (root, dir) = fixture();
        assert!(open_fixture(&dir).is_some(), "{case}: control");
        mutate(root.path(), &dir);
        assert!(open_fixture(&dir).is_none(), "{case}");
    }

    fn replace_with_link(root: &Path, path: &Path) {
        let target = root.join("target");
        fs::rename(path, &target).unwrap();
        symlink(&target, path).unwrap();
    }

    #[test]
    fn links_entries_aliases_and_permissions_disqualify_the_pair() {
        let other = if cfg!(target_arch = "x86_64") {
            "pi_natives.linux-arm64.node"
        } else {
            "pi_natives.linux-x64.node"
        };
        reject("engine link", |root, dir| {
            replace_with_link(root, &dir.join(ENGINE));
        });
        reject("addon link", |root, dir| {
            replace_with_link(root, &dir.join(ADDON));
        });
        reject("engine second name", |root, dir| {
            fs::hard_link(dir.join(ENGINE), root.join("copy")).unwrap();
        });
        reject("addon second name", |root, dir| {
            fs::hard_link(dir.join(ADDON), root.join("copy")).unwrap();
        });
        reject("third entry", |_, dir| {
            fs::write(dir.join("notes"), b"").unwrap();
        });
        reject("missing addon", |_, dir| {
            fs::remove_file(dir.join(ADDON)).unwrap();
        });
        reject("addon directory", |_, dir| {
            fs::remove_file(dir.join(ADDON)).unwrap();
            fs::create_dir(dir.join(ADDON)).unwrap();
        });
        reject("case alias", |_, dir| {
            fs::rename(dir.join(ENGINE), dir.join("OMP")).unwrap();
        });
        reject("other architecture", |_, dir| {
            fs::rename(dir.join(ADDON), dir.join(other)).unwrap();
        });
        for (case, name, mode) in [
            ("engine not executable", ENGINE, 0o644),
            ("engine not readable", ENGINE, 0o311),
            ("engine group writable", ENGINE, 0o775),
            ("engine setuid", ENGINE, 0o4755),
            ("addon world writable", ADDON, 0o646),
            ("addon unreadable", ADDON, 0o000),
            ("addon setgid", ADDON, 0o2644),
            ("addon sticky", ADDON, 0o1644),
        ] {
            reject(case, |_, dir| chmod(&dir.join(name), mode));
        }
        reject("directory group writable", |_, dir| chmod(dir, 0o775));
        reject("directory world writable", |_, dir| chmod(dir, 0o757));
        reject("anchor link", replace_with_link);
    }
}
