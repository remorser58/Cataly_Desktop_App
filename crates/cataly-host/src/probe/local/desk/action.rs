//! Model output is data, never an executable choice or a grant.
use super::{Bundle, Fault, Job, Lease, MutexGuard, State, View, apply, check, wire};
use std::{path::Path, sync::Arc};

pub(super) struct Prepared {
    pub bundle: Bundle,
    pub origin: Origin,
}

pub(super) struct Origin {
    pub source: wire::ContextSource,
    pub lease: Lease,
}

pub(super) struct PendingCheck {
    pub offer: check::Offer,
    pub lease: Lease,
    pub parent: Option<(String, u64)>,
}

impl PendingCheck {
    pub(super) fn prepare<'a>(
        request: wire::Request,
        view: &View,
        window: u64,
        records: &Path,
        lease: Lease,
        find: impl FnOnce(&str) -> Result<&'a Arc<Job>, Fault>,
    ) -> Result<(Self, wire::Reply), Fault> {
        use wire::Request::*;
        let project = view.project.as_ref().ok_or(Fault::Denied)?;
        let mut parent = None;
        let mut preflight = None;
        let (tool, inputs, args) = match request {
            OfferCheck { tool, paths, args } => (tool, check::Inputs::Files(paths), args),
            OfferSuggestedCheck {
                session,
                version,
                tool,
                paths,
                args,
            } => {
                let state = find(&session)?.confirmed_source(version, window, view.generation)?;
                check_suggestion(state.turn.text(), &paths, &args)?;
                parent = Some((session, version));
                (tool, check::Inputs::Files(paths), args)
            }
            OfferEditCheck {
                session,
                sha256,
                indices,
                paths,
                tool,
                args,
            } => {
                let job = find(&session)?;
                let state = job.source(window, view.generation)?;
                let selection = state
                    .proposal
                    .as_ref()
                    .ok_or(Fault::Denied)?
                    .check_selection(sha256, &indices, &paths)?;
                parent = Some((session.clone(), state.turn.version()));
                preflight = Some((job, indices.clone()));
                (
                    tool,
                    check::Inputs::Edits {
                        selection,
                        session,
                        sha256,
                        indices,
                    },
                    args,
                )
            }
            _ => return Err(Fault::Unsupported),
        };
        let (offer, reply) = check::Offer::prepare(project, tool.into(), inputs, args, records)?;
        if let Some((job, indices)) = preflight {
            let wire::Reply::CheckOffer {
                session, sha256, ..
            } = &reply
            else {
                return Err(Fault::Protocol);
            };
            // Bind the requirement to this offer, never a previous result.
            job.lock().preflight = apply::Requirement::Offered(Box::new(apply::Preflight {
                session: session.clone(),
                manifest: *sha256,
                indices,
            }));
        }
        Ok((
            Self {
                offer,
                lease,
                parent,
            },
            reply,
        ))
    }
}

impl Job {
    pub(super) fn confirmed_source(
        &self,
        version: u64,
        window: u64,
        generation: u64,
    ) -> Result<MutexGuard<'_, State>, Fault> {
        let state = self.source(window, generation)?;
        if state.turn.version() != version {
            return Err(Fault::Changed);
        }
        Ok(state)
    }

    fn source(&self, window: u64, generation: u64) -> Result<MutexGuard<'_, State>, Fault> {
        if self.delegated || self.window != window || self.project_generation != generation {
            return Err(Fault::Denied);
        }
        self.policy.verify()?;
        let state = self.lock();
        if !state.turn.success() || state.storage_failed {
            return Err(Fault::Denied);
        }
        Ok(state)
    }
}

// The application selects the trusted executable separately. Only a complete,
// unambiguous proposal can be bound to the same paths and positional arguments.
pub(super) fn check_suggestion(text: &str, paths: &[String], args: &[String]) -> Result<(), Fault> {
    let suggestion = wire::CheckSuggestion::parse(text).ok_or(Fault::Denied)?;
    if suggestion.paths != paths || suggestion.args != args {
        return Err(Fault::Denied);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_cannot_choose_a_binary_or_change_operands() {
        let inputs = ["한글.rs".to_owned()];
        let check = |s| check_suggestion(s, &inputs, &inputs);
        assert_eq!(
            check(r#"{"action":"check-copy","paths":["한글.rs"],"args":["한글.rs"]}"#),
            Ok(())
        );
        for invalid in [
            r#"{"action":"check-copy","tool":"/bin/sh","paths":["한글.rs"],"args":["한글.rs"]}"#,
            r#"{"action":"check-copy","paths":["한글.rs"],"args":["--other"]}"#,
            r#"{"action":"check-copy","paths":["other"],"args":["한글.rs"]}"#,
            r#"{"action":"check-copy","paths":[],"paths":["한글.rs"],"args":["한글.rs"]}"#,
            r#"["check-copy",["한글.rs"],["한글.rs"]]"#,
        ] {
            assert_eq!(check(invalid), Err(Fault::Denied));
        }
    }
}
