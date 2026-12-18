//! Pending OMP write approvals are private to a single live job and window.
use super::{Failure, Fault, Job, Lease, Phase, Reply, session_id, wire};
use crate::probe::local::history::Continuation;
use std::time::Instant;
use tokio::sync::oneshot;

pub(super) struct Resume {
    pub revision: u64,
    pub digest: [u8; 32],
    pub message: String,
    pub source: Box<Continuation>,
    pub lease: Lease,
}

pub(super) struct Pending {
    part: Option<wire::DraftPart>,
    call: String,
    phrase: String,
    expires: Instant,
    text: String,
    digest: [u8; 32],
    decision: oneshot::Sender<bool>,
}

impl Job {
    pub(super) fn stage_draft(
        &self,
        view: &super::View,
        window: u64,
        version: u64,
        paths: Vec<String>,
    ) -> Result<Reply, Fault> {
        if self.draft == 0 || paths.len() != self.draft as usize {
            return Err(Fault::Denied);
        }
        let project = view.project.as_ref().ok_or(Fault::Denied)?;
        let texts = {
            let mut state = self.confirmed_source(version, window, view.generation)?;
            // A consumed proposal must not be staged again under the same
            // session receipt, even if the first commit was inconclusive.
            if state.draft_staged {
                return Err(Fault::Denied);
            }
            if !state.reservation.resize(super::EDIT_WORK) {
                return Err(Fault::MemoryPressure);
            }
            if self.draft == 1 {
                Ok(vec![state.turn.text().to_owned()])
            } else {
                // Only the engine's bounded, verified array reaches here.
                // Neither its contents nor the model supply a project path.
                serde_json::from_str(state.turn.text()).map_err(|_| Fault::Protocol)
            }
        };
        // No job lock across file I/O or diff generation. Only the owner
        // dispatches staging and commit, and this turn is already final.
        let proposal = texts.and_then(|texts| project.stage_drafts(paths, texts));
        let mut state = self.lock();
        let mut proposal = proposal.inspect_err(|_| {
            state.reservation.resize(wire::MAX_TEXT as u64);
        })?;
        state.reservation.resize(super::EDIT_RETAINED);
        let preview = proposal.preview(self.session.clone());
        state.draft_staged = true;
        state.proposal = Some(proposal);
        drop(state);
        self.changes.changed();
        Ok(preview)
    }

    pub(in crate::probe::local) async fn ask_draft(
        &self,
        call: &str,
        text: &str,
        index: u32,
    ) -> Result<bool, Failure> {
        if wire::draft_name(self.draft, index).is_none()
            || !wire::valid_tool_call(call)
            || text.trim().is_empty()
            || text.contains('\0')
            || text.len() > wire::MAX_TEXT
        {
            return Err(Failure::Denied);
        }
        let (decision, reply) = oneshot::channel();
        let expires = Instant::now() + wire::APPROVAL_WINDOW;
        let pending = Box::new(Pending {
            part: (self.draft > 1).then_some(wire::DraftPart {
                index,
                count: self.draft,
            }),
            call: call.into(),
            phrase: format!(
                "WRITE-ONCE {}",
                &session_id().map_err(|_| Failure::Io)?[..8]
            ),
            expires,
            text: text.to_owned(),
            digest: wire::review_digest(text.as_bytes()),
            decision,
        });
        {
            let mut state = self.lock();
            if state.turn.phase() != Phase::Sending
                || state.write.is_some()
                || state.write_deadline.is_some()
            {
                return Err(Failure::Denied);
            }
            state.write_deadline = Some(expires);
            state.write = Some(pending);
        }
        self.changes.changed();
        match tokio::time::timeout_at(expires.into(), reply).await {
            Ok(Ok(allow)) => Ok(allow),
            Ok(Err(_)) => Err(Failure::Denied),
            Err(_) => Err(Failure::Deadline),
        }
    }

    pub(in crate::probe::local) fn send_write_approval(
        &self,
        hold: &super::super::transport::Hold,
        send: impl FnOnce() -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        // Stop and provider holds serialize with the actual pipe write,
        // not just the earlier UI decision. Neither lock spans an await.
        let mut state = self.lock();
        hold.while_open(|| {
            if state.turn.phase() != Phase::Sending
                || state.write.is_some()
                || state
                    .write_deadline
                    .take()
                    .is_none_or(|end| Instant::now() >= end)
            {
                return Err(Failure::Denied);
            }
            send()
        })?
    }

    pub(super) fn draft_status(&self) -> Result<Reply, Fault> {
        let state = self.lock();
        let pending = state
            .write
            .as_ref()
            .filter(|p| {
                state.turn.phase() == Phase::Sending
                    && Instant::now() < p.expires
                    && !p.decision.is_closed()
            })
            .ok_or(Fault::Busy)?;
        Ok(Reply::DraftApproval {
            session: self.session.clone(),
            part: pending.part,
            call: pending.call.clone(),
            phrase: pending.phrase.clone(),
            sha256: pending.digest,
            bytes: pending.text.len() as u64,
            text: pending.text.clone(),
        })
    }

    pub(super) fn decide_draft(
        &self,
        call: &str,
        digest: [u8; 32],
        input: &str,
        part: Option<wire::DraftPart>,
    ) -> Result<Reply, Fault> {
        let mut state = self.lock();
        // A delayed response to a prior call cannot consume a different
        // pending decision. The addressed call is spent even on bad input.
        if state
            .write
            .as_ref()
            .is_none_or(|pending| pending.call != call)
        {
            return Err(Fault::Denied);
        }
        let pending = state.write.take().ok_or(Fault::Denied)?;
        let allow = state.turn.phase() == Phase::Sending
            && pending.part == part
            && pending.digest == digest
            && pending.phrase == input
            && Instant::now() < pending.expires;
        pending.decision.send(allow).map_err(|_| Fault::Denied)?;
        if !allow {
            return Err(Fault::Denied);
        }
        Ok(Reply::Acknowledged {
            id: self.session.clone(),
        })
    }
}
