//! Opt-in macOS get_state diagnostics, not App Sandbox enforcement.
//! `/usr/bin/sandbox-exec` applies a fixed Seatbelt profile and executes this
//! host as `diagnostic-exec`. That process proves network, fork and
//! out-of-scope file access are refused in itself, reports `CONFINED`, then
//! replaces itself with OMP. Any failure stops before OMP starts.
//!
//! Only the opt-in `macos-bundled-omp` build lets OMP read and map one
//! trusted addon beside its executable; the standard build never grants it.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Error, ErrorKind, Write};
use std::net::{Ipv4Addr, Ipv6Addr, TcpListener, TcpStream, UdpSocket};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub(super) const CONFINED: &[u8] = b"confined\n";

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
const PROFILE: &str = include_str!("darwin.sb");
// getcwd and Seatbelt both report the resolved temporary directory.
const TEMP: &str = "/private/tmp";
const PREFIX: &[u8] = b"cataly-probe-";
const LAUNCHER: &str = "diagnostic-exec";
// Inert for the host and for a test harness if fork were ever permitted.
const FORK_PROBE: &str = "--help";
// The exact sibling OMP's compiled loader tries once extraction into its
// natives directory fails. One file, never its directory.
#[cfg(feature = "macos-bundled-omp")]
const NATIVES: &str = if cfg!(target_arch = "aarch64") {
    "pi_natives.darwin-arm64.node"
} else {
    "pi_natives.darwin-x64.node"
};
// Host-to-trampoline opt-in, set only on the env-cleared Seatbelt launch.
// OMP's own environment is rebuilt from empty and never inherits it.
#[cfg(feature = "macos-bundled-omp")]
const BOUND: &str = "CATALY_BUNDLED_NATIVES";

/// Unspawned confined chain. Paths are preflighted here because a missing
/// engine would otherwise surface only as a sandboxed exec failure.
pub(super) fn command(
    engine: &Path,
    home: &Path,
    session: &str,
) -> Result<tokio::process::Command, super::Failure> {
    use super::Failure;
    let natives = bind(engine, home).map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            Failure::Missing
        } else {
            Failure::Isolation
        }
    })?;
    if private_home(home).is_err() || !cataly_core::valid_session(session) {
        return Err(Failure::Profile);
    }
    cataly_protocol::trusted_executable(Path::new(SANDBOX_EXEC)).map_err(|_| Failure::Isolation)?;
    let host = host().map_err(|_| Failure::Isolation)?;
    let mut command = confined(&host, engine, home, natives.as_deref());
    command.arg(LAUNCHER).arg(engine).arg(session);
    Ok(command)
}

/// Runs inside the Seatbelt child. Never falls back to an unconfined exec.
pub(crate) fn exec(engine: &Path, session: &str) -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    let extra = extra_fds()?;
    if !extra.is_empty() {
        return Err(Error::other("inherited file descriptor present"));
    }
    if rustix::process::geteuid() != rustix::process::getuid() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let home = std::env::current_dir()?;
    private_home(&home)?;
    if !cataly_core::valid_session(session) || normal(engine).as_os_str() != engine.as_os_str() {
        return Err(ErrorKind::InvalidInput.into());
    }
    // Re-verify the host's decision; it must match the profile's grant.
    let natives = bind(engine, &home)?;
    #[cfg(feature = "macos-bundled-omp")]
    if natives.is_some() != std::env::var_os(BOUND).is_some_and(|value| value == "1") {
        return Err(ErrorKind::PermissionDenied.into());
    }
    confinement(&home, &host()?)?;
    let mut stdout = io::stdout().lock();
    stdout.write_all(CONFINED)?;
    stdout.flush()?;
    drop(stdout);
    Err(
        super::prepare_diagnostic(engine, &home, session, natives.is_some())
            .into_std()
            .exec(),
    )
}

// Seatbelt literal rules use the kernel's spelling even on case-folding
// volumes. Reject aliases before reporting confinement to the parent.
pub(super) fn check_engine(path: &Path) -> io::Result<()> {
    trusted_engine(path).map(drop)
}

/// The engine, then the addon an opt-in build grants beside it. An absent
/// addon is no grant; any other untrusted state rejects the installation.
fn trusted_engine(path: &Path) -> io::Result<Option<PathBuf>> {
    cataly_protocol::trusted_executable(path)?;
    let engine = exact(path)?;
    #[cfg(feature = "macos-bundled-omp")]
    {
        natives(path, engine.metadata()?.uid())
    }
    #[cfg(not(feature = "macos-bundled-omp"))]
    {
        drop(engine);
        Ok(None)
    }
}

