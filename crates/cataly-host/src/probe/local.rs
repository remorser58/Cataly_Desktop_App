//! Approved local turns. Sandlock owns address enforcement;
//! Landlock's TCP port rules alone cannot restrict the destination address.
mod answer;
mod apply_record;
mod dialogue;
mod draft;
mod policy;
pub(crate) use apply_record::inspect_apply;
mod body;
pub(crate) mod check;
pub(crate) use check::journal::inspect as inspect_check;
mod desk;
pub(crate) mod history;
mod journal;
mod lease;
pub(crate) use desk::serve;
pub(crate) use journal::{
    inspect, inspect_records, record_detail, recover, recovery, review_source, snapshot,
};
pub(crate) use lease::own_home;
mod endpoint;
#[cfg(test)]
mod tests;
mod transport;
mod usage;

use super::{Failure, review, sandbox, supervise};
use crate::project::Project;
use crate::rpc::{self, Expected, Signal};
use cataly_protocol::Fault;
use endpoint::Endpoint;
use std::fs::{self, File};
use std::io::{self, IsTerminal, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

#[derive(Clone, Copy)]
enum Operation<'a> {
    Normal,
    Draft,
    Resume(&'a history::Continuation),
}

const MARKER: &[u8] = b"local-confined\n";
const START: Duration = Duration::from_secs(12);
const TURN: Duration = Duration::from_secs(120);
const DRAIN: Duration = Duration::from_secs(3);

// OMP can treat repeated visible text as a thinking loop and request another
// generation. Preserve the reply verbatim without disabling reasoning checks.
const LOCAL_CONFIG: &str = "shellPath: /bin/sh
bash:
  direnv: 'off'
retry:
  enabled: false
  maxRetries: 0
  modelFallback: false
codexResets:
  autoRedeem5h: 'no'
  autoRedeemWeekly: 'no'
  expirySalvage: false
claudeResets:
  autoRedeem5h: 'no'
  autoRedeemWeekly: 'no'
  autoRedeemFable: 'no'
tools:
  approval:
    write: prompt
model:
  loopGuard:
    checkAssistantContent: false
composer:
  predictions: false
recap:
  enabled: false
providers:
  cacheWarming: 'off'
";

// wait(-1) must never race another thread's Child::wait. Only the final
// supervisor reaps adopted descendants, excluding concurrent spawns.
static SUPERVISORS: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

fn phrase() -> Result<String, Fault> {
    let token = super::session_id().map_err(|_| Fault::Unavailable)?;
    Ok(format!("LOCAL-ONCE {}", &token[..8]))
}

fn fault(e: Failure) -> Fault {
    match e {
        Failure::Isolation => Fault::Isolation,
        Failure::Deadline => Fault::Deadline,
        Failure::Denied | Failure::ProviderHold(_) => Fault::Denied,
        Failure::Cleanup => Fault::Cleanup,
        Failure::Storage => Fault::Storage,
        Failure::Oversize => Fault::TooLarge,
        Failure::Exit => Fault::Exited,
        Failure::Protocol | Failure::Truncated => Fault::Protocol,
        _ => Fault::Unavailable,
    }
}

pub(crate) struct Target {
    launches: Arc<Semaphore>,
    policy: std::sync::OnceLock<Result<std::sync::Arc<policy::Policy>, Fault>>,
    guard: PathBuf,
    engine: PathBuf,
    endpoint: Endpoint,
    pub(crate) archive: Option<PathBuf>,
}

// Subscribe before waiting in line. A process-wide interrupt must reach
// queued approvals as well as the children holding all launch permits.
struct Interrupts {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}

impl Interrupts {
    fn subscribe() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    async fn cancelled(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => (),
            _ = self.terminate.recv() => (),
            _ = self.hangup.recv() => (),
        }
    }
}

struct Launch {
    permit: OwnedSemaphorePermit,
    signals: Interrupts,
}

