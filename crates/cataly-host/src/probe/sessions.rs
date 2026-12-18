//! A single private connection owns the registry. Each task owns its OMP
//! pipes and waits only on its own child; never call wait(-1) in this role.
//! On macOS (`macos-probe`) every worker, in either role, is the Seatbelt
//! diagnostic chain and must report confinement before any RPC frame.

pub(super) mod changes;
#[cfg(target_os = "linux")]
mod scratch;
#[cfg(target_os = "macos")]
use super::darwin::CONFINED;
#[cfg(target_os = "linux")]
use super::prepare_diagnostic;
use super::{Failure, PROBE_BUDGET, private_home, session_id, supervise};
use crate::rpc::{self, Expected, Signal};
use cataly_core::session::{Phase, Session};
use cataly_protocol::{Fault, Reply, Request, SessionInfo, SessionPhase};
use changes::Changes;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::runtime::Runtime;
use tokio::sync::{Notify, Semaphore, SemaphorePermit};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout_at};

const CAPACITY: usize = cataly_protocol::TURN_LIMIT;
const CLOSE_BUDGET: Duration = Duration::from_secs(2);

// One per connection, across all worker and scheduler lifetimes.
#[derive(Default)]
struct Registry {
    changes: Changes,
    workspace: bool,
    #[cfg(target_os = "linux")]
    scratch: Mutex<cataly_core::session::ScratchGate>,
}

struct Control {
    id: String,
    state: Mutex<Session>,
    // At most one refresh is in flight. Close supersedes an undelivered refresh.
    wake: Notify,
    registry: Arc<Registry>,
    done: AtomicBool,
}

// Dropped as the owner exits, including on panic. An awakened reader might
// get here before Tokio marks the JoinHandle finished. Publish our own flag
// first so that it will join and collect the result, never miss the final edge.
struct Completion(Arc<Control>);

impl Drop for Completion {
    fn drop(&mut self) {
        self.0.done.store(true, Ordering::Release);
        self.0.registry.changes.changed();
    }
}

impl Control {
    fn lock(&self) -> MutexGuard<'_, Session> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn info(&self, state: &Session, end: &End) -> SessionInfo {
        SessionInfo {
            id: self.id.clone(),
            cause: end.cause,
            cleanup_failed: end.cleanup_failed,
            revision: state.revision(),
            phase: match state.phase() {
                Phase::Queued | Phase::Opening => SessionPhase::Opening,
                Phase::Ready => SessionPhase::Ready,
                Phase::Checking => SessionPhase::Checking,
                Phase::Closing => SessionPhase::Closing,
                Phase::Closed => SessionPhase::Closed,
                Phase::Lost => SessionPhase::Lost,
            },
        }
    }
}

// Terminal outcome of a session: the first fault observed, plus whether cleanup was unconfirmed.
#[derive(Default, Debug)]
struct End {
    cause: Option<Fault>,
    cleanup_failed: bool,
}

impl End {
    // The exchange cause takes precedence; a cleanup failure only fills an empty cause.
    fn from_results(exchange: Result<(), Failure>, cleanup: Result<(), Failure>) -> Self {
        let mut end = exchange.map_or_else(Self::from, |()| Self::default());
        if cleanup.is_err() {
            end.cause.get_or_insert(Fault::Cleanup);
            end.cleanup_failed = true;
        }
        end
    }
}

impl From<Failure> for End {
    fn from(failure: Failure) -> Self {
        let cleanup_failed = matches!(failure, Failure::Cleanup);
        Self {
            cause: Some(failure.fault()),
            cleanup_failed,
        }
    }
}

#[cfg(test)]
mod end_tests {
    use super::*;

