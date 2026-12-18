//! T2 local checks: one reviewed argv, immutable copies, no original tree,
//! user environment, model, shell expansion, network or inherited capabilities.
mod gate;
pub(super) mod journal;
mod restrict;

use super::{Failure, Project, journal::Writer, lease, policy::Policy, review, sandbox, supervise};
use crate::probe::receipt::Pending;
use crate::project::review::snapshot::Selection;
use cataly_protocol::{
    Fault, MAX_CHECK_ARGS, MAX_CHECK_INPUT, MAX_CHECK_MANIFEST, MAX_REVIEW_FILES, MAX_TEXT, Reply,
    bounded_digest, review_digest,
};
pub(super) use gate::Gate;
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, IsTerminal, Read, Write},
    os::unix::{
        fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        net::UnixStream,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const READY: &[u8] = b"snapshot-v1\n";
const TOOL_LIMIT: u64 = 256 << 20;

fn tool_file(tool: &Path) -> io::Result<(File, [u8; 32])> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(tool)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > TOOL_LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut magic = [0; 4];
    file.read_exact_at(&mut magic, 0)?;
    if magic != *b"\x7fELF" {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let digest = bounded_digest(&file, TOOL_LIMIT)?;
    Ok((file, digest))
}

fn worker(tool: &Path, args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
    let home = std::env::current_dir()?;
    let parent = rustix::process::getppid().ok_or_else(denied)?;
    let same_exe = |path: &str| -> io::Result<_> {
        let m = fs::metadata(path)?;
        Ok((m.dev(), m.ino()))
    };
    if !tool.is_absolute()
        || home.parent() != Some(Path::new("/tmp"))
        || !home
            .file_name()
            .is_some_and(|s| s.as_encoded_bytes().starts_with(b"cataly-probe-"))
        || same_exe(&format!("/proc/{parent}/exe"))? != same_exe("/proc/self/exe")?
    {
        return Err(denied());
    }
    sandbox::require_stdio_only()?;
    lease::register()?;
    let work = home.join("workspace");
    std::env::set_current_dir(&work)?;
    let (file, digest) = tool_file(tool)?;
    let mut expected = [0; 32];
    io::stdin().read_exact(&mut expected)?;
    if expected != digest {
        return Err(denied());
    }
    let mut child = std::process::Command::new(crate::project::proc_path(&file));
    child
        .arg0(tool)
        .args(args)
        .env_clear()
        .env("LANG", "C.UTF-8")
        .env("HOME", &work)
        .env("TMPDIR", &work);
    rustix::stdio::dup2_stderr(io::stdout())?;
    restrict::limits()?;
    sandbox::confine_copy(&file, tool, &work)?;
    restrict::restrict()?;
    io::stdout().lock().write_all(READY)?;
    // Input contains only the digest and gate byte. The controller closes
    // its end before the tool runs; stdin can never read the user's terminal.
    let mut go = [0];
    io::stdin().read_exact(&mut go)?;
    if go != *b"G" {
        return Err(denied());
    }
    Err(child.exec())
}

pub(super) enum Inputs {
    Files(Vec<String>),
    Edits {
        selection: Selection,
        session: String,
        sha256: [u8; 32],
        indices: Vec<u32>,
    },
}

pub(super) struct Offer {
    phrase: String,
    record: PathBuf,
    plan: Plan,
}

struct Plan {
    session: String,
    sha256: [u8; 32],
    selection: Selection,
    policy: Policy,
    tool: PathBuf,
    digest: [u8; 32],
    args: Vec<String>,
    expires: Instant,
}

pub(super) struct Approved {
    plan: Plan,
    project: Project,
    control: Control,
    pending: Pending,
}

enum Control {
    Terminal(File),
    Desktop(UnixStream),
}

impl Control {
    fn connected(&self) -> bool {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        match self {
            Self::Terminal(tty) => review::still_connected(tty),
            Self::Desktop(channel) => {
                // The dispatcher owns reads. A queued frame is not a revocation,
                // and must not hide a half-close behind its unread bytes.
                let mut fds = [PollFd::new(channel, PollFlags::RDHUP)];
                matches!(poll(&mut fds, Some(&Timespec::default())), Ok(0))
            }
        }
    }

    fn interrupt(&self) -> Result<impl Future<Output = ()>, Failure> {
        use tokio::signal::unix::{SignalKind, signal};
        // Only the standalone CLI may change process-wide signal handlers.
        let signals = match self {
            Self::Terminal(_) => Some((
                signal(SignalKind::interrupt()).map_err(|_| Failure::Io)?,
                signal(SignalKind::terminate()).map_err(|_| Failure::Io)?,
                signal(SignalKind::hangup()).map_err(|_| Failure::Io)?,
            )),
            Self::Desktop(_) => None,
        };
        Ok(async move {
            let Some((mut interrupt, mut terminate, mut hangup)) = signals else {
                return std::future::pending().await;
            };
            tokio::select! {
                _ = interrupt.recv() => (),
                _ = terminate.recv() => (),
                _ = hangup.recv() => (),
            }
        })
    }
}

fn nonce() -> Result<String, Fault> {
    crate::probe::session_id().map_err(|_| Fault::Unavailable)
}

impl Offer {
    pub(super) fn prepare(
        project: &Project,
        tool: PathBuf,
        inputs: Inputs,
        args: Vec<String>,
        records: &Path,
    ) -> Result<(Self, Reply), Fault> {
        let session = nonce()?;
        let record = records.join(format!("{session}.check"));
        let (offer, manifest) = Self::build(project, tool, inputs, args, session, record)?;
        let reply = Reply::CheckOffer {
            session: offer.plan.session.clone(),
            phrase: offer.phrase.clone(),
            sha256: offer.plan.sha256,
            manifest,
        };
        Ok((offer, reply))
    }

    fn build(
        project: &Project,
        tool: PathBuf,
        inputs: Inputs,
        args: Vec<String>,
        session: String,
        record: PathBuf,
    ) -> Result<(Self, String), Fault> {
        // Startup recovery only recognizes check evidence by this suffix.
        if !tool.is_absolute()
            || !record
                .to_str()
                .is_some_and(|path| path.ends_with(".check") && crate::project::valid_abs(path))
        {
            return Err(Fault::InvalidPath);
        }
        let path_bytes = match &inputs {
            Inputs::Files(paths) => paths.iter().map(String::len).sum(),
            Inputs::Edits { selection, .. } => selection.path_bytes(),
        };
        if args.len() > MAX_CHECK_ARGS
            || path_bytes + args.iter().map(String::len).sum::<usize>() > MAX_CHECK_INPUT
        {
            return Err(Fault::TooLarge);
        }
        if args.iter().any(|arg| arg.as_bytes().contains(&0)) {
            return Err(Fault::InvalidPath);
        }
        let canonical = tool.canonicalize().map_err(|_| Fault::Missing)?;
        if matches!(inputs, Inputs::Edits { .. }) && canonical.as_os_str() != tool.as_os_str() {
            return Err(Fault::InvalidPath);
        }
        let tool = canonical;
        let root = Path::new(project.root());
        if tool.starts_with(root)
            || record.starts_with(root)
            || root == Path::new("/tmp")
            || ["/lib", "/lib64", "/usr/lib", "/usr/lib64"]
                .iter()
                .any(|dir| root.starts_with(dir) || Path::new(dir).starts_with(root))
        {
            return Err(Fault::Denied);
        }
        let (selection, parent) = match inputs {
            Inputs::Files(paths) => (Selection::capture(project, paths)?, None),
            Inputs::Edits {
                selection,
                session,
                sha256,
                indices,
            } => (selection, Some((session, sha256, indices))),
        };
        let policy = Policy::capture(&tool, &tool, None)?;
        let (_, digest) = tool_file(&tool).map_err(|_| Fault::Denied)?;
        let (prefix, manifest) = match parent {
            Some(parent) => (
                "CHECK-EDIT-ONCE",
                serde_json::to_string(&(
                    "check-edit-v1",
                    root,
                    &tool,
                    digest,
                    &args,
                    selection.manifest(),
                    &record,
                    parent,
                )),
            ),
            None => (
                "CHECK-ONCE",
                serde_json::to_string(&(
                    "check-copy-v1",
                    root,
                    &tool,
                    digest,
                    &args,
                    selection.manifest(),
                    &record,
                )),
            ),
        };
        let manifest = manifest.map_err(|_| Fault::InvalidPath)?;
        if manifest.len() > MAX_CHECK_MANIFEST {
            return Err(Fault::TooLarge);
        }
        let offer = Self {
            phrase: format!("{prefix} {}", &nonce()?[..8]),
            record,
            plan: Plan {
                session,
                sha256: review_digest(manifest.as_bytes()),
                selection,
                policy,
                tool,
                digest,
                args,
                expires: Instant::now() + cataly_protocol::APPROVAL_WINDOW,
            },
        };
        Ok((offer, manifest))
    }

    pub(super) fn expired(&self, now: Instant) -> bool {
        now >= self.plan.expires
    }

    fn decide(&self, session: &str, input: &str, sha256: [u8; 32]) -> Result<(), Fault> {
        if self.plan.session != session
            || self.phrase != input
            || self.plan.sha256 != sha256
            || self.expired(Instant::now())
        {
            return Err(Fault::Denied);
        }
        Ok(())
    }

    pub(super) fn approve<T>(
        self,
        project: &Project,
        decision: (&str, &str, [u8; 32]),
        writer: &Writer<'_>,
        channel: &UnixStream,
        admit: impl FnOnce() -> Result<T, Fault>,
    ) -> Result<(Approved, T), Fault> {
        self.decide(decision.0, decision.1, decision.2)?;
        // Reserve execution resources only after a valid decision and before
        // creating a durable pending entry. A declined check needs neither.
        let resources = admit()?;
        // start() verifies the fresh root against the pinned selection and
        // rereads the exact inputs. Do not read them twice at this boundary.
        let owned = Project::open(project.root())?;
        let control = Control::Desktop(channel.try_clone().map_err(|_| Fault::Unavailable)?);
        let approved = self.plan.start(owned, writer, &self.record, control)?;
        Ok((approved, resources))
    }
}

impl Plan {
    fn start(
        self,
        project: Project,
        writer: &Writer<'_>,
        record: &Path,
        control: Control,
    ) -> Result<Approved, Fault> {
        if record.parent() != Some(writer.path()) {
            return Err(Fault::Denied);
        }
        self.verify(&project, &control)?;
        writer.verify()?;
        writer.reserve(1)?;
        let pending =
            journal::start(record, &self.session, self.sha256).map_err(|_| Fault::Storage)?;
        // From here on a failed ownership check can leave durable evidence.
        writer.verify().map_err(|_| Fault::Storage)?;
        Ok(Approved {
            plan: self,
            project,
            control,
            pending,
        })
    }

    fn verify(&self, project: &Project, control: &Control) -> Result<(), Fault> {
        self.selection.verify(project)?;
        self.policy.verify()?;
        if Instant::now() >= self.expires || !control.connected() {
            return Err(Fault::Denied);
        }
        Ok(())
    }
}

impl Approved {
    pub(super) async fn execute(self, gate: &Gate) -> (Result<(i32, String), Failure>, bool) {
        let result = self.run(gate).await;
        let exit = result.as_ref().ok().map(|r| r.0);
        let storage_failed =
            lease::blocking(|| journal::finish(self.pending, &self.plan.session, exit)).is_err()
                || matches!(result, Err(Failure::Storage));
        (result, storage_failed)
    }

    fn verify(&self) -> Result<(), Failure> {
        self.pending.check().map_err(|_| Failure::Storage)?;
        self.plan
            .verify(&self.project, &self.control)
            .map_err(|_| Failure::Denied)
    }

    async fn run(&self, gate: &Gate) -> Result<(i32, String), Failure> {
        lease::with_guard(Stdio::null(), async |home, lifeline| {
            let interrupt = self.control.interrupt()?;
            let mut child = lease::blocking(|| {
                let work = home.join("workspace");
                fs::set_permissions(&work, fs::Permissions::from_mode(0o700))
                    .map_err(|_| Failure::Isolation)?;
                self.plan
                    .selection
                    .materialize(&work)
                    .map_err(|_| Failure::Isolation)?;
                self.verify()?;
                let mut command = tokio::process::Command::new("/proc/self/exe");
                command
                    .env_clear()
                    .current_dir(home)
                    .arg("snapshot-worker")
                    .arg(&self.plan.tool)
                    .args(&self.plan.args);
                supervise::piped(command)
                    .stderr(lifeline)
                    .spawn()
                    .map_err(|_| Failure::Spawn)
            })?;
            let execution = self.exchange(&mut child, gate);
            let result = tokio::select! {
                biased;
                _ = gate.cancelled() => Err(Failure::Cancellation),
                _ = self.plan.policy.revoked() => Err(Failure::Denied),
                _ = interrupt => Err(Failure::Cancellation),
                res = tokio::time::timeout(Duration::from_secs(8), execution) => {
                    res.unwrap_or(Err(Failure::Deadline))
                }
            };
            supervise::cleanup(&mut child).await?;
            result
        })
        .await
    }

    async fn exchange(
        &self,
        child: &mut tokio::process::Child,
        gate: &Gate,
    ) -> Result<(i32, String), Failure> {
        let mut input = child.stdin.take().ok_or(Failure::Spawn)?;
        let mut output = child.stdout.take().ok_or(Failure::Spawn)?;
        input
            .write_all(&self.plan.digest)
            .await
            .map_err(|_| Failure::Isolation)?;
        let mut ready = [0; READY.len()];
        output
            .read_exact(&mut ready)
            .await
            .map_err(|_| Failure::Isolation)?;
        if ready != READY {
            return Err(Failure::Isolation);
        }
        lease::blocking(|| self.verify())?;
        gate.begin(|| {
            if Instant::now() >= self.plan.expires || !self.control.connected() {
                return Err(Failure::Denied);
            }
            // The worker has drained the digest; one byte fits atomically
            // in the nonblocking pipe. No deferred authorization on EAGAIN.
            match rustix::io::write(&input, b"G") {
                Ok(1) => Ok(()),
                _ => Err(Failure::Io),
            }
        })?;
        drop(input);
        let mut bytes = Vec::new();
        output
            .take(MAX_TEXT as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| Failure::Io)?;
        if bytes.len() > MAX_TEXT {
            return Err(Failure::Oversize);
        }
        if bytes.contains(&0) {
            return Err(Failure::Protocol);
        }
        let status = child.wait().await.map_err(|_| Failure::Io)?;
        let code = status.code().ok_or(Failure::Exit)?;
        let text = String::from_utf8(bytes).map_err(|_| Failure::Protocol)?;
        Ok((code, text))
    }
}

fn check(root: &Path, mut input: impl Iterator<Item = OsString>) -> Result<bool, Fault> {
    let mut tty = review::terminal().map_err(|_| Fault::Denied)?;
    let tool = PathBuf::from(input.next().ok_or(Fault::InvalidPath)?);
    let record = PathBuf::from(input.next().ok_or(Fault::InvalidPath)?);
    let project = Project::open(root.to_str().ok_or(Fault::InvalidPath)?)?;
    let mut paths = Vec::new();
    let mut args = Vec::new();
    let mut separated = false;
    let mut remaining = MAX_CHECK_INPUT;
    for item in input {
        let value = item.into_string().map_err(|_| Fault::InvalidPath)?;
        remaining = remaining.checked_sub(value.len()).ok_or(Fault::TooLarge)?;
        if separated {
            if args.len() >= MAX_CHECK_ARGS {
                return Err(Fault::TooLarge);
            }
            args.push(value);
        } else if value == "--" {
            separated = true;
        } else {
            if paths.len() >= MAX_REVIEW_FILES {
                return Err(Fault::Capacity);
            }
            paths.push(value);
        }
    }
    if !separated {
        return Err(Fault::InvalidPath);
    }
    let (offer, manifest) =
        Offer::build(&project, tool, Inputs::Files(paths), args, nonce()?, record)?;
    writeln!(
        tty,
        "읽기 전용 사본 검사 · 네트워크·하위 프로세스·원본 반영 금지\n형식, 프로젝트, 도구, SHA-256, 인수, 선택 파일, 영수증:\n{}\n세션 {}\n30초 안에 {} 입력 시 한 번만 실행합니다.",
        manifest.escape_debug(),
        offer.plan.session,
        offer.phrase,
    )
    .map_err(|_| Fault::Denied)?;
    let mut buf = [0; 64];
    let input =
        review::read_decision(&mut tty, offer.plan.expires, &mut buf).map_err(|_| Fault::Denied)?;
    offer.decide(&offer.plan.session, input, offer.plan.sha256)?;
    crate::probe::sessions::admit_one()?;
    let writer = Writer::acquire(offer.record.parent().ok_or(Fault::InvalidPath)?)?;
    if writer.startup()?.iter().any(|row| row.state.unresolved()) {
        return Err(Fault::Busy);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|_| Fault::Unavailable)?;
    let approval = offer
        .plan
        .start(project, &writer, &offer.record, Control::Terminal(tty))?;
    let (result, storage_failed) = runtime.block_on(approval.execute(&Gate::default()));
    if storage_failed {
        return Err(Fault::Storage);
    }
    let (exit, text) = result.map_err(super::fault)?;
    writeln!(
        io::stdout().lock(),
        "exit={exit} output={text:?} retry=never"
    )
    .map_err(|_| Fault::Unavailable)?;
    Ok(exit == 0)
}

pub(crate) fn cli(
    mode: &str,
    first: Option<OsString>,
    args: impl Iterator<Item = OsString>,
) -> ExitCode {
    let Some(path) = first.map(PathBuf::from) else {
        return ExitCode::from(2);
    };
    let result = match mode {
        "snapshot-worker" => {
            let _ = worker(&path, args);
            return ExitCode::from(2);
        }
        "check-copy" if io::stdin().is_terminal() && io::stdout().is_terminal() => {
            check(&path, args)
        }
        "check-copy" => {
            eprintln!("check-copy: interactive terminal required");
            return ExitCode::from(2);
        }
        _ => return ExitCode::from(2),
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("{mode}: {e:?} retry=never");
            ExitCode::from(2)
        }
    }
}

#[test]
fn queued_control_bytes_neither_revoke_nor_mask_a_disconnect() {
    let (channel, mut peer) = UnixStream::pair().unwrap();
    let mut dispatcher = channel.try_clone().unwrap();
    let control = Control::Desktop(channel);
    peer.write_all(b"next").unwrap();
    assert!(control.connected());
    peer.shutdown(std::net::Shutdown::Write).unwrap();
    assert!(!control.connected());
    let mut frame = [0; 4];
    dispatcher.read_exact(&mut frame).unwrap();
    assert_eq!(&frame, b"next");
}