impl Target {
    fn policy(&self) -> Result<std::sync::Arc<policy::Policy>, Fault> {
        let policy = self
            .policy
            .get_or_init(|| {
                policy::Policy::capture(&self.guard, &self.engine, self.archive.as_deref())
                    .map(std::sync::Arc::new)
            })
            .clone()?;
        policy.verify()?;
        Ok(policy)
    }

    pub(crate) fn new(guard: &Path, engine: &Path, port: &str, model: &str) -> Result<Self, Fault> {
        let trusted = |path: &Path| {
            if !path.is_absolute() {
                return Err(Fault::InvalidPath);
            }
            let file = path.canonicalize().map_err(|_| Fault::Missing)?;
            if !file.is_file() {
                return Err(Fault::InvalidPath);
            }
            Ok(file)
        };
        let endpoint = Endpoint::new(port, model)?;
        Ok(Self {
            // Bound cold starts, not the number of streaming conversations.
            launches: Arc::new(Semaphore::new(4)),
            policy: std::sync::OnceLock::new(),
            archive: None,
            guard: trusted(guard)?,
            engine: trusted(engine)?,
            endpoint,
        })
    }

    fn command(
        &self,
        home: &Path,
        session: &str,
        relay_port: u16,
        other_port: u16,
        operation: Operation<'_>,
    ) -> Result<Command, Failure> {
        let host = std::env::current_exe().map_err(|_| Failure::Isolation)?;
        let mut cmd = Command::new(&self.guard);
        cmd.env_clear()
            .current_dir(home)
            .env("HOME", home)
            .env("TMPDIR", home)
            .env("PATH", "/usr/bin:/bin")
            .env("XDG_RUNTIME_DIR", home)
            .args(["run", "--no-coredump", "--net-allow"])
            .arg(format!("127.0.0.1:{relay_port}"))
            .arg("-w")
            .arg(home)
            .arg("-r")
            .arg(&host)
            .arg("-r")
            .arg(&self.engine);
        // The trusted bootstrap needs procfs to pin its maps and validate
        // inherited fds. Its nested Landlock policy removes this broad grant.
        for path in ["/proc", "/lib", "/lib64", "/usr/lib", "/usr/lib64"] {
            if Path::new(path).exists() {
                cmd.arg("-r").arg(path);
            }
        }
        cmd.arg("--")
            .arg(host)
            .arg(match operation {
                Operation::Draft => "draft-worker",
                Operation::Resume(_) => "resume-worker",
                Operation::Normal if self.archive.is_some() => "archive-worker",
                Operation::Normal => "local-worker",
            })
            .arg(&self.engine)
            .arg(session)
            .arg(relay_port.to_string())
            .arg(&self.endpoint.model)
            .arg(other_port.to_string());
        Ok(supervise::piped(cmd))
    }

    pub(crate) fn review(
        &self,
        project: &Project,
        revision: u64,
        digest: [u8; 32],
        text: &str,
    ) -> Result<String, Fault> {
        if !io::stdout().is_terminal() || cataly_protocol::review_digest(text.as_bytes()) != digest
        {
            return Err(Fault::Denied);
        }
        project.verify_review(revision, digest)?;
        let session = super::session_id().map_err(|_| Fault::Unavailable)?;
        let mut tty = review::terminal().map_err(|_| Fault::Denied)?;
        let policy = self.policy()?;
        let phrase = phrase()?;
        let expires = Instant::now() + cataly_protocol::APPROVAL_WINDOW;
        writeln!(tty, "로컬 검토 · OMP {:?} · 격리 {:?}\n세션 {session} · 127.0.0.1:{} · {}\n방금 본 자료 {}바이트를 위 로컬 모델에 한 번 전송합니다. 외부 중계가 없는 신뢰하는 서버만 사용하세요.\n30초 안에 {phrase} 입력 시에만 전송합니다. 다른 입력은 거절입니다.", self.engine, self.guard, self.endpoint.port, self.endpoint.model, text.len()).map_err(|_| Fault::Denied)?;
        let mut buf = [0; 64];
        if review::read_decision(&mut tty, expires, &mut buf).map_err(|_| Fault::Denied)? != phrase
            || !review::still_connected(&tty)
            || Instant::now() >= expires
        {
            return Err(Fault::Denied);
        }
        super::sessions::admit_one()?;
        let grant = Grant {
            project,
            revision,
            digest,
            expires,
            tty,
            live: None,
            policy: Some(&policy),
        };
        let started = AtomicBool::new(false);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .map_err(|_| Fault::Unavailable)?;
        let result = runtime.block_on(self.run(&session, text, &grant, &started));
        if result.is_err() {
            eprintln!(
                "send={} outcome=Unknown retry=never",
                if started.load(Ordering::Relaxed) {
                    "started"
                } else {
                    "not-started"
                }
            );
        }
        result.map_err(fault)
    }

