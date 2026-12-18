//! One-shot, consent-gated permission and evidence tracking for the single
//! `sleep 2` + `abort_bash` diagnostic pair of one isolated session.
//!
//! Pure state: no I/O, no allocation, no unsafe. The host reports events and
//! this type decides only whether the single send may start and whether the
//! reported evidence amounts to a verified cancellation. Process cleanup and
//! EOF are verified separately by the caller.

use std::time::Instant;

use crate::{Connection, Observation, Outcome, Snapshot, Storage};

const TOKEN_LEN: usize = 8;
const UUID_LEN: usize = 36;

/// Lifecycle of the single permission. `Started` and `Closed` are terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// No decision made yet.
    Pending,
    /// Consent given once and not yet consumed.
    Granted,
    /// Grant consumed by a successful `begin`; permanent.
    Started,
    /// Refused, expired, consumed without starting, or revoked; permanent.
    Closed,
}

/// Single-use cancellation permission plus the evidence reported for it.
///
/// Deliberately not `Clone`: the permission must exist exactly once.
pub struct CancelCheck {
    session: Option<[u8; UUID_LEN]>,
    token: Option<[u8; TOKEN_LEN]>,
    expires: Instant,
    phase: Phase,
    abort: Option<bool>,
    command_received: bool,
    observation: Observation,
}

impl CancelCheck {
    pub const CONFIRM_PREFIX: &str = "RUN-ONCE ";

    /// The caller must supply a fresh challenge independent of the session
    /// identifier. Only the identifier may appear in recovery evidence.
    pub fn new(session: &str, token: &str, expires: Instant) -> Self {
        Self {
            session: parse_session(session),
            token: <[u8; TOKEN_LEN]>::try_from(token.as_bytes())
                .ok()
                .filter(|s| s.iter().all(u8::is_ascii_hexdigit)),
            expires,
            phase: Phase::Pending,
            abort: None,
            command_received: false,
            observation: Observation::default(),
        }
    }

    /// Records the user's typed decision. Only the first call can allow, and
    /// only for the exact phrase `"RUN-ONCE "` + independent challenge before
    /// the deadline. Any other input, or any later call, is a final deny that
    /// also revokes an unconsumed grant.
    pub fn decide(&mut self, input: &str, now: Instant) -> bool {
        match self.phase {
            Phase::Pending => {
                let allowed = now < self.expires
                    && self.session.is_some()
                    && self.token.take().is_some_and(|token| {
                        input
                            .as_bytes()
                            .strip_prefix(Self::CONFIRM_PREFIX.as_bytes())
                            == Some(token.as_slice())
                    });
                self.phase = if allowed {
                    Phase::Granted
                } else {
                    Phase::Closed
                };
                allowed
            }
            Phase::Granted => {
                self.phase = Phase::Closed;
                false
            }
            Phase::Started | Phase::Closed => false,
        }
    }

    /// Consumes the grant before the first write. Succeeds only if the full
    /// session identity matches and the deadline has not passed. Whatever the
    /// result, the grant is gone, so this never succeeds twice.
    pub fn begin(&mut self, session: &str, now: Instant) -> bool {
        if self.phase != Phase::Granted {
            return false;
        }
        self.phase = Phase::Closed;
        let same = self
            .session
            .is_some_and(|s| s.as_slice() == session.as_bytes());
        if !same || now >= self.expires {
            return false;
        }
        self.phase = Phase::Started;
        self.observation.connected();
        true
    }

    /// True permanently once the send has started.
    pub fn started(&self) -> bool {
        self.phase == Phase::Started
    }

    /// Records the single `abort_bash` reply. Accepted once, after `begin`,
    /// while connected. Anything else marks the sequence invalid but leaves
    /// the command outcome untouched.
    pub fn abort_reply(&mut self, success: bool) -> bool {
        if !self.accepting() || self.abort.is_some() {
            self.revoke();
            self.abort = Some(false);
            return false;
        }
        self.abort = Some(success);
        true
    }

