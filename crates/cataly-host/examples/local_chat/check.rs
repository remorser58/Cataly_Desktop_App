use super::{Client, Decision, copy_turn, unexpected};
use cataly_protocol::{
    CheckPhase, CheckSuggestion, MAX_CHECK_MANIFEST, Reply, Request, read_session_change,
};
use std::{
    io::{self, Write},
    path::Path,
};

impl Client {
    pub(super) fn check(&mut self, tool: &str) -> io::Result<Decision> {
        if !Path::new(tool).is_absolute() || tool.chars().any(char::is_control) {
            writeln!(self.out, "Use :check /absolute/path/to/trusted/tool")?;
            return Ok(Decision::Declined);
        }
        let Some(parent) = &self.previous else {
            writeln!(
                self.out,
                "A confirmed parent answer is required for :check."
            )?;
            return Ok(Decision::Declined);
        };
        // Pull only on explicit request. The host independently binds these operands
        // to the same confirmed version, and snapshots the files for review.
        let text = if parent.bytes <= MAX_CHECK_MANIFEST as u64 {
            Some(copy_turn(&mut self.host, parent)?)
        } else {
            None
        };
        let Some(CheckSuggestion { paths, args }) =
            text.as_deref().and_then(CheckSuggestion::parse)
        else {
            writeln!(
                self.out,
                "The last parent answer is not a check-copy JSON suggestion."
            )?;
            return Ok(Decision::Declined);
        };
        let request = Request::OfferSuggestedCheck {
            session: parent.session.clone(),
            version: parent.version,
            tool: tool.into(),
            paths,
            args,
        };
        self.forget_check()?;
        let offer = self.host.call(request)?;
        let Reply::CheckOffer {
            session,
            phrase,
            sha256,
            manifest,
        } = offer
        else {
            return Err(unexpected(offer));
        };
        writeln!(
            self.out,
            "Local check only; review the executable, arguments, copied files and record. No output goes to the model."
        )?;
        writeln!(self.out, "Check manifest: {manifest:?}")?;
        let decision = self.decide(&phrase, "run", |input| Request::DecideCheck {
            session: session.clone(),
            input,
            sha256,
        })?;
        if decision == Decision::Approved {
            self.show_check(session)?;
            writeln!(
                self.out,
                "Use :explain <instruction> to preview sending this result separately."
            )?;
        }
        Ok(decision)
    }

    pub(super) fn show_check(&mut self, session: String) -> io::Result<i32> {
        // Retain the result through any subsequent apply decision. Parent
        // cleanup releases the check first, including on display failures.
        let session = self.check.insert(session);
        let info = loop {
            let reply = self.host.call(Request::WatchCheck {
                session: session.clone(),
            })?;
            let Reply::CheckStatus(info) = reply else {
                return Err(unexpected(reply));
            };
            if info.phase == CheckPhase::Finished {
                break info;
            }
            read_session_change(&mut self.hints)?;
        };
        let Some(exit) = info.exit.filter(|_| !info.storage_failed) else {
            return Err(io::Error::other(format!(
                "Check started={} exit={:?} cause={:?} storage_failed={}; not retrying",
                info.started, info.exit, info.cause, info.storage_failed
            )));
        };
        writeln!(self.out, "Check exit: {exit}, {} output bytes.", info.bytes)?;
        let mut offset = 0;
        while offset < info.bytes {
            let page = self.host.call(Request::ReadCheck {
                session: session.clone(),
                offset,
            })?;
            match page {
                Reply::Preview { text, total, .. } if total == info.bytes => {
                    writeln!(self.out, "Check output at {offset}: {text:?}")?;
                    offset += text.len() as u64;
                }
                other => return Err(unexpected(other)),
            }
        }
        Ok(exit)
    }

    pub(super) fn forget_check(&mut self) -> io::Result<()> {
        let Some(session) = self.check.take() else {
            return Ok(());
        };
        match self.host.call(Request::ForgetCheck { session })? {
            Reply::Acknowledged { .. } => Ok(()),
            reply => Err(unexpected(reply)),
        }
    }
}