    async fn launch(&self, expires: Instant, job: Option<&desk::Job>) -> Result<Launch, Failure> {
        let mut signals = Interrupts::subscribe().map_err(|_| Failure::Io)?;
        let permit = match self.launches.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                let permit = tokio::select! {
                    biased;
                    _ = signals.cancelled() => return Err(Failure::Cancellation),
                    _ = tokio::time::sleep_until(expires.into()) => return Err(Failure::Denied),
                    result = self.launches.clone().acquire_owned() => result.map_err(|_| Failure::Denied)?,
                };
                // The original admission sample predates the queue wait.
                if let Err(fault) = super::sessions::admit_one() {
                    if fault == Fault::MemoryPressure
                        && let Some(job) = job
                    {
                        job.request_stop(true);
                    }
                    return Err(Failure::Denied);
                }
                permit
            }
        };
        // A ready semaphore can win even if its timeout is already due.
        if Instant::now() >= expires {
            return Err(Failure::Denied);
        }
        if self.endpoint.hold.get().is_some() {
            return Err(Failure::Denied);
        }
        Ok(Launch { permit, signals })
    }

    async fn run(
        &self,
        session: &str,
        text: &str,
        grant: &Grant<'_>,
        started: &AtomicBool,
    ) -> Result<String, Failure> {
        let permit = tokio::select! {
            biased;
            _ = grant.revoked() => return Err(Failure::Cancellation),
            permit = self.launch(grant.expires, grant.live.map(|(job, _)| job)) => permit?,
        };
        grant.verify()?;
        self.isolated(
            session,
            Operation::Normal,
            permit,
            async |child, worker, permit| {
                let turn = async {
                    let transfer = worker.forward(text, started, None, |bytes| {
                        grant.verify()?;
                        if let Some((job, _)) = grant.live {
                            job.attempt(bytes)?;
                        }
                        Ok(())
                    });
                    let rpc = exchange(child, session, worker.route, text, grant, started, permit);
                    Worker::complete(worker.listener, rpc, transfer, DRAIN).await
                };
                let answer = tokio::select! {
                    biased;
                    _ = grant.revoked() => return Err(Failure::Cancellation),
                    result = timeout(START + TURN, turn) => result.map_err(|_| Failure::Deadline)??,
                };
                if let (Some(dir), Some((job, pending))) = (&self.archive, grant.live) {
                    grant.check_policy()?;
                    worker.retain(dir, job, pending, session, grant.digest, &answer);
                }
                Ok(answer)
            },
        )
        .await
    }

    async fn isolated<T>(
        &self,
        session: &str,
        operation: Operation<'_>,
        Launch {
            permit,
            mut signals,
        }: Launch,
        run: impl AsyncFnOnce(&mut Child, &Worker<'_>, OwnedSemaphorePermit) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        rustix::process::set_child_subreaper(Some(rustix::process::Pid::INIT))
            .map_err(|_| Failure::Isolation)?;
        let relay = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| Failure::Isolation)?;
        lease::with_home(relay, async move |home, lifeline, relay| {
            let workspace = home.join("workspace");
            let history = self.archive.as_ref().map(|_| home.join("history"));
            if let Some(dir) = &history {
                fs::create_dir(dir).map_err(|_| Failure::Storage)?;
            }
            let session = match operation {
                Operation::Resume(plan) => {
                    let records = self.archive.as_deref().ok_or(Failure::Denied)?;
                    tokio::task::block_in_place(|| plan.stage(records, home))
                        .map_err(|_| Failure::Storage)?;
                    plan.id.as_str()
                }
                Operation::Draft => {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&workspace, fs::Permissions::from_mode(0o700))
                        .map_err(|_| Failure::Isolation)?;
                    session
                }
                Operation::Normal => session,
            };
            let agent = home.join(".omp/agent");
            relay
                .set_nonblocking(true)
                .map_err(|_| Failure::Isolation)?;
            let relay_port = relay.local_addr().map_err(|_| Failure::Isolation)?.port();
            if relay_port == self.endpoint.port {
                return Err(Failure::Isolation);
            }
            let nonce = super::session_id().map_err(|_| Failure::Profile)?;
            let draft = matches!(operation, Operation::Draft);
            let (profile, base_url) = self.endpoint.profile(relay_port, &nonce, draft);
            fs::write(agent.join("models.yml"), profile).map_err(|_| Failure::Profile)?;
            fs::write(agent.join("config.yml"), LOCAL_CONFIG).map_err(|_| Failure::Profile)?;
            // Check two live negative controls, never probe a public address.
            let wrong_ip = TcpListener::bind((Ipv4Addr::new(127, 0, 0, 2), relay_port))
                .map_err(|_| Failure::Isolation)?;
            let wrong_port =
                TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| Failure::Isolation)?;
            let port = wrong_port
                .local_addr()
                .map_err(|_| Failure::Isolation)?
                .port();
            if port == self.endpoint.port {
                return Err(Failure::Isolation);
            }
            let mut cmd = self.command(home, session, relay_port, port, operation)?;
            cmd.stderr(lifeline);
            let model = format!("cataly-local/{}", self.endpoint.model);
            // Retain the approved port through cleanup, including adopted children.
            let listener =
                tokio::net::TcpListener::from_std(relay).map_err(|_| Failure::Isolation)?;
            let result = {
                let mut child = cmd.spawn().map_err(|_| Failure::Isolation)?;
                let worker = Worker {
                    home,
                    operation,
                    workspace: &workspace,
                    route: rpc::LocalRoute {
                        history: history.as_deref(),
                        model: &model,
                        base_url: &base_url,
                        draft,
                        prior_messages: match operation {
                            Operation::Resume(plan) => plan.messages.len(),
                            _ => 0,
                        },
                    },
                    listener: &listener,
                    relay_port,
                    path: format!("/{nonce}/v1/chat/completions"),
                    endpoint: &self.endpoint,
                };
                let result = tokio::select! {
                    biased;
                    _ = signals.cancelled() => Err(Failure::Cancellation),
                    _ = self.endpoint.hold.blocked() => Err(Failure::Denied),
                    result = run(&mut child, &worker, permit) => result,
                };
                // A local-only profile can never authorize a reported charge.
                // Fence other workers before awaiting child cleanup.
                if let Err(Failure::ProviderHold(reason)) = &result {
                    self.endpoint.hold.block(*reason);
                }
                // A successful review has already reaped its child. A dialogue
                // still owns a live process even when closed normally.
                if child.id().is_some() {
                    supervise::cleanup(&mut child).await?;
                }
                result
            };
            drop((listener, wrong_ip, wrong_port));
            result
        })
        .await
    }
}

