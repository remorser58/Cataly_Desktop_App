use landlock::{
    ABI, Access, AccessFs, BitFlags, CompatLevel, Compatible, PathBeneath, Ruleset, RulesetAttr,
    RulesetCreatedAttr, RulesetStatus,
};
use std::fs::File;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use rustix::fs::{Dir, Mode, OFlags, fstatfs, open};
use std::io::{Error, ErrorKind};
use std::os::fd::AsRawFd;

pub(super) fn require_stdio_only() -> std::io::Result<()> {
    let fd = open(
        "/proc/self/fd",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )?;
    if fstatfs(&fd)?.f_type as u64 != libc::PROC_SUPER_MAGIC as u64 {
        return Err(Error::other("procfs unavailable"));
    }
    let mut dir = Dir::new(fd)?;
    let own = dir.fd()?.as_raw_fd();
    while let Some(entry) = dir.read() {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let n: i32 = std::str::from_utf8(name)
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "unexpected fd table entry"))?;
        if n > 2 && n != own {
            return Err(Error::other("inherited file descriptor present"));
        }
    }
    Ok(())
}

// Validate the same inode we grant. A directory rule would cover its entire tree.
fn regular_file(path: &Path) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file for Landlock",
        ));
    }
    Ok(file)
}

/// Irreversible for the calling thread and its descendants. Call only in the
/// single-threaded exec worker, with a fresh private home and no inherited data FDs.
pub(super) fn confine(engine: &Path, home: &Path) -> io::Result<()> {
    restrict(regular_file(engine)?, home, None)
}

/// No writable tree and no procfs access for a snapshot check. The caller
/// executes the same pinned tool after privilege and syscall restrictions.
pub(super) fn confine_copy(tool: &File, tool_path: &Path, workspace: &Path) -> io::Result<()> {
    restrict(tool.try_clone()?, workspace, Some(tool_path))
}

fn restrict(engine: File, home: &Path, check_tool: Option<&Path>) -> io::Result<()> {
    let home = File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(home)?;
    // ABI 5 covers cross-directory moves, truncation and device ioctls. The
    // worker's separate seccomp policy handles socket and other syscall access.
    let mut rules = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(ABI::V5))
        .map_err(|e| io::Error::new(io::ErrorKind::Unsupported, e))?
        .create()
        .map_err(io::Error::other)?;
    let mut allow = |file: File, rights: BitFlags<AccessFs>| -> io::Result<()> {
        (&mut rules)
            .add_rule(PathBeneath::new(file, rights))
            .map_err(io::Error::other)?;
        Ok(())
    };
    let executable = AccessFs::ReadFile | AccessFs::Execute;
    allow(engine, executable)?;
    let mut workspace = AccessFs::ReadDir | AccessFs::ReadFile;
    if check_tool.is_none() {
        workspace |= AccessFs::WriteFile
            | AccessFs::Truncate
            | AccessFs::MakeDir
            | AccessFs::MakeReg
            | AccessFs::RemoveDir
            | AccessFs::RemoveFile
            | AccessFs::Refer;
        // Bun reads its own mappings. Exec preserves the worker's PID.
        let maps = File::open("/proc/self/maps")?;
        if !maps.metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        allow(maps, AccessFs::ReadFile.into())?;
    }
    allow(home, workspace)?;

    // Installed interpreters discover modules by listing their own versioned
    // runtime directory. Never grant traversal of the full library tree.
    if let Some(tool) = check_tool
        && tool.parent() == Some(Path::new("/usr/bin"))
        && let Some(name) = tool.file_name()
    {
        match File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(Path::new("/usr/lib").join(name))
        {
            Ok(dir) => allow(dir, AccessFs::ReadDir.into())?,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(e) => return Err(e),
        }
    }
    // Shared objects need read access, not directory listing or execution.
    // Only the ELF interpreter itself also needs execution permission.
    for path in ["/lib", "/lib64", "/usr/lib", "/usr/lib64"] {
        match File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
            .open(path)
        {
            Ok(dir) => allow(dir, AccessFs::ReadFile.into())?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    for path in ["/lib64/ld-linux-x86-64.so.2", "/lib/ld-linux-aarch64.so.1"] {
        match regular_file(Path::new(path)) {
            Ok(loader) => allow(loader, executable)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    let status = rules.restrict_self().map_err(io::Error::other)?;
    if status.ruleset != RulesetStatus::FullyEnforced || !status.no_new_privs {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Landlock was not fully enforced",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::thread;

    #[test]
    fn worker_can_only_write_its_home_and_cannot_read_engine_siblings() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("private");
        let engine = root.path().join("engine");
        let sibling = root.path().join("secret");
        let link = home.join("link");
        fs::create_dir(&home).unwrap();
        fs::write(&engine, b"trusted").unwrap();
        fs::write(&sibling, b"outside").unwrap();
        symlink(&sibling, &link).unwrap();

        thread::scope(|scope| {
            scope.spawn(|| {
                let supported = Ruleset::default()
                    .set_compatibility(CompatLevel::HardRequirement)
                    .handle_access(AccessFs::from_all(ABI::V5))
                    .is_ok();
                let result = confine(&engine, &home);
                if !supported {
                    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Unsupported);
                    return;
                }
                result.unwrap();
                let profile = home.join("profile");
                fs::create_dir(&profile).unwrap();
                fs::write(profile.join("state"), b"session").unwrap();
                assert_eq!(fs::read(profile.join("state")).unwrap(), b"session");
                assert_eq!(fs::read(&engine).unwrap(), b"trusted");
                File::open("/proc/self/maps").unwrap();

                let denied = io::ErrorKind::PermissionDenied;
                for path in [
                    sibling.as_path(),
                    link.as_path(),
                    Path::new("/proc/self/status"),
                    Path::new("/etc/passwd"),
                ] {
                    assert_eq!(File::open(path).unwrap_err().kind(), denied);
                }
                for path in [&engine, &sibling, &link, &root.path().join("new")] {
                    assert_eq!(fs::write(path, b"changed").unwrap_err().kind(), denied);
                }
            });
        });
        assert_eq!(fs::read(&sibling).unwrap(), b"outside");
        fs::write(&sibling, b"parent").unwrap();
    }

    #[test]
    fn directory_cannot_be_granted_as_the_engine() {
        let root = tempfile::tempdir().unwrap();
        thread::scope(|scope| {
            scope.spawn(|| {
                let err = confine(root.path(), root.path()).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            });
        });
    }
}
