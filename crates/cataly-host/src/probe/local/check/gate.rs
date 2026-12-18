//! Check-copy control gate: Queued -> Running -> Stopping.
//! `Finished` is owned by the runner, not by the gate.

use crate::probe::sessions::changes::Changes;
use std::sync::Arc;
use std::sync::{Mutex, MutexGuard};

use cataly_protocol::CheckPhase;
use tokio::sync::Notify;

#[derive(Default)]
struct State {
    stopped: bool,
    started: bool,
}

#[derive(Default)]
pub(in crate::probe::local) struct Gate {
    state: Mutex<State>,
    notify: Notify,
    changes: Option<Arc<Changes>>,
}

impl Gate {
    pub(in crate::probe::local) fn watched(changes: Arc<Changes>) -> Self {
        Self {
            changes: Some(changes),
            ..Self::default()
        }
    }

    fn changed(&self) {
        if let Some(changes) = &self.changes {
            changes.changed();
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queued -> Running exactly once. Any other state is a cancellation.
    pub(in crate::probe::local) fn begin(
        &self,
        send: impl FnOnce() -> Result<(), super::Failure>,
    ) -> Result<(), super::Failure> {
        let mut s = self.lock();
        if s.stopped || s.started {
            return Err(super::Failure::Cancellation);
        }
        // Serialize the actual nonblocking permission byte with stop().
        send()?;
        s.started = true;
        drop(s);
        self.changed();
        Ok(())
    }

    /// Queued|Running -> Stopping. Returns `false` if already stopping.
    pub(in crate::probe::local) fn stop(&self) -> bool {
        {
            let mut s = self.lock();
            if s.stopped {
                return false;
            }
            s.stopped = true;
        }
        self.notify.notify_one();
        self.changed();
        true
    }

    /// Resolves once `stop()` has been called, including before this was awaited.
    pub(in crate::probe::local) async fn cancelled(&self) {
        // One execution waiter. notify_one also retains a pre-wait stop.
        self.notify.notified().await;
    }

    pub(in crate::probe::local) fn snapshot(&self) -> (CheckPhase, bool) {
        let s = self.lock();
        let phase = if s.stopped {
            CheckPhase::Stopping
        } else if s.started {
            CheckPhase::Running
        } else {
            CheckPhase::Queued
        };
        (phase, s.started)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::{Pin, pin};
    use std::task::{Context, Waker};

    fn ready(f: Pin<&mut impl Future<Output = ()>>) -> bool {
        f.poll(&mut Context::from_waker(Waker::noop())).is_ready()
    }

    fn cancelled_err(r: Result<(), super::super::Failure>) -> bool {
        matches!(r, Err(super::super::Failure::Cancellation))
    }

    #[test]
    fn begin_once() {
        let g = Gate::default();
        assert!(g.begin(|| Ok(())).is_ok());
        assert!(cancelled_err(g.begin(|| panic!("replayed"))));
        assert!(matches!(g.snapshot(), (CheckPhase::Running, true)));
    }

    #[test]
    fn stop_before_begin() {
        let g = Gate::default();
        assert!(g.stop());
        assert!(cancelled_err(g.begin(|| panic!("cancelled"))));
        assert!(matches!(g.snapshot(), (CheckPhase::Stopping, false)));
    }

    #[test]
    fn failed_gate_write_is_not_a_started_command() {
        let gate = Gate::default();
        assert_eq!(
            gate.begin(|| Err(super::super::Failure::Io)),
            Err(super::super::Failure::Io)
        );
        assert_eq!(gate.snapshot(), (CheckPhase::Queued, false));
    }

    #[test]
    fn begin_then_stop_remembers_started() {
        let g = Gate::default();
        g.begin(|| Ok(())).unwrap();
        assert!(g.stop());
        assert!(!g.stop());
        assert!(matches!(g.snapshot(), (CheckPhase::Stopping, true)));
    }

    #[test]
    fn stop_before_wait() {
        let g = Gate::default();
        g.begin(|| Ok(())).unwrap();
        assert!(g.stop());
        assert!(ready(pin!(g.cancelled())));
    }

    #[test]
    fn stop_after_future_created_before_first_poll() {
        let g = Gate::default();
        let mut w = pin!(g.cancelled());
        assert!(g.stop());
        assert!(ready(w.as_mut()));
    }

    #[test]
    fn stop_while_waiting() {
        let g = Gate::default();
        g.begin(|| Ok(())).unwrap();
        let mut w = pin!(g.cancelled());
        assert!(!ready(w.as_mut()));
        assert!(g.stop());
        assert!(ready(w.as_mut()));
    }
}