struct Worker<'a> {
    home: &'a Path,
    operation: Operation<'a>,
    workspace: &'a Path,
    route: rpc::LocalRoute<'a>,
    listener: &'a tokio::net::TcpListener,
    relay_port: u16,
    path: String,
    endpoint: &'a Endpoint,
}

impl Worker<'_> {
    // Only after the single OMP writer exits; isolate verification and fsync
    // from other sessions sharing the same small runtime.
    fn retain(
        &self,
        dir: &Path,
        job: &desk::Job,
        pending: &super::receipt::Pending,
        session: &str,
        digest: [u8; 32],
        answer: &str,
    ) {
        job.retained(tokio::task::block_in_place(|| {
            pending.check().and_then(|()| match self.operation {
                Operation::Resume(plan) => plan.save(self.home, dir, session, digest, answer),
                _ => history::save(self.home, dir, session, digest, answer),
            })
        }));
    }

    // Once the approved POST starts, another connection cannot belong to
    // this turn. Reject it even if OMP is waiting on it to finish the RPC.
    async fn no_followup<T>(
        listener: &tokio::net::TcpListener,
        work: impl Future<Output = Result<T, Failure>>,
    ) -> Result<T, Failure> {
        tokio::select! {
            biased;
            _ = listener.accept() => Err(Failure::Denied),
            result = work => result,
        }
    }

    // Do not give an unresponsive engine the entire generation deadline
    // after the HTTP body has ended (or keep a relay alive after RPC EOF).
    // Both independent completions are required. The outer turn deadline
    // and explicit cancellation still take priority over this drain window.
    async fn complete(
        listener: &tokio::net::TcpListener,
        rpc: impl Future<Output = Result<String, Failure>>,
        transfer: impl Future<Output = Result<(), Failure>>,
        drain: Duration,
    ) -> Result<String, Failure> {
        tokio::pin!(rpc, transfer);
        tokio::select! {
            result=&mut rpc=>{
                let text=result?;
                timeout(drain,transfer).await.map_err(|_|Failure::Deadline)??;
                Ok(text)
            }
            forwarded=&mut transfer=>{
                forwarded?;
                timeout(drain,Self::no_followup(listener, rpc)).await.map_err(|_|Failure::Deadline)?
            }
        }
    }

    async fn forward(
        &self,
        text: &str,
        started: &AtomicBool,
        history: Option<&mut body::History>,
        authorize: impl FnOnce(usize) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        // The static profile needs exactly one connection, after the prompt.
        let (mut client, _) = self.listener.accept().await.map_err(|_| Failure::Io)?;
        if !started.load(Ordering::Relaxed) {
            return Err(Failure::Denied);
        }
        let sending = async {
            let bytes = transport::receive(&mut client, &self.path, self.relay_port).await?;
            body::validate(
                &bytes,
                &self.endpoint.model,
                text,
                self.workspace,
                history,
                self.operation,
            )?;
            transport::forward(
                &self.endpoint.hold,
                &mut client,
                self.endpoint.port,
                bytes,
                authorize,
            )
            .await
        };
        if matches!(self.operation, Operation::Draft) {
            // A tool result can make OMP open another socket. Never accept
            // or forward it; keep reading the correlated result on RPC.
            sending.await
        } else {
            Self::no_followup(self.listener, sending).await
        }
    }
}

