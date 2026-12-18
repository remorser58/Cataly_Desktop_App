//! On-demand platform estimates for admission. Only Linux installs a monitor.
#[cfg(any(target_os = "macos", test))]
mod darwin;
#[cfg(target_os = "linux")]
mod notify;
#[cfg(target_os = "macos")]
pub(super) use darwin::available;
#[cfg(target_os = "linux")]
pub(crate) use notify::Watch;

use cataly_core::pressure::{Pressure, Sample};
use cataly_protocol::{MemoryLevel, Reply};

pub(super) fn snapshot(starting: usize, watching: bool) -> Reply {
    let available = available().ok();
    let sample = Sample::new(available, starting);
    Reply::Memory {
        available,
        starting: starting as u32,
        watching,
        level: match sample.level() {
            Pressure::Normal => MemoryLevel::Normal,
            Pressure::Reclaim => MemoryLevel::Reclaim,
            Pressure::Limited => MemoryLevel::Limited,
            Pressure::Critical => MemoryLevel::Critical,
            Pressure::Unknown => MemoryLevel::Unknown,
        },
        can_launch: sample.allows(true),
        can_continue: sample.allows(false),
    }
}

// Hidden ancestor limits cannot be inferred inside a cgroup namespace.
#[cfg(target_os = "linux")]
use std::{
    fs,
    io::{self, ErrorKind},
    path::Path,
};

#[cfg(target_os = "linux")]
const MEMBERSHIP: &str = "/proc/self/cgroup";
#[cfg(target_os = "linux")]
const ROOT: &str = "/sys/fs/cgroup";

#[cfg(target_os = "linux")]
pub(super) fn available() -> io::Result<u64> {
    measure(
        Path::new("/proc/meminfo"),
        Path::new(MEMBERSHIP),
        Path::new(ROOT),
    )
}

#[cfg(target_os = "linux")]
fn measure(meminfo: &Path, membership: &Path, root: &Path) -> io::Result<u64> {
    let mut best = mem_available(&fs::read_to_string(meminfo)?)?;
    hierarchy(membership, root, |dir| {
        if let Some(room) = headroom(dir, dir == root)? {
            best = best.min(room);
        }
        Ok(())
    })?;
    Ok(best)
}

#[cfg(target_os = "linux")]
fn hierarchy(
    membership: &Path,
    root: &Path,
    mut visit: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let membership = fs::read_to_string(membership)?;
    let dir = root.join(unified_path(&membership)?);
    for ancestor in dir.ancestors() {
        visit(ancestor)?;
        if ancestor == root {
            break;
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn mem_available(text: &str) -> io::Result<u64> {
    let kb = text
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))
        .and_then(|value| value.trim().strip_suffix("kB"))
        .ok_or_else(|| invalid("MemAvailable missing or malformed"))?;
    number(kb)?
        .checked_mul(1024)
        .ok_or_else(|| invalid("MemAvailable overflow"))
}

#[cfg(target_os = "linux")]
fn unified_path(text: &str) -> io::Result<&str> {
    let mut found = None;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let mut fields = line.splitn(3, ':');
        let (Some(id), Some(controllers), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            return Err(invalid("malformed cgroup membership line"));
        };
        let unified = number(id)? == 0;
        if unified != controllers.is_empty() {
            return Err(invalid("malformed cgroup membership line"));
        }
        if unified {
            if found.replace(path).is_some() {
                return Err(invalid("duplicate cgroup v2 entry"));
            }
        } else if controllers.split(',').any(|c| c == "memory") {
            return Err(invalid("cgroup v1 memory controller in use"));
        }
    }
    let path = found.ok_or_else(|| invalid("missing cgroup v2 entry"))?;
    let relative = path
        .strip_prefix('/')
        .ok_or_else(|| invalid("relative cgroup path"))?;
    if relative.starts_with('/') || relative.split('/').any(|p| matches!(p, "." | "..")) {
        return Err(invalid("unsafe cgroup path"));
    }
    Ok(relative)
}

#[cfg(target_os = "linux")]
fn headroom(dir: &Path, is_root: bool) -> io::Result<Option<u64>> {
    let (max, high) = match (
        read_opt(&dir.join("memory.max"))?,
        read_opt(&dir.join("memory.high"))?,
    ) {
        (Some(max), Some(high)) => (limit(&max)?, limit(&high)?),
        (None, None) => {
            let controllers = fs::read_to_string(dir.join("cgroup.controllers"))?;
            if is_root || !controllers.split_ascii_whitespace().any(|c| c == "memory") {
                return Ok(None);
            }
            return Err(invalid("memory controller enabled but limits absent"));
        }
        _ => return Err(invalid("memory.max and memory.high partially absent")),
    };
    let Some(cap) = max.into_iter().chain(high).min() else {
        return Ok(None);
    };
    let current = number(&fs::read_to_string(dir.join("memory.current"))?)?;
    Ok(Some(cap.saturating_sub(current)))
}