    /// Records the single command response. `None` is a response without
    /// definitive termination. Accepted once, after `begin`, while connected.
    /// Anything else marks the sequence invalid and removes attribution.
    pub fn command_reply(&mut self, result: Option<Outcome>) -> bool {
        if !self.accepting() || self.command_received {
            self.revoke();
            self.observation.invalidate();
            return false;
        }
        self.command_received = true;
        if let Some(outcome) = result {
            self.observation.completed(outcome);
        }
        true
    }

    /// Irrevocable connection loss. Revokes any unconsumed permission; keeps
    /// already confirmed evidence and never fabricates cancellation.
    pub fn disconnect(&mut self) {
        self.revoke();
        self.observation.disconnect();
    }

    /// Sticky storage failure. Revokes any unconsumed permission.
    pub fn storage_failed(&mut self) {
        self.observation.storage_failed();
        self.revoke();
    }

    pub fn snapshot(&self) -> Snapshot {
        self.observation.snapshot()
    }

    /// An acknowledgement alone is not a command outcome.
    pub fn abort_acknowledged(&self) -> bool {
        self.abort == Some(true)
    }

    /// True iff started, no invalid sequence, abort succeeded, command
    /// confirmed `Cancelled`, and no storage failure. Survives a clean
    /// disconnect. Process cleanup/EOF must be verified by the caller.
    pub fn verified(&self) -> bool {
        let s = self.observation.snapshot();
        self.abort_acknowledged() && s.outcome == Outcome::Cancelled && s.storage != Storage::Failed
    }

    fn accepting(&self) -> bool {
        self.observation.snapshot().connection == Connection::Connected
    }

    fn revoke(&mut self) {
        if matches!(self.phase, Phase::Pending | Phase::Granted) {
            self.phase = Phase::Closed;
        }
    }
}

fn parse_session(session: &str) -> Option<[u8; UUID_LEN]> {
    let bytes = <[u8; UUID_LEN]>::try_from(session.as_bytes()).ok()?;
    bytes
        .iter()
        .enumerate()
        .all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
        .then_some(bytes)
}