// Called inside the trusted supervisor. Only allow the precise profile
// requested by the parent. Never fall back to an unconfined engine.
pub(crate) fn worker(
    engine: &Path,
    session: &str,
    port: &str,
    model: &str,
    other: u16,
    profile: super::Profile,
) -> io::Result<()> {
    let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
    let endpoint = Endpoint::new(port, model).map_err(|_| denied())?;
    let home = std::env::current_dir()?;
    if !engine.is_absolute()
        || !cataly_core::valid_session(session)
        || home.parent() != Some(Path::new("/tmp"))
        || !home
            .file_name()
            .is_some_and(|s| s.as_encoded_bytes().starts_with(b"cataly-probe-"))
    {
        return Err(denied());
    }
    sandbox::require_stdio_only()?;
    lease::register()?;
    for addr in [
        (Ipv4Addr::new(127, 0, 0, 2), endpoint.port),
        (Ipv4Addr::LOCALHOST, other),
    ] {
        match TcpStream::connect_timeout(&addr.into(), Duration::from_millis(300)) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::ConnectionRefused
                ) => {}
            _ => return Err(denied()),
        }
    }
    if profile == super::Profile::Draft {
        rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
    }
    sandbox::confine(engine, &home)?;
    supervise::threads_only().map_err(io::Error::other)?;
    io::stdout().lock().write_all(MARKER)?;
    Err(super::prepare(
        engine,
        &home,
        session,
        &format!("cataly-local/{model}"),
        profile,
    )
    .into_std()
    .exec())
}