    #[test]
    fn losing_one_engine_keeps_the_other_rows_decodable() {
        use Failure::*;
        for cleanup_failed in [false, true] {
            for (failure, cause) in [
                (Missing, Fault::Missing),
                (Spawn, Fault::Unavailable),
                (Profile, Fault::Isolation),
                (Isolation, Fault::Isolation),
                (Io, Fault::Unavailable),
                (Deadline, Fault::Deadline),
                (Protocol, Fault::Protocol),
                (Truncated, Fault::Protocol),
                (Oversize, Fault::Protocol),
                (Storage, Fault::Storage),
                (Exit, Fault::Exited),
                (Cleanup, Fault::Cleanup),
                #[cfg(target_os = "linux")]
                (Terminal, Fault::Unavailable),
                #[cfg(target_os = "linux")]
                (Denied, Fault::Denied),
                #[cfg(target_os = "linux")]
                (
                    ProviderHold(cataly_protocol::ProviderHold::Unresolved),
                    Fault::Denied,
                ),
                #[cfg(target_os = "linux")]
                (Cancellation, Fault::Unavailable),
            ] {
                let (mut client, mut server) = UnixStream::pair().unwrap();
                let cleanup = if cleanup_failed { Err(Cleanup) } else { Ok(()) };
                let end = End::from_results(Err(failure), cleanup);
                let ready = SessionInfo {
                    id: "11111111-1111-4111-8111-111111111111".into(),
                    phase: SessionPhase::Ready,
                    revision: 1,
                    cause: None,
                    cleanup_failed: false,
                };
                let lost = SessionInfo {
                    id: "22222222-2222-4222-8222-222222222222".into(),
                    phase: SessionPhase::Lost,
                    revision: 0,
                    cause: end.cause,
                    cleanup_failed: end.cleanup_failed,
                };
                cataly_protocol::respond(&mut server, 1, Reply::Sessions(vec![ready, lost]))
                    .unwrap();
                server.shutdown(std::net::Shutdown::Write).unwrap();
                let reply = cataly_protocol::call(&mut client, 1, Request::WatchSessions).unwrap();
                assert!(matches!(reply, Reply::Sessions(rows)
                    if rows[0].phase == SessionPhase::Ready
                        && rows[1].cause == Some(cause)
                        && rows[1].cleanup_failed == (cause == Fault::Cleanup || cleanup_failed)));
            }
        }
    }

    #[test]
    fn end_from_results_keeps_first_cause_and_flags_cleanup() {
        let both = End::from_results(Err(Failure::Storage), Err(Failure::Cleanup));
        assert_eq!(
            (both.cause, both.cleanup_failed),
            (Some(Fault::Storage), true)
        );
        let only = End::from_results(Ok(()), Err(Failure::Cleanup));
        assert_eq!(
            (only.cause, only.cleanup_failed),
            (Some(Fault::Cleanup), true)
        );
        let ok = End::from_results(Ok(()), Ok(()));
        assert_eq!((ok.cause, ok.cleanup_failed), (None, false));
    }
}

struct Slot {
    control: Arc<Control>,
    owner: Option<JoinHandle<End>>,
    end: End,
}

impl Slot {
    // The snapshot becomes immutable only after the cleanup outcome is known.
    fn join(&mut self, runtime: &Runtime) {
        if let Some(owner) = self.owner.take() {
            self.end = runtime.block_on(owner).unwrap_or(End {
                cause: Some(Fault::Unavailable),
                cleanup_failed: true,
            });
            self.control.lock().finish(self.end.cause.is_none());
        }
    }

    fn snapshot(&self) -> SessionInfo {
        self.control.info(&self.control.lock(), &self.end)
    }
}

// A file-only Workspace needs no worker thread, reactor or timer driver.
// Retain the runtime only while a worker can still require a join.
struct Scheduler {
    runtime: Runtime,
    starts: Arc<Semaphore>,
    // Share the spelling only. Each launch still checks the actual installation.
    engine: Arc<Path>,
}

