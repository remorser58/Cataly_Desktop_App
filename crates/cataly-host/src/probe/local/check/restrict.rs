#![forbid(unsafe_code)]
//! Per-worker confinement. Host order: `limits()` -> Landlock -> `restrict()` -> execve.
//! `restrict()` is the last step before exec, so `execve` is only reachable once Landlocked.

use rustix::process::{Resource, Rlimit, setrlimit};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen as Len, SeccompCmpOp as Op, SeccompCondition,
    SeccompFilter, SeccompRule,
};
use std::{collections::BTreeMap, io};

fn err(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("seccomp: {e}"))
}

fn cond(arg: u8, op: Op, v: u64) -> io::Result<SeccompCondition> {
    SeccompCondition::new(arg, Len::Dword, op, v).map_err(err)
}

/// One rule per permitted value of a single 32-bit argument (rules are OR-ed).
fn any_of(arg: u8, vals: &[u64]) -> io::Result<Vec<SeccompRule>> {
    vals.iter()
        .map(|&v| SeccompRule::new(vec![cond(arg, Op::Eq, v)?]).map_err(err))
        .collect()
}

/// Open flags must request O_RDONLY access mode.
fn rdonly(arg: u8) -> io::Result<Vec<SeccompRule>> {
    let c = cond(
        arg,
        Op::MaskedEq(libc::O_ACCMODE as u64),
        libc::O_RDONLY as u64,
    )?;
    Ok(vec![SeccompRule::new(vec![c]).map_err(err)?])
}

/// Fail-closed allowlist: anything not listed returns EPERM.
pub(super) fn restrict() -> io::Result<()> {
    let arch = std::env::consts::ARCH.try_into().map_err(err)?;
    let free = [
        // read-only file access
        libc::SYS_read,
        libc::SYS_pread64,
        libc::SYS_readv,
        libc::SYS_close,
        libc::SYS_lseek,
        libc::SYS_fstat,
        libc::SYS_newfstatat,
        libc::SYS_statx,
        libc::SYS_getdents64,
        libc::SYS_readlinkat,
        libc::SYS_faccessat,
        libc::SYS_faccessat2,
        libc::SYS_getcwd,
        libc::SYS_fadvise64,
        // own memory only
        libc::SYS_brk,
        libc::SYS_mmap,
        libc::SYS_munmap,
        libc::SYS_mprotect,
        libc::SYS_mremap,
        libc::SYS_madvise,
        // runtime / loader bookkeeping (self only)
        libc::SYS_futex,
        libc::SYS_set_tid_address,
        libc::SYS_set_robust_list,
        libc::SYS_rseq,
        libc::SYS_rt_sigaction,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigreturn,
        libc::SYS_sigaltstack,
        libc::SYS_getpid,
        libc::SYS_gettid,
        libc::SYS_getuid,
        libc::SYS_geteuid,
        libc::SYS_getgid,
        libc::SYS_getegid,
        libc::SYS_getrandom,
        libc::SYS_clock_gettime,
        libc::SYS_clock_getres,
        libc::SYS_gettimeofday,
        libc::SYS_clock_nanosleep,
        libc::SYS_uname,
        libc::SYS_sched_yield,
        libc::SYS_exit,
        libc::SYS_exit_group,
        libc::SYS_execve,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_stat,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_lstat,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_access,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_readlink,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_arch_prctl,
    ];

    let mut rules: BTreeMap<i64, Vec<SeccompRule>> =
        free.into_iter().map(|s| (s, Vec::new())).collect();
    // output only to the stdout/stderr pipes
    rules.insert(libc::SYS_write, any_of(0, &[1, 2])?);
    rules.insert(libc::SYS_writev, any_of(0, &[1, 2])?);
    // opens must be read-only (Landlock also enforces this)
    rules.insert(libc::SYS_openat, rdonly(2)?);
    #[cfg(target_arch = "x86_64")]
    rules.insert(libc::SYS_open, rdonly(1)?);
    // fd flag queries only; no F_DUPFD / locks / leases / owner changes
    let fcntl = [libc::F_GETFD, libc::F_SETFD, libc::F_GETFL].map(|c| c as u64);
    rules.insert(libc::SYS_fcntl, any_of(1, &fcntl)?);
    // isatty() and setting close-on-exec on a file opened by an interpreter.
    rules.insert(libc::SYS_ioctl, any_of(1, &[libc::TCGETS, libc::FIOCLEX])?);
    // resource limits of self only (pid 0)
    rules.insert(libc::SYS_prlimit64, any_of(0, &[0])?);

    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Errno(libc::EPERM as u32),
        SeccompAction::Allow,
        arch,
    )
    .map_err(err)?;
    let prog: BpfProgram = filter.try_into().map_err(err)?;
    // Sets PR_SET_NO_NEW_PRIVS, then installs; any failure is returned (fail-closed).
    seccompiler::apply_filter(&prog).map_err(err)
}

/// Hard per-worker resource limits (soft == hard, cannot be raised afterwards).
pub(super) fn limits() -> io::Result<()> {
    let set = |r: Resource, v: u64| {
        setrlimit(
            r,
            Rlimit {
                current: Some(v),
                maximum: Some(v),
            },
        )
    };
    set(Resource::Cpu, 3)?;
    set(Resource::Core, 0)?;
    set(Resource::Fsize, 0)?;
    set(Resource::As, 256 << 20)?;
    set(Resource::Nofile, 64)?;
    Ok(())
}