/// Accept only identifiers that can bind the single-use diagnostic.
pub fn valid_session(session: &str) -> bool {
    parse_session(session).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Execution;
    use std::time::Duration;

    const UUID: &str = "fedcba98-0000-4000-8000-000000000000";
    const OTHER: &str = "fedcba98-0000-4000-8000-000000000001";
    const TOKEN: &str = "1a2b3c4d";
    const PHRASE: &str = "RUN-ONCE 1a2b3c4d";

    fn fresh() -> (CancelCheck, Instant, Instant) {
        let now = Instant::now();
        let expires = now + Duration::from_secs(60);
        (CancelCheck::new(UUID, TOKEN, expires), now, expires)
    }

    fn running() -> (CancelCheck, Instant) {
        let (mut c, now, _) = fresh();
        assert!(c.decide(PHRASE, now));
        assert!(c.begin(UUID, now));
        (c, now)
    }

    #[test]
    fn refusal_is_final() {
        let wrong = [
            "",
            "cancel 1a2b3c4d",
            "RUN-ONCE fedcba98",
            "RUN-ONCE 1a2b3c4d\n",
            "RUN-ONCE 1a2b3c4d ",
            " RUN-ONCE 1a2b3c4d",
            "RUN-ONCE 1a2b3c4",
            "RUN-ONCE 1A2B3C4D",
            "RUN-ONCE",
        ];
        for input in wrong {
            let (mut c, now, _) = fresh();
            assert!(!c.decide(input, now));
            assert!(!c.decide(PHRASE, now));
            assert!(!c.begin(UUID, now));
            assert!(!c.started());
            assert!(!c.verified());
        }
    }

    #[test]
    fn deadline_is_inclusive_and_checked_at_begin() {
        let (mut c, _, expires) = fresh();
        assert!(!c.decide(PHRASE, expires));
        assert!(!c.begin(UUID, expires));

        let (mut c, now, expires) = fresh();
        assert!(c.decide(PHRASE, now));
        assert!(!c.begin(UUID, expires));
        assert!(!c.begin(UUID, now));
        assert!(!c.started());
    }

    #[test]
    fn identity_mismatch_consumes_grant() {
        for bad in [
            OTHER,
            "",
            "1a2b3c4d",
            "1a2b3c4d-0000-4000-8000-0000000000000",
        ] {
            let (mut c, now, _) = fresh();
            assert!(c.decide(PHRASE, now));
            assert!(!c.begin(bad, now));
            assert!(!c.begin(UUID, now));
            assert!(!c.started());
        }
    }

    #[test]
    fn second_decision_denies_and_revokes() {
        let (mut c, now, _) = fresh();
        assert!(c.decide(PHRASE, now));
        assert!(!c.decide(PHRASE, now));
        assert!(!c.begin(UUID, now));
        assert!(!c.started());
    }

    #[test]
    fn repeated_send_attempt_never_succeeds() {
        let (mut c, now) = running();
        assert!(!c.begin(UUID, now));
        assert!(!c.decide(PHRASE, now));
        assert!(!c.begin(UUID, now));
        assert!(c.started());
        assert!(c.abort_reply(true));
        assert!(c.command_reply(Some(Outcome::Cancelled)));
        assert!(c.verified());
    }

    #[test]
    fn malformed_sessions_never_grant() {
        let cases = [
            ("1a2b3c4d", PHRASE),
            ("1a2b3c4d-0000-4000-8000-0000000000000", PHRASE),
            ("1a2b-c4d-0000-4000-8000-000000000000", "RUN-ONCE 1a2b-c4d"),
            ("éééé-0000-4000-8000-000000000000", "RUN-ONCE éééé"),
            ("", "RUN-ONCE "),
        ];
        for (session, phrase) in cases {
            let now = Instant::now();
            let mut c = CancelCheck::new(session, TOKEN, now + Duration::from_secs(60));
            assert!(!c.decide(phrase, now));
            assert!(!c.begin(session, now));
            assert!(!c.started());
        }
    }

    #[test]
    fn loss_before_start_blocks_permission() {
        let (mut c, now, _) = fresh();
        c.disconnect();
        assert!(!c.decide(PHRASE, now));
        assert!(!c.started());

        let (mut c, now, _) = fresh();
        assert!(c.decide(PHRASE, now));
        c.disconnect();
        assert!(!c.begin(UUID, now));
        assert!(!c.started());
        assert_eq!(c.snapshot().outcome, Outcome::Unknown);
    }

    #[test]
    fn loss_after_start_never_fabricates_cancellation() {
        let (mut c, _) = running();
        c.disconnect();
        assert!(c.started());
        assert!(!c.abort_reply(true));
        assert!(!c.command_reply(Some(Outcome::Cancelled)));
        assert!(!c.verified());
        let s = c.snapshot();
        assert_eq!(s.outcome, Outcome::Unknown);
        assert_eq!(s.execution, Execution::Unconfirmed);
    }

    #[test]
    fn duplicate_abort_invalidates_but_keeps_outcome() {
        let (mut c, _) = running();
        assert!(c.abort_reply(true));
        assert!(c.command_reply(Some(Outcome::Cancelled)));
        assert!(!c.abort_reply(true));
        assert!(!c.verified());
        assert_eq!(c.snapshot().outcome, Outcome::Cancelled);
    }

    #[test]
    fn replies_before_begin_are_invalid_and_block_start() {
        let (mut c, now, _) = fresh();
        assert!(c.decide(PHRASE, now));
        assert!(!c.abort_reply(true));
        assert!(!c.begin(UUID, now));
        assert!(!c.started());

        let (mut c, now, _) = fresh();
        assert!(!c.command_reply(Some(Outcome::Cancelled)));
        assert!(!c.decide(PHRASE, now));
        assert!(!c.started());
    }

    #[test]
    fn storage_failure_is_sticky_and_blocks() {
        let (mut c, now, _) = fresh();
        assert!(c.decide(PHRASE, now));
        c.storage_failed();
        assert!(!c.begin(UUID, now));
        assert_eq!(c.snapshot().storage, Storage::Failed);

        let (mut c, _) = running();
        assert!(c.abort_reply(true));
        assert!(c.command_reply(Some(Outcome::Cancelled)));
        c.storage_failed();
        assert!(!c.verified());
        assert!(c.started());
    }
}