#[cfg(target_os = "linux")]
fn limit(text: &str) -> io::Result<Option<u64>> {
    if text.trim() == "max" {
        Ok(None)
    } else {
        number(text).map(Some)
    }
}

#[cfg(target_os = "linux")]
fn read_opt(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

#[cfg(target_os = "linux")]
fn number(text: &str) -> io::Result<u64> {
    let text = text.trim();
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid("expected unsigned decimal number"));
    }
    text.parse().map_err(|_| invalid("number out of range"))
}

#[cfg(target_os = "linux")]
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::{fs, io, path::Path};

    fn write(dir: &Path, file: &str, value: &str) {
        fs::write(dir.join(file), value).unwrap();
    }

    fn limits(dir: &Path, high: &str, max: &str, current: &str) {
        write(dir, "memory.high", high);
        write(dir, "memory.max", max);
        write(dir, "memory.current", current);
    }

    fn fixture(memory: bool) -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        let p = temp.path();
        for name in ["cg", "cg/a", "cg/a/b"] {
            let dir = p.join(name);
            fs::create_dir(&dir).unwrap();
            write(
                &dir,
                "cgroup.controllers",
                if memory { "cpu memory\n" } else { "cpu\n" },
            );
        }
        write(p, "membership", "5:net_cls:/legacy\n0::/a/b\n");
        write(p, "meminfo", "MemTotal: 50 kB\nMemAvailable: 10 kB\n");
        if memory {
            limits(&p.join("cg/a"), "8000\n", "max\n", "5000\n");
            limits(&p.join("cg/a/b"), "max\n", "7000\n", "1000\n");
        }
        temp
    }

    fn measure(p: &Path) -> io::Result<u64> {
        super::measure(&p.join("meminfo"), &p.join("membership"), &p.join("cg"))
    }

    #[test]
    fn hybrid_hierarchy_bounds_and_recovery() {
        let temp = fixture(true);
        let p = temp.path();
        let parent = p.join("cg/a");
        assert_eq!(measure(p).unwrap(), 3000);
        write(&parent, "memory.current", "1000\n");
        assert_eq!(measure(p).unwrap(), 6000);
        write(p, "meminfo", "MemAvailable: 4 kB\n");
        assert_eq!(measure(p).unwrap(), 4096);
        limits(&p.join("cg"), "max\n", "2500\n", "500\n");
        assert_eq!(measure(p).unwrap(), 2000);
        write(&parent, "memory.current", "8001\n");
        assert_eq!(measure(p).unwrap(), 0);
        write(p, "membership", "0::/\n");
        assert_eq!(measure(p).unwrap(), 2000);
    }

    #[test]
    fn absent_memory_controller_and_unsupported_v1_memory() {
        let temp = fixture(false);
        let p = temp.path();
        assert_eq!(measure(p).unwrap(), 10 * 1024);
        write(p, "membership", "5:memory:/legacy\n0::/a/b\n");
        assert!(measure(p).is_err());
    }

    #[test]
    fn invalid_meminfo_and_membership() {
        let temp = fixture(true);
        let p = temp.path();
        fs::remove_file(p.join("meminfo")).unwrap();
        assert!(measure(p).is_err());
        for value in [
            "MemTotal: 50 kB\n",
            "MemAvailable: bad kB\n",
            "MemAvailable: 18014398509481984 kB\n",
        ] {
            write(p, "meminfo", value);
            assert!(measure(p).is_err(), "{value:?}");
        }
        write(p, "meminfo", "MemAvailable: 10 kB\n");
        for value in [
            "5:net_cls:/legacy\n",
            "0::/a/../a/b\n",
            "0:://a/b\n",
            "0::/a/b\n0::/\n",
        ] {
            write(p, "membership", value);
            assert!(measure(p).is_err(), "{value:?}");
        }
    }

    #[test]
    fn malformed_or_missing_cgroup_data() {
        let temp = fixture(true);
        let p = temp.path();
        let leaf = p.join("cg/a/b");
        let files = [
            ("memory.high", "max\n"),
            ("memory.max", "7000\n"),
            ("memory.current", "1000\n"),
        ];
        for (file, valid) in files {
            write(&leaf, file, "bad\n");
            assert!(measure(p).is_err(), "malformed {file}");
            fs::remove_file(leaf.join(file)).unwrap();
            assert!(measure(p).is_err(), "missing {file}");
            write(&leaf, file, valid);
        }
        for (file, _) in files {
            fs::remove_file(leaf.join(file)).unwrap();
        }
        assert!(measure(p).is_err());
    }
}
