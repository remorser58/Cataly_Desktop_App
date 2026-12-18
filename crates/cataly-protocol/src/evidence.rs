//! Metadata from the same startup scan as `Recovery`, never a new file read.
use super::{
    Fault, MAX_REVIEW_FILES, MAX_TEXT, RecordKind, RecordState, RecoveryRecord, check_session,
};
use serde::{Deserialize, Serialize};

/// Session IDs may be shared by review and apply. Both keys must match.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordDetail {
    pub record: RecoveryRecord,
    pub evidence: RecordEvidence,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum RecordEvidence {
    Review {
        revision: u64,
        bundle: [u8; 32],
        target: [u8; 32],
        #[serde(deserialize_with = "Option::deserialize")]
        missing_from: Option<u64>,
    },
    Check {
        manifest: [u8; 32],
    },
    Apply {
        attempt: String,
        diff: [u8; 32],
        /// Positions in the reviewed diff, not paths or reusable permissions.
        indices: Vec<u32>,
        outcome: ApplyResult,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApplyStep {
    Applied,
    Failed,
    Unknown,
    NotApplied,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApplyResult {
    Pending,
    Rejected(Fault),
    /// A recorded end, not proof that every file was replaced.
    Finished(Vec<ApplyStep>),
}

impl ApplyResult {
    /// Validate the ordered, stop-at-first-problem writer contract before
    /// deriving the summary. Unknown effects can never count as success.
    pub fn state(&self, count: usize) -> Option<RecordState> {
        if !(1..=MAX_REVIEW_FILES).contains(&count) {
            return None;
        }
        let steps = match self {
            Self::Pending => return Some(RecordState::Pending),
            Self::Rejected(_) => return Some(RecordState::Rejected),
            Self::Finished(steps) if steps.len() == count => steps,
            _ => return None,
        };
        let mut state = RecordState::Applied;
        for step in steps {
            match (state, step) {
                (RecordState::Applied, ApplyStep::Applied) => {}
                (RecordState::Applied, ApplyStep::Failed) => state = RecordState::Failed,
                (RecordState::Applied, ApplyStep::Unknown) => state = RecordState::Unknown,
                (RecordState::Failed | RecordState::Unknown, ApplyStep::NotApplied) => {}
                _ => return None,
            }
        }
        Some(state)
    }
}

impl RecordDetail {
    pub(super) fn valid(&self, session: &str, kind: RecordKind) -> bool {
        let row = &self.record;
        if row.session != session
            || row.kind != kind
            || !row.valid()
            || row.state == RecordState::Busy
        {
            return false;
        }
        match (&self.evidence, kind) {
            (
                RecordEvidence::Review {
                    revision,
                    missing_from,
                    ..
                },
                RecordKind::Review,
            ) => {
                *revision != 0
                    && missing_from.is_none_or(|offset| {
                        offset <= MAX_TEXT as u64
                            && matches!(
                                row.state,
                                RecordState::StorageFailed
                                    | RecordState::CleanupFailed
                                    | RecordState::Unknown
                            )
                    })
            }
            (RecordEvidence::Check { .. }, RecordKind::Check) => true,
            (
                RecordEvidence::Apply {
                    attempt,
                    indices,
                    outcome,
                    ..
                },
                RecordKind::Apply,
            ) => {
                check_session(attempt)
                    && outcome.state(indices.len()) == Some(row.state)
                    && indices.last().is_some_and(|&i| i < MAX_REVIEW_FILES as u32)
                    && indices.windows(2).all(|pair| pair[0] < pair[1])
            }
            _ => false,
        }
    }
}