// The worker can write its home. It must never map code from there.
fn bind(engine: &Path, home: &Path) -> io::Result<Option<PathBuf>> {
    let natives = trusted_engine(engine)?;
    if natives
        .as_deref()
        .is_some_and(|path| path.starts_with(home))
    {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(natives)
}

fn exact(path: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, getpath, open};
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW_ANY | OFlags::NONBLOCK | OFlags::NOCTTY,
        Mode::empty(),
    )?;
    if getpath(&fd)?.as_bytes() != path.as_os_str().as_encoded_bytes() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(fd.into())
}

// The sibling shares the engine's verified directory. Present in any form,
// including a dangling link or a case-folded alias, it must be trusted;
// that failure is never reported as a missing engine.
#[cfg(feature = "macos-bundled-omp")]
fn natives(engine: &Path, owner: u32) -> io::Result<Option<PathBuf>> {
    let path = engine.with_file_name(NATIVES);
    if let Err(error) = path.symlink_metadata()
        && error.kind() == ErrorKind::NotFound
    {
        return Ok(None);
    }
    let meta = exact(&path)
        .and_then(|file| file.metadata())
        .map_err(|_| Error::from(ErrorKind::PermissionDenied))?;
    let me = rustix::process::geteuid().as_raw();
    if !trusted_natives(
        owner,
        me,
        meta.is_file(),
        meta.uid(),
        meta.mode(),
        meta.nlink(),
    ) {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(Some(path))
}

// The engine's policy without the execute bit: a single-name regular file
// with no writer beyond the engine's own. A root engine needs a root addon.
#[cfg(feature = "macos-bundled-omp")]
fn trusted_natives(owner: u32, me: u32, regular: bool, uid: u32, mode: u32, links: u64) -> bool {
    regular && links == 1 && mode & 0o6022 == 0 && (uid == 0 || (uid == me && owner != 0))
}

/// `natives` replaces the neutral engine binding only for a trusted addon.
fn confined(
    host: &Path,
    engine: &Path,
    home: &Path,
    natives: Option<&Path>,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(SANDBOX_EXEC);
    command
        .env_clear()
        .current_dir(home)
        .arg("-D")
        .arg(param("HOME", home))
        .arg("-D")
        .arg(param("ENGINE", engine))
        .arg("-D")
        .arg(param("NATIVES", natives.unwrap_or(engine)))
        .arg("-D")
        .arg(param("HOST", host))
        .arg("-p")
        .arg(PROFILE)
        .arg(host);
    #[cfg(feature = "macos-bundled-omp")]
    if natives.is_some() {
        command.env(BOUND, "1");
    }
    command
}

fn param(key: &str, path: &Path) -> OsString {
    let mut value = OsString::with_capacity(key.len() + 1 + path.as_os_str().len());
    value.push(key);
    value.push("=");
    value.push(path);
    value
}

// Seatbelt compares resolved paths. Drop `.` and repeated separators; the
// trusted-executable check rejects `..` and every symbolic link component.
fn normal(path: &Path) -> PathBuf {
    path.components().collect()
}

fn host() -> io::Result<PathBuf> {
    let host = normal(&std::env::current_exe()?);
    cataly_protocol::trusted_executable(&host)?;
    Ok(host)
}

fn private_home(home: &Path) -> io::Result<()> {
    let named = home
        .file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(PREFIX));
    if !named
        || home.parent() != Some(Path::new(TEMP))
        || normal(home).as_os_str() != home.as_os_str()
    {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let meta = home.symlink_metadata()?;
    if !meta.is_dir()
        || meta.uid() != rustix::process::getuid().as_raw()
        || meta.mode() & 0o7777 != 0o700
    {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

// Darwin lists the calling process's descriptor table under devfs /dev/fd.
fn extra_fds() -> io::Result<Vec<i32>> {
    use rustix::fs::{Dir, Mode, OFlags, fstatfs, open};
    use std::os::fd::AsRawFd;

    let fd = open(
        "/dev/fd",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )?;
    let kind = fstatfs(&fd)?.f_fstypename.map(|c| c as u8);
    if !kind.starts_with(b"devfs\0") && !kind.starts_with(b"fdesc\0") {
        return Err(Error::other("descriptor table unavailable"));
    }
    let mut dir = Dir::new(fd)?;
    let own = dir.fd()?.as_raw_fd();
    let mut extra = Vec::new();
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
            extra.push(n);
        }
    }
    Ok(extra)
}

// Seatbelt exposes no enforcement status. Observe each control in this
// process, after a positive control shows the granted home is usable.
fn confinement(home: &Path, host: &Path) -> io::Result<()> {
    let witness = home.join(".cataly-confined");
    drop(
        File::options()
            .write(true)
            .create_new(true)
            .open(&witness)?,
    );
    fs::remove_file(&witness)?;

    refused(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)), "IPv4 socket")?;
    // A bind denial does not by itself prove outbound TCP is restricted.
    refused(
        TcpStream::connect_timeout(
            &(Ipv4Addr::LOCALHOST, 1).into(),
            std::time::Duration::from_millis(200),
        ),
        "outbound TCP",
    )?;
    refused(UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)), "IPv6 socket")?;
    refused(File::open("/private/etc/passwd"), "read outside home")?;

    let mut name = home.file_name().unwrap_or_default().to_owned();
    name.push(".escape");
    let escape = Path::new(TEMP).join(name);
    let created = File::options().write(true).create_new(true).open(&escape);
    if created.is_ok() {
        let _ = fs::remove_file(&escape);
    }
    refused(created, "write outside home")?;

    // Pre-open stdio so a spawn error can only come from creating the process.
    let null = File::options().read(true).write(true).open("/dev/null")?;
    let spawned = std::process::Command::new(host)
        .arg(FORK_PROBE)
        .env_clear()
        .stdin(null.try_clone()?)
        .stdout(null.try_clone()?)
        .stderr(null)
        .spawn();
    match spawned {
        Ok(mut child) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(Error::other("fork not refused"))
        }
        Err(error) => refused::<()>(Err(error), "fork"),
    }
}

