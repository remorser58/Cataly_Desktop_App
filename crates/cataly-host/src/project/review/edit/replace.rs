//! One existing file per exchange. renameat2 is not compare-and-swap: keep
//! the displaced inode until both names and both byte sequences are checked.
use super::Change;
use crate::project::{Project, proc_path, same, unchanged};
use cataly_protocol::{ApplyStatus, Fault};
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags, Stat};
use std::{fs::File, io::Write, os::unix::fs::FileExt};

fn regular(st: &Stat) -> bool {
    FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
        && st.st_nlink == 1
        && st.st_uid == rustix::process::geteuid().as_raw()
        && st.st_mode & 0o7202 == 0o200
}

fn parent(project: &Project, path: &str) -> Result<File, Fault> {
    project.verify()?;
    let mut pinned = project.fd.try_clone().map_err(|_| Fault::Unavailable)?;
    let mut components = path.split('/');
    components.next_back(); // leaf is opened separately with O_PATH
    for component in components {
        check_directory(&fs::fstat(&pinned).map_err(|_| Fault::Denied)?)?;
        pinned = fs::openat2(
            &pinned,
            component,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
        )
        .map_err(|_| Fault::Denied)?;
    }
    let fd = fs::open(
        proc_path(&pinned),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| Fault::Denied)?;
    check_directory(&fs::fstat(&fd).map_err(|_| Fault::Denied)?)?;
    Ok(File::from(fd))
}

fn check_directory(st: &Stat) -> Result<(), Fault> {
    if st.st_uid != rustix::process::geteuid().as_raw() || st.st_mode & 0o022 != 0 {
        return Err(Fault::Denied);
    }
    Ok(())
}

fn stat(f: &File) -> Result<Stat, Fault> {
    fs::fstat(f).map_err(|_| Fault::Storage)
}
fn named(dir: &File, name: &str) -> Result<Stat, Fault> {
    fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| Fault::Changed)
}

// An exchange changes ctime. Within each check, however, require fully
// stable metadata and compare every byte through the retained descriptor.
fn matches_file(
    file: &File,
    dir: &File,
    name: &str,
    expected: &Stat,
    bytes: &[u8],
) -> Result<(), Fault> {
    let st = stat(file)?;
    if !regular(&st)
        || !same(&st, expected)
        || st.st_size != bytes.len() as i64
        || st.st_mode != expected.st_mode
        || st.st_gid != expected.st_gid
        || st.st_mtime != expected.st_mtime
        || st.st_mtime_nsec != expected.st_mtime_nsec
        || !unchanged(&st, &named(dir, name)?)
    {
        return Err(Fault::Changed);
    }
    if fs::flistxattr_query(file).map_err(|_| Fault::Unsupported)? != 0 {
        return Err(Fault::Unsupported);
    }
    let mut block = [0; 8192];
    for (i, part) in bytes.chunks(block.len()).enumerate() {
        let offset = i * block.len();
        file.read_exact_at(&mut block[..part.len()], offset as u64)
            .map_err(|_| Fault::Changed)?;
        if &block[..part.len()] != part {
            return Err(Fault::Changed);
        }
    }
    if !unchanged(&st, &stat(file)?) {
        return Err(Fault::Changed);
    }
    Ok(())
}

fn pin(project: &Project, change: &Change, dir: &File, name: &str) -> Result<File, Fault> {
    let pin = project.beneath(&change.path, OFlags::PATH)?;
    let old = fs::fstat(&pin).map_err(|_| Fault::Changed)?;
    if !unchanged(&old, &change.version) {
        return Err(Fault::Changed);
    }
    if !regular(&old) {
        return Err(Fault::Denied);
    }
    let file = File::from(
        fs::open(
            proc_path(&pin),
            OFlags::RDWR | OFlags::NOCTTY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| Fault::Denied)?,
    );
    file.try_lock().map_err(|_| Fault::Busy)?;
    matches_file(&file, dir, name, &old, change.before.as_bytes())?;
    Ok(file)
}

