//! A model approval cannot authorize a write. The decision below is bound
//! to one host connection, project generation, immutable diff and subset.
use super::super::apply_record::FORMAT;
use super::{
    Job, Offer, check::journal::Proof, checks::Checks, journal::Writer, review, session_id,
    storage, wire,
};
use cataly_protocol::{ApplyStatus, Fault, Reply};
use std::{os::unix::net::UnixStream, time::Instant};

// Once requested, a check is mandatory for this proposal. Losing its
// result is not a way to fall back to unchecked application.
pub(super) enum Requirement {
    Optional,
    Required,
    Offered(Box<Preflight>),
}

impl Requirement {
    fn offered(&self) -> Result<Option<&Preflight>, Fault> {
        match self {
            Self::Optional => Ok(None),
            Self::Required => Err(Fault::Denied),
            Self::Offered(check) => Ok(Some(check)),
        }
    }
}

pub(super) struct Preflight {
    pub session: String,
    pub manifest: [u8; 32],
    pub indices: Vec<u32>,
}

impl Preflight {
    fn verify(&self, job: &Job, checks: &Checks, indices: &[u32]) -> Result<(), Fault> {
        if self.indices != indices
            || !matches!(
                checks.confirmed(&self.session, job.window, job.project_generation),
                Ok((0, _))
            )
        {
            return Err(Fault::Denied);
        }
        Ok(())
    }
}

pub(super) struct Decision {
    offer: Offer,
    proof: Option<Box<Proof>>,
    digest: [u8; 32],
    indices: Vec<u32>,
}

struct ProposalCharge<'a>(&'a Job);

impl Drop for ProposalCharge<'_> {
    fn drop(&mut self) {
        self.0.lock().reservation.resize(wire::MAX_TEXT as u64);
    }
}

impl Decision {
    pub(super) fn expired(&self, now: Instant) -> bool {
        now >= self.offer.expires
    }

    pub(super) fn issue(
        job: &Job,
        checks: &Checks,
        writer: &Writer<'_>,
        digest: [u8; 32],
        indices: Vec<u32>,
    ) -> Result<(Self, Reply), Fault> {
        job.policy.verify()?;
        let state = job.lock();
        if state.storage_failed || !state.turn.success() {
            return Err(Fault::Denied);
        }
        let proof = if let Some(check) = state.preflight.offered()? {
            check.verify(job, checks, &indices)?;
            Some(Box::new(Proof::pin(
                writer,
                &check.session,
                check.manifest,
            )?))
        } else {
            None
        };
        state
            .proposal
            .as_ref()
            .ok_or(Fault::Denied)?
            .authorize(digest, &indices)?;
        let session = job.session.clone();
        let phrase = format!(
            "APPLY-ONCE {}",
            &session_id().map_err(|_| Fault::Unavailable)?[..8]
        );
        let reply = Reply::ApplyOffer {
            session: session.clone(),
            phrase: phrase.clone(),
            indices: indices.clone(),
            sha256: digest,
        };
        let offer = Offer {
            policy: job.policy.clone(),
            prompt: None,
            session,
            phrase,
            expires: Instant::now() + wire::APPROVAL_WINDOW,
        };
        Ok((
            Self {
                offer,
                proof,
                digest,
                indices,
            },
            reply,
        ))
    }

    pub(super) fn consume(
        self,
        job: &Job,
        input: &str,
        writer: &Writer<'_>,
        checks: &Checks,
        channel: &UnixStream,
    ) -> Result<Reply, Fault> {
        job.policy.verify()?;
        let session = &job.session;
        let expires = self.offer.expires;
        if self.offer.session != *session
            || input != self.offer.phrase
            || Instant::now() >= expires
            || !review::still_connected(channel)
        {
            return Err(Fault::Denied);
        }
        // Declare the charge first so early returns drop the payload before
        // returning its budget. Denied decisions leave both in the job.
        let (charge, proposal) = {
            let mut state = job.lock();
            if state.storage_failed {
                return Err(Fault::Storage);
            }
            match (state.preflight.offered()?, &self.proof) {
                (Some(check), Some(proof)) => {
                    check.verify(job, checks, &self.indices)?;
                    proof.verify()?;
                }
                (None, None) => {}
                _ => return Err(Fault::Denied),
            }
            state
                .proposal
                .as_ref()
                .ok_or(Fault::Denied)?
                .authorize(self.digest, &self.indices)?;
            writer.reserve(1)?;
            let proposal = state.proposal.take().ok_or(Fault::Denied)?;
            state.preflight = Requirement::Optional;
            (ProposalCharge(job), proposal)
        };
        job.changes.changed();
        let attempt = session_id().map_err(|_| Fault::Unavailable)?;
        let mut record =
            serde_json::to_vec(&(FORMAT, session, &attempt, self.digest, &self.indices))
                .map_err(|_| Fault::Storage)?;
        record.push(b'\n');
        let pending = storage::create(&writer.path().join(format!("{session}.apply")), &record)
            .map_err(|_| {
                job.lock().storage_failed = true;
                job.changes.changed();
                Fault::Storage
            })?;
        let result = proposal.commit(&self.indices, &attempt, || {
            Instant::now() < expires
                && review::still_connected(channel)
                && writer.verify().is_ok()
                && pending.check().is_ok()
                && self
                    .proof
                    .as_ref()
                    .is_none_or(|proof| proof.verify().is_ok())
                && job.policy.verify().is_ok()
        });
        drop(charge);
        // Only indices and outcomes are durable. Never journal code or paths.
        let statuses = result.as_ref().map(|files| {
            files
                .iter()
                .map(|file| match &file.status {
                    ApplyStatus::Applied => "applied",
                    ApplyStatus::NotApplied => "not-applied",
                    ApplyStatus::Failed(_) => "failed",
                    ApplyStatus::Uncertain { .. } => "unknown",
                })
                .collect::<Vec<_>>()
        });
        let storage_failed = serde_json::to_vec(&statuses)
            .map_err(std::io::Error::from)
            .and_then(|mut bytes| {
                bytes.push(b'\n');
                pending.finish(&bytes)
            })
            .is_err();
        if storage_failed {
            job.lock().storage_failed = true;
            job.changes.changed();
        }
        Ok(Reply::ApplyReport {
            session: session.clone(),
            files: result?,
            storage_failed,
        })
    }
}
