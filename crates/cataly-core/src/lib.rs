//! Pure single-generation state for recorded and live command diagnostics.
//!
//! Records only evidence reported by the host. No IO, no replay, and no
//! inference of success or cancellation from a disconnect.

pub mod budget;
mod cancel;
pub mod pressure;
pub mod session;
pub mod text;
pub mod turn;
pub use cancel::{CancelCheck, valid_session};

/// Host connection status for the single generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connection {
    Connected,
    Disconnected,
    NeedsReview,
}

/// Whether command termination was confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Execution {
    Unconfirmed,
    Ended,
}

/// Confirmed command result; `Unknown` when effects are unknown or unattributed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Unknown,
    Succeeded,
    Failed,
    Cancelled,
}

/// Storage status; `Failed` is sticky.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Storage {
    Unconfirmed,
    Failed,
}

/// Point-in-time view of an [`Observation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    pub connection: Connection,
    pub execution: Execution,
    pub outcome: Outcome,
    pub storage: Storage,
}

/// Evidence accumulated for one generation of the single command.
#[derive(Debug)]
pub struct Observation {
    state: Snapshot,
    generation_used: bool,
}

impl Default for Observation {
    fn default() -> Self {
        Self {
            state: Snapshot {
                connection: Connection::Disconnected,
                execution: Execution::Unconfirmed,
                outcome: Outcome::Unknown,
                storage: Storage::Unconfirmed,
            },
            generation_used: false,
        }
    }
}

impl Observation {
    /// Host verified identity. Valid once; any repeat or reconnect invalidates.
    pub fn connected(&mut self) {
        if self.generation_used || self.state.connection == Connection::NeedsReview {
            self.invalidate();
            return;
        }
        self.generation_used = true;
        self.state.connection = Connection::Connected;
    }

    /// Unique confirmed termination. Only valid while connected and not yet ended.
    pub fn completed(&mut self, outcome: Outcome) {
        if self.state.connection != Connection::Connected
            || self.state.execution == Execution::Ended
        {
            self.invalidate();
            return;
        }
        self.state.execution = Execution::Ended;
        self.state.outcome = outcome;
    }

    /// Records a storage failure; independent of all other state and sticky.
    pub fn storage_failed(&mut self) {
        self.state.storage = Storage::Failed;
    }

    /// Connection lost; keeps any previously confirmed termination and outcome.
    pub fn disconnect(&mut self) {
        if self.state.connection == Connection::Connected {
            self.state.connection = Connection::Disconnected;
        }
    }

    /// Evidence is unreliable: sticky review, attribution removed, storage kept.
    pub fn invalidate(&mut self) {
        self.state.connection = Connection::NeedsReview;
        self.state.execution = Execution::Unconfirmed;
        self.state.outcome = Outcome::Unknown;
    }

    pub fn snapshot(&self) -> Snapshot {
        self.state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn review(o: &Observation) -> bool {
        let s = o.snapshot();
        s.connection == Connection::NeedsReview
            && s.execution == Execution::Unconfirmed
            && s.outcome == Outcome::Unknown
    }

    #[test]
    fn known_result_survives_disconnect() {
        let mut o = Observation::default();
        o.connected();
        o.completed(Outcome::Succeeded);
        o.disconnect();
        let s = o.snapshot();
        assert_eq!(s.connection, Connection::Disconnected);
        assert_eq!(
            (s.execution, s.outcome),
            (Execution::Ended, Outcome::Succeeded)
        );
    }

    #[test]
    fn disconnect_infers_nothing() {
        let mut o = Observation::default();
        o.connected();
        o.disconnect();
        let s = o.snapshot();
        assert_eq!(
            (s.execution, s.outcome),
            (Execution::Unconfirmed, Outcome::Unknown)
        );
    }

    #[test]
    fn unknown_completion_is_confirmed_termination() {
        let mut o = Observation::default();
        o.connected();
        o.completed(Outcome::Unknown);
        assert_eq!(o.snapshot().execution, Execution::Ended);
    }

    #[test]
    fn invalid_sequences_need_review() {
        let mut before_identity = Observation::default();
        before_identity.completed(Outcome::Succeeded);
        assert!(review(&before_identity));

        let mut after_loss = Observation::default();
        after_loss.connected();
        after_loss.disconnect();
        after_loss.completed(Outcome::Failed);
        assert!(review(&after_loss));

        let mut duplicate = Observation::default();
        duplicate.connected();
        duplicate.completed(Outcome::Succeeded);
        duplicate.completed(Outcome::Succeeded);
        assert!(review(&duplicate));

        let mut double_connect = Observation::default();
        double_connect.connected();
        double_connect.connected();
        assert!(review(&double_connect));

        let mut reconnect = Observation::default();
        reconnect.connected();
        reconnect.completed(Outcome::Cancelled);
        reconnect.disconnect();
        reconnect.connected();
        assert!(review(&reconnect));
    }

    #[test]
    fn review_and_storage_failure_are_sticky() {
        let mut o = Observation::default();
        o.storage_failed();
        o.connected();
        o.invalidate();
        o.connected();
        o.completed(Outcome::Succeeded);
        o.disconnect();
        assert!(review(&o));
        assert_eq!(o.snapshot().storage, Storage::Failed);
    }
}
