//! Pure single-session lifecycle state: no wire types, runtime, clocks or I/O.

/// Session lifecycle phase, mirroring the protocol's `SessionPhase`.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Phase {
    Opening,
    Ready,
    Checking,
    Closing,
    Closed,
    Lost,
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
            phase: Phase::Opening,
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
    /// Opening/Ready/Checking -> Closing; true only for the call that transitioned.
    pub fn close(&mut self) -> bool {
        let running = matches!(self.phase, Phase::Opening | Phase::Ready | Phase::Checking);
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
    fn open_confirm_refresh() {
        let mut s = Session::default();
        assert_eq!((s.phase(), s.revision()), (Phase::Opening, 0));
        assert!(!s.refresh() && s.confirmed() && !s.confirmed());
        assert_eq!((s.phase(), s.revision()), (Phase::Ready, 1));
        assert!(s.refresh() && !s.refresh() && s.confirmed());
        assert_eq!((s.phase(), s.revision()), (Phase::Ready, 2));
    }

    #[test]
    fn close_before_confirmation_refuses_late_confirm() {
        let mut s = Session::default();
        assert!(s.close() && !s.close() && !s.confirmed() && !s.refresh());
        s.finish(true);
        s.finish(false);
        assert_eq!((s.phase(), s.revision()), (Phase::Closed, 0));
        assert!(!s.close() && !s.confirmed() && !s.refresh());
    }

    #[test]
    fn close_while_checking_then_failed_reap_is_lost() {
        let mut s = Session::default();
        assert!(s.confirmed() && s.refresh() && s.close() && !s.confirmed());
        s.finish(false);
        assert_eq!((s.phase(), s.revision()), (Phase::Lost, 1));
    }

    #[test]
    fn unexpected_exit_and_overflow_are_lost() {
        let mut s = Session::default();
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
