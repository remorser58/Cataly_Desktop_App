//! Pure single-session lifecycle state: no wire types, runtime, clocks or I/O.

/// Queued and Opening are both unconfirmed to an IPC observer.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Phase {
    Queued,
    Opening,
    Ready,
    Checking,
    Closing,
    Closed,
    Lost,
}

/// A mount can look usable while the engine is unable to load code there.
/// Allow one unproven start per connection, not one per concurrent worker.
#[derive(Default, Debug, PartialEq, Eq)]
pub enum ScratchGate {
    #[default]
    Untried,
    Trying,
    Enabled,
    Disabled,
}

impl ScratchGate {
    /// A refusal means use the ordinary location now, never wait or retry.
    pub fn begin(&mut self) -> bool {
        match self {
            Self::Untried => {
                *self = Self::Trying;
                true
            }
            Self::Enabled => true,
            Self::Trying | Self::Disabled => false,
        }
    }

    /// Only a matched first state response proves that the engine loaded.
    /// Other concurrent starts cannot undo a failure on this connection.
    pub fn confirmed(&mut self) {
        if *self == Self::Trying {
            *self = Self::Enabled;
        }
    }

    pub fn cancelled(&mut self) {
        if *self == Self::Trying {
            *self = Self::Untried;
        }
    }

    pub fn failed(&mut self) {
        *self = Self::Disabled;
    }
}

/// Phase and revision of one session. Intentionally neither `Clone` nor `Copy`.
#[derive(Debug)]
pub struct Session {
    phase: Phase,
    revision: u64,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            phase: Phase::Queued,
            revision: 0,
        }
    }
}

impl Session {
    pub fn phase(&self) -> Phase {
        self.phase
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    /// The one launch decision, serialized with close. A queued cancellation
    /// needs no worker and a failed launch cannot be retried on this session.
    pub fn start(&mut self) -> bool {
        if self.phase != Phase::Queued {
            return false;
        }
        self.phase = Phase::Opening;
        true
    }
    /// Ready -> Checking.
    pub fn refresh(&mut self) -> bool {
        let ready = self.phase == Phase::Ready;
        if ready {
            self.phase = Phase::Checking;
        }
        ready
    }
    /// Opening/Checking -> Ready with the next revision; overflow -> Lost.
    pub fn confirmed(&mut self) -> bool {
        if !matches!(self.phase, Phase::Opening | Phase::Checking) {
            return false;
        }
        match self.revision.checked_add(1) {
            Some(next) => {
                self.revision = next;
                self.phase = Phase::Ready;
            }
            None => self.phase = Phase::Lost,
        }
        self.phase == Phase::Ready
    }
    /// A close wins over a queued start or a pending refresh.
    pub fn close(&mut self) -> bool {
        let running = matches!(
            self.phase,
            Phase::Queued | Phase::Opening | Phase::Ready | Phase::Checking
        );
        if running {
            self.phase = Phase::Closing;
        }
        running
    }
    /// Reap outcome: clean exit while Closing -> Closed, otherwise Lost. Terminal states are sticky.
    pub fn finish(&mut self, clean: bool) {
        self.phase = match self.phase {
            Phase::Closing if clean => Phase::Closed,
            Phase::Closed | Phase::Lost => return,
            _ => Phase::Lost,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_fanout_requires_confirmation_and_never_revives_after_failure() {
        let mut gate = ScratchGate::default();
        assert!(gate.begin());
        assert!(!gate.begin());
        gate.cancelled();
        assert!(gate.begin());
        assert!(!gate.begin());
        gate.confirmed();
        assert!(gate.begin() && gate.begin());
        gate.cancelled();
        assert!(gate.begin());
        gate.failed();
        gate.confirmed();
        gate.cancelled();
        assert!(!gate.begin());

        let mut rejected = ScratchGate::default();
        assert!(rejected.begin());
        rejected.failed();
        assert!(!rejected.begin());
    }

    #[test]
    fn queued_close_never_grants_a_launch() {
        let mut s = Session::default();
        assert!(!s.confirmed() && !s.refresh());
        assert!(s.close() && !s.start());
        s.finish(true);
        assert_eq!((s.phase(), s.revision()), (Phase::Closed, 0));
        assert!(!s.start());
    }

    #[test]
    fn open_confirm_refresh() {
        let mut s = Session::default();
        assert!(s.start() && !s.start());
        assert_eq!((s.phase(), s.revision()), (Phase::Opening, 0));
        assert!(!s.refresh() && s.confirmed() && !s.confirmed());
        assert_eq!((s.phase(), s.revision()), (Phase::Ready, 1));
        assert!(s.refresh() && !s.refresh() && s.confirmed());
        assert_eq!((s.phase(), s.revision()), (Phase::Ready, 2));
    }

    #[test]
    fn close_before_confirmation_refuses_late_confirm() {
        let mut s = Session::default();
        assert!(s.start());
        assert!(s.close() && !s.close() && !s.confirmed() && !s.refresh());
        s.finish(true);
        s.finish(false);
        assert_eq!((s.phase(), s.revision()), (Phase::Closed, 0));
        assert!(!s.close() && !s.confirmed() && !s.refresh());
    }

    #[test]
    fn close_while_checking_then_failed_reap_is_lost() {
        let mut s = Session::default();
        assert!(s.start());
        assert!(s.confirmed() && s.refresh() && s.close() && !s.confirmed());
        s.finish(false);
        assert_eq!((s.phase(), s.revision()), (Phase::Lost, 1));
    }

    #[test]
    fn unexpected_exit_and_overflow_are_lost() {
        let mut s = Session::default();
        assert!(s.start());
        assert!(s.confirmed());
        s.finish(true);
        s.finish(true);
        assert!(!s.close() && !s.confirmed() && !s.refresh());
        assert_eq!(s.phase(), Phase::Lost);
        let mut s = Session {
            phase: Phase::Checking,
            revision: u64::MAX,
        };
        assert!(!s.confirmed());
        assert_eq!((s.phase(), s.revision()), (Phase::Lost, u64::MAX));
    }
}