impl Scheduler {
    fn new(engine: &Path) -> Result<Self, Fault> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            // Darwin may set CLOEXEC after pipe creation. Serialize the short
            // setup/spawn section, never the independent async RPC exchanges.
            .max_blocking_threads(if cfg!(target_os = "macos") {
                1
            } else {
                CAPACITY
            })
            .enable_io()
            .enable_time()
            .build()
            .map_err(|_| Fault::Unavailable)?;
        Ok(Self {
            runtime,
            starts: Arc::new(Semaphore::new(CAPACITY)),
            engine: Arc::from(engine),
        })
    }
}

pub(crate) fn serve(
    engine: &Path,
    channel: &UnixStream,
    hints: Option<UnixStream>,
    workspace: bool,
) -> io::Result<()> {
    let mut views =
        workspace.then(|| crate::ipc::windows::Windows::new(cataly_protocol::HostRole::Workspace));
    let mut limit = CAPACITY;
    let registry = Arc::new(Registry {
        changes: Changes::new(hints),
        workspace,
        #[cfg(target_os = "linux")]
        scratch: Mutex::default(),
    });
    let mut scheduler: Option<Scheduler> = None;
    let mut slots: Vec<Slot> = Vec::new();
    let result = crate::ipc::serve_requests(channel, |request, id| {
        if let Request::SetCapacity { jobs } = request {
            limit = crate::ipc::capacity(jobs, !slots.is_empty())?;
            return Ok(Reply::Capacity { jobs });
        }
        if matches!(request, Request::OpenSession) && slots.len() >= limit {
            return Err(Fault::Capacity);
        }
        // The project never crosses the worker boundary. Opening or comparing
        // files cannot spawn an engine, and worker loss cannot discard a review.
        if let Some(views) = views.as_mut()
            && matches!(
                request,
                Request::OpenWindow
                    | Request::CloseWindow { .. }
                    | Request::InWindow { .. }
                    | Request::OpenTranscript { .. }
                    | Request::OpenExcerpts { .. }
                    | Request::OpenBranchExcerpts { .. }
                    | Request::Pieces { .. }
                    | Request::ListBranches { .. }
                    | Request::BranchPage { .. }
                    | Request::OpenBranch { .. }
                    | Request::CloseBranches { .. }
                    | Request::CloseTranscript { .. }
                    | Request::Text { .. }
                    | Request::Open { .. }
                    | Request::List { .. }
                    | Request::DirectoryPage { .. }
                    | Request::CloseDirectory { .. }
                    | Request::Preview { .. }
                    | Request::Page { .. }
                    | Request::Baseline { .. }
                    | Request::Compare { .. }
                    | Request::ReadReview { .. }
                    | Request::ReleaseReview { .. }
                    | Request::PrepareReview { .. }
                    | Request::VerifyReview { .. }
            )
        {
            return views.dispatch(request, id, |project, _, request| {
                if matches!(request, Request::RecoverReview { .. }) {
                    return Err(Fault::Denied);
                }
                crate::ipc::files(project, request, id)
            });
        }
        // Arm before even collecting finished tasks. A concurrent transition
        // is either visible in this snapshot or produces a new wakeup (or both).
        if matches!(request, Request::WatchSessions) {
            registry.changes.arm()?;
        }
        if let Some(active) = &scheduler {
            let mut needs_reaper = false;
            for slot in &mut slots {
                if slot.owner.is_some() && slot.control.done.load(Ordering::Acquire) {
                    slot.join(&active.runtime);
                }
                // After a timed-out wait Tokio may still own an orphaned
                // child. Keep its signal driver alive until host shutdown.
                needs_reaper |= slot.owner.is_some() || slot.end.cleanup_failed;
            }
            if !needs_reaper {
                scheduler = None;
            }
        }
        dispatch(&mut scheduler, engine, &mut slots, &registry, request)
    });
    // Signal all owners before waiting on any of them, even for malformed IPC.
    for slot in &slots {
        if slot.control.lock().close() {
            slot.control.wake.notify_one();
        }
    }
    if let Some(active) = scheduler {
        for slot in &mut slots {
            slot.join(&active.runtime);
        }
    }
    if slots.iter().any(|s| s.end.cleanup_failed) {
        return Err(io::Error::other("session cleanup failed"));
    }
    result
}

