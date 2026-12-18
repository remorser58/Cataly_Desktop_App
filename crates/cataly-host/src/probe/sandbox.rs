#[cfg(feature = "linux-bundled-omp")]
mod bundle;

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
    restrict(regular_file(engine)?, home, Workload::Worker)
}

/// Only Workspace may opt into a root-managed bundle. Once selected, a
/// failed Landlock grant aborts the launch; never retry in a different mode.
pub(super) fn confine_workspace(engine: &Path, home: &Path) -> io::Result<bool> {
    #[cfg(feature = "linux-bundled-omp")]
    if let Some((program, addon)) = bundle::open(engine) {
        restrict(program, home, Workload::Bundle(addon))?;
        return Ok(true);
    }
    confine(engine, home)?;
    Ok(false)
}

enum Workload<'a> {
    Worker,
    #[cfg(feature = "linux-bundled-omp")]
    Bundle(File),
    Check(&'a Path),
}

/// No writable tree and no procfs access for a snapshot check. The caller
/// executes the same pinned tool after privilege and syscall restrictions.
pub(super) fn confine_copy(tool: &File, tool_path: &Path, workspace: &Path) -> io::Result<()> {
    restrict(tool.try_clone()?, workspace, Workload::Check(tool_path))
}

fn restrict(engine: File, home: &Path, workload: Workload<'_>) -> io::Result<()> {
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
    let check_tool = match workload {
        Workload::Check(path) => Some(path),
        Workload::Worker => None,
        #[cfg(feature = "linux-bundled-omp")]
        Workload::Bundle(addon) => {
            // dlopen needs ReadFile, not directory listing or execve.
            allow(addon, AccessFs::ReadFile.into())?;
            None
        }
    };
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

    #[cfg(all(
        feature = "linux-bundled-omp",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn bundled_grant_is_read_only_and_name_replacement_cannot_inherit_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let engine = dir.path().join("omp");
        let addon = dir.path().join(bundle::ADDON);
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&engine, "engine").unwrap();
        fs::write(&addon, "addon").unwrap();
        fs::set_permissions(&engine, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&addon, fs::Permissions::from_mode(0o600)).unwrap();
        let (program, library) = bundle::open_fixture(dir.path()).unwrap();
        let old = dir.path().join("old");
        fs::rename(&addon, &old).unwrap();
        fs::write(&addon, "replacement").unwrap();
        thread::scope(|scope| {
            scope.spawn(|| {
                restrict(program, home.path(), Workload::Bundle(library)).unwrap();
                assert_eq!(fs::read(&old).unwrap(), b"addon");
                assert_eq!(fs::read(&engine).unwrap(), b"engine");
                assert_eq!(
                    fs::read(&addon).unwrap_err().kind(),
                    ErrorKind::PermissionDenied
                );
                assert_eq!(
                    fs::write(&old, "changed").unwrap_err().kind(),
                    ErrorKind::PermissionDenied
                );
                assert_eq!(
                    fs::read_dir(dir.path()).unwrap_err().kind(),
                    ErrorKind::PermissionDenied
                );
            });
        });
        assert_eq!(fs::read(old).unwrap(), b"addon");
        assert_eq!(fs::read(addon).unwrap(), b"replacement");
    }

    // Run the actual RPC exchange without installing a root-owned test pair.
    // Only the test anchor/owner changes. Production never accepts this env.
    #[cfg(feature = "linux-bundled-omp")]
    #[test]
    #[ignore = "requires CATALY_TEST_OMP_BUNDLE: dedicated, trusted, developer-owned directory"]
    fn live_native_bundle() {
        use crate::probe::{PROBE_BUDGET, prepare_diagnostic, private_home, session_id, supervise};
        use std::os::unix::process::CommandExt;
        let dir = std::path::PathBuf::from(std::env::var_os("CATALY_TEST_OMP_BUNDLE").unwrap());
        assert!(dir.is_absolute());
        let engine = dir.join("omp");
        if let Ok(session) = std::env::var("CATALY_BUNDLE_CHILD") {
            let home = std::env::current_dir().unwrap();
            assert!(cataly_core::valid_session(&session));
            assert!(
                home.parent() == Some(Path::new("/tmp"))
                    && home
                        .file_name()
                        .unwrap()
                        .as_encoded_bytes()
                        .starts_with(b"cataly-probe-")
            );
            // libtest's own banner is discarded. Only the engine owns stdout.
            rustix::stdio::dup2_stdout(io::stderr()).unwrap();
            rustix::stdio::dup2_stderr(File::options().write(true).open("/dev/null").unwrap())
                .unwrap();
            require_stdio_only().unwrap();
            let (program, library) = bundle::open_fixture(&dir).unwrap();
            restrict(program, &home, Workload::Bundle(library)).unwrap();
            supervise::threads_only().unwrap();
            supervise::deny_new_sockets().unwrap();
            panic!(
                "{}",
                prepare_diagnostic(&engine, &home, &session, true)
                    .into_std()
                    .exec()
            );
        }
        let session = session_id().unwrap();
        let home = private_home().unwrap();
        let (_, module) = module_path!().split_once("::").unwrap();
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .env_clear()
            .current_dir(home.path())
            .env("CATALY_TEST_OMP_BUNDLE", &dir)
            .env("CATALY_BUNDLE_CHILD", &session)
            .args(["-c", "exec \"$@\" 2>&1 >/dev/null", "probe"])
            .arg(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(format!("{module}::live_native_bundle"))
            .args(["--ignored", "--test-threads=1", "--nocapture"]);
        tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap()
            .block_on(supervise::run(command, &session, PROBE_BUDGET, None))
            .unwrap();
        assert!(!home.path().join(".omp/natives").try_exists().unwrap());
        home.close().unwrap();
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