struct Grant<'a> {
    project: &'a Project,
    revision: u64,
    digest: [u8; 32],
    expires: Instant,
    tty: File,
    live: Option<(&'a desk::Job, &'a super::receipt::Pending)>,
    policy: Option<&'a policy::Policy>,
}

impl Grant<'_> {
    async fn revoked(&self) {
        let cancelled = async {
            match self.live {
                Some((job, _)) => job.cancel.notified().await,
                None => std::future::pending().await,
            }
        };
        if let Some(policy) = self.policy {
            tokio::select! {
                _ = cancelled => (),
                _ = policy.revoked() => (),
            }
        } else {
            cancelled.await;
        }
    }

    fn check_policy(&self) -> Result<(), Failure> {
        if let Some(policy) = self.policy {
            policy.verify().map_err(|_| Failure::Denied)?;
        }
        Ok(())
    }

    fn verify(&self) -> Result<(), Failure> {
        self.project
            .verify_review(self.revision, self.digest)
            .map_err(|_| Failure::Denied)?;
        if let Some((job, pending)) = self.live {
            verify_live(job, pending, &self.tty)?;
        } else if !review::still_connected(&self.tty) {
            return Err(Failure::Denied);
        }
        self.check_policy()?;
        if Instant::now() >= self.expires {
            return Err(Failure::Denied);
        }
        Ok(())
    }
}

fn verify_live(
    job: &desk::Job,
    pending: &super::receipt::Pending,
    tty: &File,
) -> Result<(), Failure> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    pending.check().map_err(|_| Failure::Storage)?;
    let mut fds = [PollFd::new(tty, PollFlags::RDHUP)];
    if job.stopped() || !matches!(poll(&mut fds, Some(&Timespec::default())), Ok(0)) {
        return Err(Failure::Denied);
    }
    Ok(())
}

async fn exchange(
    child: &mut Child,
    session: &str,
    route: rpc::LocalRoute<'_>,
    text: &str,
    grant: &Grant<'_>,
    started: &AtomicBool,
    permit: OwnedSemaphorePermit,
) -> Result<String, Failure> {
    let mut pipes = Pipes::take(child)?;
    pipes.configure(session, route, permit).await?;
    pipes
        .prompt(
            Completion::Review(child),
            text,
            started,
            grant.live.map(|(job, _)| job),
            || grant.verify(),
        )
        .await
}

struct Pipes {
    stdin: Option<tokio::process::ChildStdin>,
    reader: BufReader<tokio::process::ChildStdout>,
    line: Vec<u8>,
}

