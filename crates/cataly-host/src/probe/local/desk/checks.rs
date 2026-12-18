//! A check is not a model turn. A host owns one bounded output until the
//! initiating view forgets it. Closing the view cancels, never detaches.
use super::{Changes, Fault, Lease, Reply, fault, pressure, wire};
use crate::probe::local::check::{Approved, Gate};
use std::sync::{Arc, OnceLock};
use wire::{CheckInfo, CheckPhase};

struct Outcome {
    result: Result<(i32, String), Fault>,
    storage_failed: bool,
    _reservation: Lease,
}

pub(super) struct Live {
    gate: Gate,
    done: OnceLock<Outcome>,
}

impl Live {
    pub(super) fn active(&self) -> bool {
        self.done.get().is_none()
    }

    pub(super) fn stop(&self) -> bool {
        if !self.active() {
            return false;
        }
        self.gate.stop();
        true
    }
}

// Construct before scheduling: even a panic or a task dropped before its
// first poll must wake the observer and fence the abandoned receipt.
struct Completion {
    live: Arc<Live>,
    changes: Arc<Changes>,
    reservation: Option<Lease>,
}

impl Completion {
    fn publish(&mut self, result: Result<(i32, String), Fault>, storage_failed: bool) {
        let Some(mut reservation) = self.reservation.take() else {
            return;
        };
        let keep = result
            .as_ref()
            .map_or(0, |(_, text)| text.capacity() as u64);
        reservation.resize(keep);
        let _ = self.live.done.set(Outcome {
            result,
            storage_failed,
            _reservation: reservation,
        });
        self.changes.changed();
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        self.publish(Err(Fault::Cleanup), true);
    }
}

struct Run {
    window: u64,
    generation: u64,
    session: String,
    live: Arc<Live>,
    owner: super::Task<()>,
    abandoned: bool,
}

impl Run {
    fn status(&self) -> Reply {
        let done = self.live.done.get();
        let (phase, started) = self.live.gate.snapshot();
        let mut info = CheckInfo {
            session: self.session.clone(),
            phase,
            started,
            exit: None,
            bytes: 0,
            cause: None,
            storage_failed: false,
        };
        if let Some(outcome) = done {
            info.phase = CheckPhase::Finished;
            info.storage_failed = outcome.storage_failed;
            match &outcome.result {
                Ok((exit, text)) => {
                    info.exit = Some(*exit);
                    info.bytes = text.len() as u64;
                }
                Err(e) => info.cause = Some(*e),
            }
        }
        Reply::CheckStatus(info)
    }

    fn read(&self, id: u64, offset: u64) -> Result<Reply, Fault> {
        let outcome = self.live.done.get().ok_or(Fault::Busy)?;
        let (_, text) = outcome.result.as_ref().map_err(|_| Fault::Denied)?;
        if offset >= text.len() as u64 {
            return Err(Fault::Changed);
        }
        let start = offset as usize;
        let end = text.floor_char_boundary((start + wire::TURN_PAGE).min(text.len()));
        Ok(Reply::Preview {
            path: self.session.clone(),
            offset,
            total: text.len() as u64,
            cursor: id,
            text: text.get(start..end).ok_or(Fault::InvalidPath)?.to_owned(),
        })
    }
}

#[derive(Default)]
pub(super) struct Checks {
    current: Option<Run>,
    fence: Option<Fault>,
}

impl Checks {
    pub fn occupied(&self) -> usize {
        usize::from(self.current.is_some())
    }

    pub fn active(&self) -> usize {
        usize::from(self.current.as_ref().is_some_and(|r| r.live.active()))
    }

    pub fn owns(&self, window: u64) -> bool {
        self.current
            .as_ref()
            .is_some_and(|run| run.window == window)
    }

    pub fn starting(&self) -> usize {
        usize::from(
            self.current
                .as_ref()
                .is_some_and(|run| run.live.active() && !run.live.gate.snapshot().1),
        )
    }

    pub fn ready(&self) -> Result<(), Fault> {
        self.fence.map_or(Ok(()), Err)
    }

    pub fn stop(&self) {
        if let Some(run) = &self.current {
            run.live.stop();
        }
    }

    pub fn close(&mut self, window: u64) {
        if let Some(run) = &mut self.current
            && run.window == window
        {
            run.abandoned = true;
            run.live.stop();
        }
    }

    pub fn reap(&mut self) {
        let Some(run) = &self.current else { return };
        let Some(done) = run.live.done.get() else {
            return;
        };
        if matches!(done.result, Err(Fault::Cleanup)) {
            self.fence = Some(Fault::Cleanup);
        } else if done.storage_failed || matches!(done.result, Err(Fault::Storage)) {
            self.fence = Some(Fault::Storage);
        }
        if run.abandoned {
            self.join();
        }
    }

    fn join(&mut self) {
        if let Some(run) = self.current.take()
            && (run.owner.join().is_err()
                || run
                    .live
                    .done
                    .get()
                    .is_none_or(|out| matches!(out.result, Err(Fault::Cleanup))))
        {
            self.fence = Some(Fault::Cleanup);
        }
    }