#[cfg(target_os = "linux")]
pub(super) fn admit_one() -> Result<(), Fault> {
    admit(&[], super::memory::available)
}

fn admit(slots: &[Slot], measure: impl FnOnce() -> io::Result<u64>) -> Result<(), Fault> {
    if slots.len() >= cataly_protocol::MAX_JOBS {
        return Err(Fault::Capacity);
    }
    if slots.iter().any(|slot| slot.end.cleanup_failed) {
        return Err(Fault::Cleanup);
    }
    reserve(starting(slots), true, measure)
}

// Count queued and closing starts until confirmation or reap. Sample OS
// memory afterwards so a concurrent confirmation can only over-reserve.
fn starting(slots: &[Slot]) -> usize {
    slots
        .iter()
        .filter(|slot| slot.owner.is_some() && slot.control.lock().revision() == 0)
        .count()
}

pub(super) fn reserve(
    starting: usize,
    new_worker: bool,
    measure: impl FnOnce() -> io::Result<u64>,
) -> Result<(), Fault> {
    let available = measure().map_err(|_| Fault::MemoryUnknown)?;
    if !cataly_core::pressure::allows(Some(available), starting, new_worker) {
        return Err(Fault::MemoryPressure);
    }
    Ok(())
}

#[test]
fn admission_keeps_a_closing_start_reserved_until_reaped() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut slots = [Slot {
        control: Arc::new(Control {
            id: String::from("starting"),
            state: Mutex::default(),
            wake: Notify::new(),
            registry: Arc::default(),
            done: AtomicBool::new(false),
        }),
        owner: Some(runtime.spawn(async { End::default() })),
        end: End::default(),
    }];
    use cataly_core::pressure::{HEADROOM, PER_STARTING};
    let one = HEADROOM + PER_STARTING;
    assert_eq!(admit(&slots, || Ok(one)), Err(Fault::MemoryPressure));
    assert_eq!(admit(&slots, || Ok(one + PER_STARTING)), Ok(()));
    assert!(slots[0].control.lock().close());
    assert_eq!(admit(&slots, || Ok(one)), Err(Fault::MemoryPressure));
    slots[0].join(&runtime);
    assert_eq!(
        admit(&slots, || Err(io::ErrorKind::PermissionDenied.into())),
        Err(Fault::MemoryUnknown)
    );
    assert_eq!(admit(&slots, || Ok(one - 1)), Err(Fault::MemoryPressure));
    assert_eq!(admit(&slots, || Ok(one)), Ok(()));
}