enum Completion<'a> {
    Review(&'a mut Child),
    Chat(&'a str),
}

impl Pipes {
    fn take(child: &mut Child) -> Result<Self, Failure> {
        Ok(Self {
            stdin: child.stdin.take(),
            reader: BufReader::new(child.stdout.take().ok_or(Failure::Spawn)?),
            line: Vec::new(),
        })
    }

    async fn configure(
        &mut self,
        session: &str,
        route: rpc::LocalRoute<'_>,
        _permit: OwnedSemaphorePermit,
    ) -> Result<(), Failure> {
        timeout(START, async {
            let mut marker = [0; MARKER.len()];
            self.reader
                .read_exact(&mut marker)
                .await
                .map_err(|_| Failure::Isolation)?;
            if marker != MARKER {
                return Err(Failure::Isolation);
            }
            setup(
                &mut self.reader,
                &mut self.line,
                self.stdin.as_mut().ok_or(Failure::Spawn)?,
                session,
                route,
            )
            .await
        })
        .await
        .map_err(|_| Failure::Deadline)?
    }

    async fn send_prompt(
        &mut self,
        id: &str,
        text: &str,
        started: &AtomicBool,
        job: Option<&desk::Job>,
        verify: impl FnOnce() -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        #[derive(serde::Serialize)]
        struct Prompt<'a> {
            r#type: &'static str,
            id: &'a str,
            message: &'a str,
        }
        let mut request = serde_json::to_vec(&Prompt {
            r#type: "prompt",
            id,
            message: text,
        })
        .map_err(|_| Failure::Protocol)?;
        request.push(b'\n');
        if request.len() as u64 > crate::MAX_FRAME_BYTES {
            return Err(Failure::Oversize);
        }
        verify()?;
        if let Some(job) = job {
            job.begin()?;
        }
        started.store(true, Ordering::Relaxed);
        self.stdin
            .as_mut()
            .ok_or(Failure::Spawn)?
            .write_all(&request)
            .await
            .map_err(|_| Failure::Io)
    }

    async fn prompt(
        &mut self,
        completion: Completion<'_>,
        text: &str,
        started: &AtomicBool,
        job: Option<&desk::Job>,
        verify: impl FnOnce() -> Result<(), Failure>,
    ) -> Result<String, Failure> {
        let chat_id = match &completion {
            Completion::Review(_) => None,
            Completion::Chat(id) => Some(*id),
        };
        let deadline = tokio::time::Instant::now() + TURN;
        tokio::time::timeout_at(deadline, async {
            self.send_prompt(
                chat_id.unwrap_or(answer::REVIEW),
                text,
                started,
                job,
                verify,
            )
            .await?;
            let mut answer = answer::Answer::new(chat_id);
            loop {
                if tokio::time::Instant::now() >= deadline {
                    return Err(Failure::Deadline);
                }
                self.line.clear();
                if !supervise::read_frame(&mut self.reader, &mut self.line).await? {
                    if chat_id.is_some() {
                        return Err(Failure::Exit);
                    }
                    break;
                }
                let settled = answer.accept(&self.line)?;
                if let Some(delta) = answer.delta.take()
                    && let Some(job) = job
                {
                    job.append(&delta)?;
                }
                if settled {
                    if chat_id.is_some() {
                        self.line.clear();
                        break;
                    }
                    self.stdin.take();
                }
            }
            let tokens = answer.tokens;
            let text = answer.finish()?;
            if let Completion::Review(child) = completion {
                supervise::wait_success(child, deadline).await?;
            } else if self.line.capacity() > cataly_protocol::TURN_PAGE {
                // Don't pin a high-water frame buffer for the entire idle TTL.
                self.line = Vec::new();
            }
            if let (Some(job), Some(tokens)) = (job, tokens) {
                job.report(tokens);
            }
            Ok(text)
        })
        .await
        .map_err(|_| Failure::Deadline)?
    }
}