pub(super) fn check(project: &Project, change: &Change) -> Result<(), Fault> {
    let dir = parent(project, &change.path)?;
    let name = change.path.rsplit('/').next().ok_or(Fault::InvalidPath)?;
    pin(project, change, &dir, name).map(drop)
}

pub(super) fn apply(
    project: &Project,
    change: &Change,
    temporary: &str,
    valid: &impl Fn() -> bool,
) -> ApplyStatus {
    let mut exchanged = false;
    let mut retained = false;
    let result = (|| -> Result<(), Fault> {
        let dir = parent(project, &change.path)?;
        let name = change.path.rsplit('/').next().ok_or(Fault::InvalidPath)?;
        let old = pin(project, change, &dir, name)?;
        if !valid() {
            return Err(Fault::Denied);
        }
        let flags =
            OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::RDWR;
        let mut new = File::from(
            fs::openat(&dir, temporary, flags, Mode::RUSR | Mode::WUSR)
                .map_err(|_| Fault::Storage)?,
        );
        retained = true;
        let result = (|| {
            new.try_lock().map_err(|_| Fault::Busy)?;
            let created = stat(&new)?;
            if created.st_gid != change.version.st_gid
                || fs::flistxattr_query(&new).map_err(|_| Fault::Unsupported)? != 0
            {
                return Err(Fault::Unsupported);
            }
            new.write_all(change.after.as_bytes())
                .map_err(|_| Fault::Storage)?;
            fs::fchmod(&new, Mode::from_raw_mode(change.version.st_mode & 0o777))
                .map_err(|_| Fault::Storage)?;
            new.sync_all().map_err(|_| Fault::Storage)?;
            let staged = stat(&new)?;
            if staged.st_mode != change.version.st_mode {
                return Err(Fault::Denied);
            }
            matches_file(&new, &dir, temporary, &staged, change.after.as_bytes())?;
            if !valid() {
                return Err(Fault::Denied);
            }
            project.verify()?;
            let current = project.beneath(&change.path, OFlags::PATH)?;
            if !unchanged(
                &change.version,
                &fs::fstat(&current).map_err(|_| Fault::Changed)?,
            ) || !unchanged(&staged, &named(&dir, temporary)?)
                || !unchanged(&change.version, &named(&dir, name)?)
            {
                return Err(Fault::Changed);
            }
            fs::renameat_with(&dir, temporary, &dir, name, RenameFlags::EXCHANGE)
                .map_err(|_| Fault::Storage)?;
            exchanged = true;
            dir.sync_all().map_err(|_| Fault::Storage)?;
            matches_file(&new, &dir, name, &staged, change.after.as_bytes())?;
            project.verify()?;
            let current = project.beneath(&change.path, OFlags::PATH)?;
            if !same(&staged, &fs::fstat(&current).map_err(|_| Fault::Changed)?) {
                return Err(Fault::Changed);
            }
            matches_file(
                &old,
                &dir,
                temporary,
                &change.version,
                change.before.as_bytes(),
            )?;
            Ok(())
        })();
        if !exchanged || result.is_ok() {
            let displaced = if exchanged { &old } else { &new };
            if !same(&stat(displaced)?, &named(&dir, temporary)?) {
                return Err(Fault::Changed);
            }
            fs::unlinkat(&dir, temporary, AtFlags::empty()).map_err(|_| Fault::Storage)?;
            retained = false;
            dir.sync_all().map_err(|_| Fault::Storage)?;
        }
        result
    })();
    match result {
        Ok(()) => ApplyStatus::Applied,
        Err(_) if exchanged || retained => ApplyStatus::Uncertain {
            backup: if retained {
                change.path.rsplit_once('/').map_or_else(
                    || temporary.to_owned(),
                    |(dir, _)| format!("{dir}/{temporary}"),
                )
            } else {
                String::new()
            },
        },
        Err(e) => ApplyStatus::Failed(e),
    }
}