fn dispatch(
    scheduler: &mut Option<Scheduler>,
    engine: &Path,
    slots: &mut Vec<Slot>,
    registry: &Arc<Registry>,
    request: Request,
) -> Result<Reply, Fault> {
    let index_of = |id: &str| {
        slots
            .iter()
            .position(|s| s.control.id == id)
            .ok_or(Fault::UnknownSession)
    };
    let (id, closing) = match request {
        Request::Memory => return Ok(super::memory::snapshot(starting(slots), false)),
        Request::Sessions | Request::WatchSessions => {
            return Ok(Reply::Sessions(slots.iter().map(Slot::snapshot).collect()));
        }
        Request::AcknowledgeSession(seen) => {
            let index = index_of(&seen.id)?;
            let slot = &slots[index];
            if slot.owner.is_some() {
                return Err(Fault::Busy);
            }
            if slot.end.cleanup_failed {
                return Err(Fault::Cleanup);
            }
            if slot.snapshot() != seen {
                return Err(Fault::Changed);
            }
            slots.remove(index);
            registry.changes.changed();
            return Ok(Reply::Acknowledged { id: seen.id });
        }
        Request::OpenSession => {
            // Both Darwin roles launch the Seatbelt chain, which only accepts
            // the kernel's canonical spelling. Reject before taking a slot.
            #[cfg(target_os = "macos")]
            super::darwin::check_engine(engine).map_err(|error| match error.kind() {
                io::ErrorKind::NotFound => Fault::Missing,
                _ => Fault::Isolation,
            })?;
            admit(slots, super::memory::available)?;
            #[cfg(target_os = "linux")]
            if registry.workspace {
                let metadata = engine.metadata().map_err(|error| match error.kind() {
                    io::ErrorKind::NotFound => Fault::Missing,
                    _ => Fault::Unavailable,
                })?;
                if !metadata.is_file() {
                    return Err(Fault::Denied);
                }
            }
            let control = Arc::new(Control {
                id: session_id().map_err(|_| Fault::Unavailable)?,
                state: Mutex::default(),
                wake: Notify::new(),
                registry: registry.clone(),
                done: AtomicBool::new(false),
            });
            let end = End::default();
            let info = control.info(&control.lock(), &end);
            let active = match scheduler {
                Some(active) => active,
                None => scheduler.insert(Scheduler::new(engine)?),
            };
            let owner = active.runtime.spawn(run(
                active.engine.clone(),
                Completion(control.clone()),
                active.starts.clone(),
                Instant::now(),
            ));
            slots.push(Slot {
                control,
                owner: Some(owner),
                end,
            });
            registry.changes.changed();
            return Ok(Reply::Session(info));
        }
        Request::RefreshSession { id } => (id, false),
        Request::CloseSession { id } => (id, true),
        _ => return Err(Fault::Denied),
    };
    let slot = &slots[index_of(&id)?];
    let control = &slot.control;
    let mut state = control.lock();
    if closing && (slot.owner.is_none() || state.phase() == Phase::Closing) {
        return Ok(Reply::Session(control.info(&state, &slot.end)));
    }
    let changed = if closing {
        state.close()
    } else {
        state.refresh()
    };
    if !changed {
        return Err(Fault::Busy);
    }
    let info = control.info(&state, &slot.end);
    drop(state);
    control.wake.notify_one();
    registry.changes.changed();
    Ok(Reply::Session(info))
}

#[cfg(target_os = "linux")]
const CONFINED: &[u8] = b"confined\n";

// The manager must still be able to start other sessions. Install the
// irreversible process filter in a fresh child and replace it in-place with
// OMP, preserving the manager's child PID and both RPC pipes.
#[cfg(target_os = "linux")]
pub(crate) fn exec(engine: &Path, session: &str, workspace: bool) {
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    let Ok(home) = std::env::current_dir() else {
        return;
    };
    if !(home.parent() == Some(Path::new("/tmp")) || (workspace && scratch::valid_home(&home)))
        || !home
            .file_name()
            .is_some_and(|s| s.as_encoded_bytes().starts_with(b"cataly-probe-"))
        || !cataly_core::valid_session(session)
    {
        return;
    }
    let bundled = if workspace {
        let Ok(granted) = super::sandbox::require_stdio_only()
            .and_then(|()| super::sandbox::confine_workspace(engine, &home))
        else {
            return;
        };
        granted
    } else {
        false
    };
    if supervise::threads_only().is_err() {
        return;
    }
    if workspace {
        if supervise::deny_new_sockets().is_err()
            || io::stdout().lock().write_all(CONFINED).is_err()
        {
            return;
        }
    } else if supervise::restrict_sockets().is_err() {
        return;
    }
    let _ = prepare_diagnostic(engine, &home, session, bundled)
        .into_std()
        .exec();
}