fn refused<T>(result: io::Result<T>, what: &str) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == ErrorKind::PermissionDenied => Ok(()),
        Err(error) => Err(Error::new(
            error.kind(),
            format!("{what} failed without a sandbox denial: {error}"),
        )),
        Ok(_) => Err(Error::other(format!("{what} not refused"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::Permissions;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;

    const CHILD: &str = "CATALY_DARWIN_CONFINED_CHILD";

    fn private() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("cataly-probe-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(TEMP)
            .unwrap()
    }

    #[test]
    fn profile_refuses_network_fork_and_outside_files_in_a_real_child() {
        let home = private();
        let host = fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        let (_, module) = module_path!().split_once("::").unwrap();
        let output = confined(&host, Path::new("/usr/bin/true"), home.path(), None)
            .into_std()
            .arg("--exact")
            .arg(format!("{module}::inside"))
            .args([
                "--ignored",
                "--test-threads=1",
                "--nocapture",
                "--color=never",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let log = || {
            format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        };
        assert!(output.status.success(), "{}", log());
        // A filter that matched nothing would also exit successfully.
        assert!(home.path().join("passed").is_file(), "{}", log());
        let mut escape = home.path().file_name().unwrap().to_owned();
        escape.push(".escape");
        assert!(!Path::new(TEMP).join(escape).exists());
    }

    #[test]
    #[ignore = "runs only inside the Seatbelt child of the test above"]
    fn inside() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let home = std::env::current_dir().unwrap();
        private_home(&home).unwrap();
        confinement(&home, &std::env::current_exe().unwrap()).unwrap();
        File::create(home.join("passed")).unwrap();
    }

    #[test]
    fn descriptor_table_reports_open_files() {
        let file = File::open("/dev/null").unwrap();
        assert!(extra_fds().unwrap().contains(&file.as_raw_fd()));
    }

    #[test]
    fn missing_engine_is_distinct_from_isolation() {
        let home = private();
        let engine = home.path().join("absent/omp");
        let session = super::super::session_id().unwrap();
        assert_eq!(
            command(&engine, home.path(), &session).err(),
            Some(super::super::Failure::Missing)
        );
    }

    #[test]
    fn home_must_be_a_private_resolved_temporary_directory() {
        let home = private();
        let session = super::super::session_id().unwrap();
        let engine = Path::new("/usr/bin/true");
        let aliased = Path::new("/tmp").join(home.path().file_name().unwrap());
        assert_eq!(
            command(engine, &aliased, &session).err(),
            Some(super::super::Failure::Profile)
        );
        fs::set_permissions(home.path(), Permissions::from_mode(0o750)).unwrap();
        assert_eq!(
            command(engine, home.path(), &session).err(),
            Some(super::super::Failure::Profile)
        );
    }

    #[cfg(feature = "macos-bundled-omp")]
    fn rustc(dir: &Path, kind: &str, source: &str, out: &Path, link: &[&std::ffi::OsStr]) {
        let src = dir.join(format!("{kind}.rs"));
        fs::write(&src, source).unwrap();
        let mut arg = OsString::from("link-arg=-Wl");
        for part in link {
            arg.push(",");
            arg.push(part);
        }
        let build =
            std::process::Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
                .args(["--edition=2024", "--crate-type", kind, "--crate-name"])
                .arg(format!("cataly_natives_{kind}"))
                .arg("-C")
                .arg(arg)
                .arg(&src)
                .arg("-o")
                .arg(out)
                .output()
                .unwrap();
        assert!(
            build.status.success(),
            "{kind} fixture: {}",
            String::from_utf8_lossy(&build.stderr)
        );
    }

    // dyld must map a needed library before `main`, so a confined start is
    // evidence of the read and executable-mapping grant, not just a stat.
    #[cfg(feature = "macos-bundled-omp")]
    #[test]
    fn bundled_natives_are_mapped_only_when_bound() {
        let work = tempfile::tempdir_in(TEMP).unwrap();
        let bin = work.path().join("bin");
        fs::create_dir(&bin).unwrap();
        fs::set_permissions(&bin, Permissions::from_mode(0o700)).unwrap();
        let addon = bin.join(NATIVES);
        let engine = bin.join("omp");
        // Inert sources, both built before any sandbox applies.
        rustc(
            work.path(),
            "cdylib",
            "",
            &addon,
            &[std::ffi::OsStr::new("-install_name"), addon.as_os_str()],
        );
        rustc(
            work.path(),
            "bin",
            "fn main() {}\n",
            &engine,
            &[std::ffi::OsStr::new("-needed_library"), addon.as_os_str()],
        );
        // Independent of the developer's umask.
        fs::set_permissions(&addon, Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&engine, Permissions::from_mode(0o700)).unwrap();
        let bound = trusted_engine(&engine).unwrap();
        assert_eq!(bound.as_deref(), Some(addon.as_path()));

        let home = private();
        let run = |natives: Option<&Path>| {
            confined(&engine, &engine, home.path(), natives)
                .into_std()
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap()
        };
        let mapped = run(bound.as_deref());
        assert!(
            mapped.status.success(),
            "{}",
            String::from_utf8_lossy(&mapped.stderr)
        );
        let refused = run(None);
        let log = String::from_utf8_lossy(&refused.stderr);
        assert!(!refused.status.success(), "{log}");
        assert!(log.contains(NATIVES), "{log}");

        // The unbound case also denies reading the library. Make the same
        // library readable as part of HOME to isolate the map restriction.
        // Keep the executable outside this writable tree.
        let outside = work.path().join("needs-addon");
        fs::rename(&engine, &outside).unwrap();
        let writable = confined(&outside, &outside, &bin, None)
            .into_std()
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&writable.stderr);
        assert!(!writable.status.success(), "{log}");
        assert!(log.contains(NATIVES), "{log}");
    }

    #[cfg(feature = "macos-bundled-omp")]
    #[test]
    fn bundled_natives_never_widen_writers() {
        let me = 501;
        let file = |owner, uid, mode, links| trusted_natives(owner, me, true, uid, mode, links);
        assert!(file(me, me, 0o644, 1));
        assert!(file(me, 0, 0o755, 1));
        assert!(file(0, 0, 0o444, 1));
        // A root engine must not trust an addon its user can replace.
        assert!(!file(0, me, 0o644, 1));
        assert!(!file(me, 502, 0o644, 1));
        for mode in [0o664, 0o646, 0o2644, 0o4644] {
            assert!(!file(me, me, mode, 1), "{mode:o}");
        }
        assert!(!file(me, me, 0o644, 2));
        assert!(!trusted_natives(me, me, false, me, 0o644, 1));
    }

    #[cfg(feature = "macos-bundled-omp")]
    #[test]
    fn bundled_natives_in_the_writable_home_are_isolation() {
        let home = private();
        let engine = home.path().join("omp");
        fs::copy("/usr/bin/true", &engine).unwrap();
        fs::set_permissions(&engine, Permissions::from_mode(0o700)).unwrap();
        let addon = home.path().join(NATIVES);
        fs::write(&addon, b"inert").unwrap();
        fs::set_permissions(&addon, Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            trusted_engine(&engine).unwrap().as_deref(),
            Some(addon.as_path())
        );
        let session = super::super::session_id().unwrap();
        assert_eq!(
            command(&engine, home.path(), &session).err(),
            Some(super::super::Failure::Isolation)
        );
    }
}