async fn setup(
    reader: &mut BufReader<tokio::process::ChildStdout>,
    line: &mut Vec<u8>,
    stdin: &mut tokio::process::ChildStdin,
    session: &str,
    route: rpc::LocalRoute<'_>,
) -> Result<(), Failure> {
    let draft = route.draft;
    let expected = || Expected::LocalModel(route);
    let deadline = tokio::time::Instant::now() + START;
    if !supervise::read_frame(reader, line).await?
        || !matches!(rpc::decode(line, session, expected()), Ok(Signal::Ready))
    {
        return Err(Failure::Protocol);
    }
    for (id, command) in [
        ("probe",rpc::GET_STATE),
        ("set_auto_retry",b"{\"type\":\"set_auto_retry\",\"id\":\"set_auto_retry\",\"enabled\":false}\n"),
        ("set_cache_warming",b"{\"type\":\"set_cache_warming\",\"id\":\"set_cache_warming\",\"mode\":\"off\"}\n"),
        ("set_auto_compaction",b"{\"type\":\"set_auto_compaction\",\"id\":\"set_auto_compaction\",\"enabled\":false}\n"),
        ("set_event_filter",if draft {b"{\"type\":\"set_event_filter\",\"id\":\"set_event_filter\",\"events\":[\"message_end\",\"tool_execution_start\",\"tool_execution_end\"],\"messageUpdates\":\"delta\"}\n"} else {b"{\"type\":\"set_event_filter\",\"id\":\"set_event_filter\",\"events\":[\"message_update\",\"message_end\"],\"messageUpdates\":\"delta\"}\n"}),
    ] {
        stdin.write_all(command).await.map_err(|_| Failure::Io)?;
        loop {
            if tokio::time::Instant::now() >= deadline { return Err(Failure::Deadline); }
            line.clear();
            if !supervise::read_frame(reader,line).await? { return Err(Failure::Protocol); }
            // Saved sessions announce an empty advisor reset before get_state.
            // Never discard an event carrying an amount or any extra fields.
            if route.history.is_some() && id=="probe" && line.as_slice()==b"{\"type\":\"advisor_cost_changed\"}\n" {
                continue;
            }
            match rpc::decode(line,session,expected()) {
                Ok(Signal::Ignore) => continue,
                Ok(Signal::StorageFailed) => return Err(Failure::Storage),
                Ok(Signal::Session) if id == "probe" => break,
                Err(()) if id != "probe" && configured(line,id,draft) => break,
                _ => return Err(Failure::Protocol),
            }
        }
    }
    Ok(())
}

fn configured(line: &[u8], id: &str, draft: bool) -> bool {
    #[derive(serde::Deserialize)]
    struct Ack<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
        command: &'a str,
        id: &'a str,
        success: bool,
        #[serde(borrow)]
        data: Option<&'a serde_json::value::RawValue>,
    }
    let Ok(ack) = serde_json::from_slice::<Ack>(line) else {
        return false;
    };
    if !line.starts_with(b"{")
        || ack.kind != "response"
        || !ack.success
        || ack.id != id
        || ack.command != id
    {
        return false;
    }
    #[derive(serde::Deserialize)]
    struct Warming<'a> {
        mode: &'a str,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Filter<'a> {
        #[serde(borrow)]
        events: &'a serde_json::value::RawValue,
        message_updates: &'a str,
    }
    if matches!(id, "set_auto_retry" | "set_auto_compaction") {
        return ack.data.is_none();
    }
    let Some(data) = ack.data.map(|d| d.get()).filter(|s| s.starts_with('{')) else {
        return false;
    };
    match id {
        "set_cache_warming" => serde_json::from_str::<Warming>(data).is_ok_and(|d| d.mode == "off"),
        "set_event_filter" => serde_json::from_str::<Filter>(data).is_ok_and(|d| {
            d.message_updates == "delta"
                && if draft {
                    serde_json::from_str::<[&str; 3]>(d.events.get()).is_ok_and(|v| {
                        v == ["message_end", "tool_execution_start", "tool_execution_end"]
                    })
                } else {
                    serde_json::from_str::<[&str; 2]>(d.events.get())
                        .is_ok_and(|v| v == ["message_update", "message_end"])
                }
        }),
        _ => false,
    }
}