async fn run(
    engine: Arc<Path>,
    owner: Completion,
    starts: Arc<Semaphore>,
    admitted: Instant,
) -> End {
    // FIFO queue time is not engine startup time. A full registry can have
    // seven preceding waves of four. Only status probes queue here, never
    // an approval or a prompt. Close remains immediate even at saturation.
    let (permit, recheck) = match starts.try_acquire() {
        Ok(permit) => (permit, None),
        Err(_) => {
            let waves = (cataly_protocol::MAX_JOBS - 1) / CAPACITY;
            let until = admitted + (PROBE_BUDGET + CLOSE_BUDGET) * waves as u32;
            let permit = tokio::select! {
                biased;
                _ = owner.0.wake.notified() => return End::default(),
                _ = sleep_until(until) => return Failure::Deadline.into(),
                permit = starts.acquire() => permit.expect("startup semaphore is never closed"),
            };
            (permit, Some(CAPACITY - starts.available_permits() - 1))
        }
    };
    let mut permit = Some(permit);
    let deadline = Instant::now() + PROBE_BUDGET;
    let setup = owner.0.clone();
    #[cfg(target_os = "linux")]
    let workspace = setup.registry.workspace;
    let started = tokio::task::spawn_blocking(move || {
        if setup.lock().phase() == Phase::Closing {
            return Ok(None);
        }
        // The earlier sample predates the wait. Recheck before creating
        // a private home, off the async worker and outside the state lock.
        let home = if let Some(others) = recheck {
            let measured = super::memory::available();
            #[cfg(target_os = "linux")]
            let available = measured.as_ref().ok().copied();
            reserve(others, true, || measured).map_err(|cause| End {
                cause: Some(cause),
                cleanup_failed: false,
            })?;
            #[cfg(target_os = "linux")]
            {
                setup.registry.queued_home(available)?
            }
            #[cfg(target_os = "macos")]
            {
                private_home()?
            }
        } else {
            private_home()?
        };
        #[cfg(target_os = "linux")]
        let command = {
            let mut command = tokio::process::Command::new("/proc/self/exe");
            command
                .env_clear()
                .current_dir(home.path())
                .arg(if workspace {
                    "workspace-exec"
                } else {
                    "session-exec"
                })
                .arg(engine.as_ref())
                .arg(&setup.id);
            command
        };
        // The only Darwin launcher: Seatbelt, then the in-process controls.
        #[cfg(target_os = "macos")]
        let command = match super::darwin::command(&engine, home.path(), &setup.id) {
            Ok(command) => command,
            Err(cause) => {
                home.close().map_err(|_| Failure::Cleanup)?;
                return Err(End::from(cause));
            }
        };
        // A close may have arrived during filesystem setup. Commit the
        // launch only here, never hold the control lock over spawn.
        if !setup.lock().start() {
            #[cfg(target_os = "linux")]
            if scratch::selected(home.path()) {
                setup.registry.scratch_gate().cancelled();
            }
            home.close().map_err(|_| Failure::Cleanup)?;
            return Ok(None);
        }
        let child = if Instant::now() >= deadline {
            Err(Failure::Deadline)
        } else {
            supervise::piped(command)
                .spawn()
                .map_err(|_| Failure::Spawn)
        };
        match child {
            Ok(child) => Ok(Some((home, child))),
            Err(cause) => {
                #[cfg(target_os = "linux")]
                if scratch::selected(home.path()) {
                    setup.registry.scratch_gate().failed();
                }
                home.close().map_err(|_| Failure::Cleanup)?;
                Err(End::from(cause))
            }
        }
    })
    .await
    .unwrap_or_else(|_| Err(Failure::Cleanup.into()));
    let (home, mut child) = match started {
        Ok(Some(pair)) => pair,
        Ok(None) => return End::default(),
        Err(error) => return error,
    };
    #[cfg(target_os = "linux")]
    let scratch = scratch::selected(home.path());
    let result = drive(
        &mut child,
        &owner.0,
        deadline,
        &mut permit,
        #[cfg(target_os = "linux")]
        scratch,
    )
    .await;
    #[cfg(target_os = "linux")]
    if scratch && permit.is_some() {
        let mut gate = owner.0.registry.scratch_gate();
        if result.is_err() {
            gate.failed();
        } else {
            gate.cancelled();
        }
    }
    let cleanup = async {
        if result.is_err() {
            supervise::cleanup(&mut child).await?;
        }
        tokio::task::spawn_blocking(move || home.close())
            .await
            .map_err(|_| Failure::Cleanup)?
            .map_err(|_| Failure::Cleanup)
    }
    .await;
    End::from_results(result, cleanup)
}