    pub fn shutdown(mut self) -> bool {
        self.stop();
        self.join();
        self.fence == Some(Fault::Cleanup)
    }

    pub fn launch(
        &mut self,
        identity: (u64, u64, String),
        approved: Approved,
        reservation: Lease,
        changes: &Arc<Changes>,
        monitor: &pressure::Monitor,
        scheduler: &super::Scheduler,
    ) -> Result<Reply, Fault> {
        let (window, generation, session) = identity;
        let live = Arc::new(Live {
            gate: Gate::watched(changes.clone()),
            done: OnceLock::new(),
        });
        monitor.register_check(&live);
        let mut completion = Completion {
            live: live.clone(),
            changes: changes.clone(),
            reservation: Some(reservation),
        };
        let owner = scheduler.spawn(async move {
            let (result, storage_failed) = approved.execute(&completion.live.gate).await;
            completion.publish(result.map_err(fault), storage_failed);
        });
        let run = self.current.insert(Run {
            window,
            generation,
            session,
            live,
            owner,
            abandoned: false,
        });
        changes.changed();
        Ok(run.status())
    }

    fn owned(&self, session: &str, window: u64, generation: u64) -> Result<&Run, Fault> {
        self.current
            .as_ref()
            .filter(|r| {
                !r.abandoned
                    && r.window == window
                    && r.generation == generation
                    && r.session == session
            })
            .ok_or(Fault::UnknownSession)
    }

    pub(super) fn verify_source(
        &self,
        session: &str,
        window: u64,
        generation: u64,
    ) -> Result<(), Fault> {
        self.confirmed(session, window, generation).map(|_| ())
    }

    pub(super) fn confirmed(
        &self,
        session: &str,
        window: u64,
        generation: u64,
    ) -> Result<(i32, &str), Fault> {
        let run = self.owned(session, window, generation)?;
        let outcome = run.live.done.get().ok_or(Fault::Busy)?;
        if outcome.storage_failed {
            return Err(Fault::Storage);
        }
        let (exit, output) = outcome.result.as_ref().map_err(|_| Fault::Denied)?;
        Ok((*exit, output))
    }

    pub fn dispatch(
        &mut self,
        request: wire::Request,
        window: u64,
        generation: u64,
        id: u64,
        changes: &Changes,
    ) -> Result<Reply, Fault> {
        use wire::Request::*;
        let session = match &request {
            WatchCheck { session }
            | StopCheck { session }
            | ReadCheck { session, .. }
            | ForgetCheck { session } => session,
            _ => return Err(Fault::Unsupported),
        };
        let run = self.owned(session, window, generation)?;
        match request {
            WatchCheck { .. } => {
                changes.arm()?;
                Ok(run.status())
            }
            StopCheck { .. } => {
                run.live.stop();
                Ok(run.status())
            }
            ReadCheck { offset, .. } => run.read(id, offset),
            ForgetCheck { session } => {
                if run.live.done.get().is_none() {
                    return Err(Fault::Busy);
                }
                self.reap();
                self.join();
                changes.changed();
                Ok(Reply::Acknowledged { id: session })
            }
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn abandoned_owner_wakes_observer_and_cannot_report_success() {
        use super::super::Budget;
        use std::{io::Read, os::unix::net::UnixStream};

        let (hints, mut peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let changes = Arc::new(Changes::new(Some(hints)));
        let live = Arc::new(Live {
            gate: Gate::watched(changes.clone()),
            done: OnceLock::new(),
        });
        let budget = Budget::new(1, 4096, 1024, 1024, 2048).unwrap();
        let mut reservation = budget.enter().unwrap();
        assert!(reservation.resize(2048));
        let completion = Completion {
            live: live.clone(),
            changes: changes.clone(),
            reservation: Some(reservation),
        };
        changes.arm().unwrap();
        drop(completion);
        let mut hint = [0];
        peer.read_exact(&mut hint).unwrap();
        assert_eq!(hint, [wire::SESSION_CHANGE]);
        let outcome = live.done.get().unwrap();
        assert_eq!(outcome.result, Err(Fault::Cleanup));
        assert!(outcome.storage_failed);
        assert_eq!(budget.used(), 1024);
        drop(live);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn a_check_alone_wakes_fallback_and_is_stopped_under_pressure() {
        let task = Arc::new(Live {
            gate: Gate::default(),
            done: OnceLock::new(),
        });
        task.gate.begin(|| Ok(())).unwrap();
        let (tx, rx) = mpsc::channel();
        let weak = Arc::downgrade(&task);
        let monitor = pressure::Monitor::sampling(move || {
            if let Some(task) = weak.upgrade() {
                let _ = tx.send(task.gate.snapshot().0);
            }
            Ok(0)
        });
        monitor.register_check(&task);
        for expected in [CheckPhase::Running, CheckPhase::Stopping] {
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), expected);
        }
    }
}