async fn drive(
    child: &mut Child,
    control: &Control,
    startup: Instant,
    permit: &mut Option<SemaphorePermit<'_>>,
    #[cfg(target_os = "linux")] scratch: bool,
) -> Result<(), Failure> {
    let mut input = child.stdin.take();
    let mut reader = BufReader::new(child.stdout.take().ok_or(Failure::Spawn)?);
    if control.registry.workspace || cfg!(target_os = "macos") {
        timeout_at(startup, supervise::expect_marker(&mut reader, CONFINED))
            .await
            .map_err(|_| Failure::Deadline)??;
    }
    let mut line = Vec::new();
    let mut ready = false;
    let mut pending = String::new();
    let mut request = String::new();
    let mut deadline = Some(startup);
    loop {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(Failure::Deadline);
        }
        tokio::select! {
            biased;
            _ = control.wake.notified(), if input.is_some() => {
                let (phase, revision) = {
                    let state = control.lock();
                    (state.phase(), state.revision())
                };
                match phase {
                    Phase::Closing => {
                        drop(input.take());
                        deadline = Some(Instant::now() + CLOSE_BUDGET);
                    }
                    Phase::Checking => {
                        use std::fmt::Write;
                        write!(pending, "state-{revision}").map_err(|_| Failure::Protocol)?;
                        request.clear();
                        writeln!(request, "{{\"type\":\"get_state\",\"id\":\"{pending}\"}}").map_err(|_| Failure::Protocol)?;
                        let until = Instant::now() + PROBE_BUDGET;
                        let pipe = input.as_mut().ok_or(Failure::Io)?;
                        timeout_at(until, pipe.write_all(request.as_bytes())).await.map_err(|_| Failure::Deadline)?.map_err(|_| Failure::Io)?;
                        deadline = Some(until);
                    }
                    _ => return Err(Failure::Protocol),
                }
                continue;
            }
            _ = async { if let Some(d) = deadline { sleep_until(d).await } }, if deadline.is_some() => return Err(Failure::Deadline),
            frame = supervise::read_frame(&mut reader, &mut line) => {
                if !frame? {
                    if input.is_some() { return Err(Failure::Exit); }
                    return supervise::wait_success(child, deadline.ok_or(Failure::Protocol)?).await;
                }
            }
        }
        match rpc::decode(&line, &control.id, Expected::Probe(&pending)) {
            Ok(Signal::Ready) if !ready => {
                ready = true;
                if let Some(pipe) = &mut input {
                    timeout_at(startup, pipe.write_all(rpc::GET_STATE))
                        .await
                        .map_err(|_| Failure::Deadline)?
                        .map_err(|_| Failure::Io)?;
                    pending.push_str("probe");
                }
            }
            Ok(Signal::Session) => {
                pending.clear();
                let mut state = control.lock();
                if state.phase() != Phase::Closing {
                    if !state.confirmed() {
                        return Err(Failure::Protocol);
                    }
                    deadline = None;
                    drop(state);
                    #[cfg(target_os = "linux")]
                    if scratch && permit.is_some() {
                        control.registry.scratch_gate().confirmed();
                    }
                    drop(permit.take());
                    control.registry.changes.changed();
                }
            }
            Ok(Signal::Ignore) if ready => {}
            Ok(Signal::StorageFailed) => return Err(Failure::Storage),
            _ => return Err(Failure::Protocol),
        }
        // A near-limit startup frame must not pin a MiB per idle session.
        if line.capacity() > cataly_protocol::TURN_PAGE && pending.is_empty() {
            line = Vec::new();
        } else {
            line.clear();
        }
    }
}
