use super::{Client, unexpected};
use cataly_protocol::{
    ApplyStatus, DraftPart, Fault, MAX_DRAFT_FILES, MAX_TEXT, Reply, Request, draft_name,
    read_session_change, review_digest, valid_entry_id,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::{
    io::{self, Read, Write},
    time::Instant,
};

struct Prompt {
    call: String,
    phrase: String,
    sha256: [u8; 32],
    part: Option<DraftPart>,
    expires: Instant,
}

pub(super) struct Draft<'a> {
    targets: &'a [&'a str],
    approved: [Option<[u8; 32]>; MAX_DRAFT_FILES as usize],
    prompt: Option<Prompt>,
    denied: bool,
}

impl<'a> Draft<'a> {
    pub(super) fn new(targets: &'a [&'a str]) -> Self {
        Self {
            targets,
            approved: [None; MAX_DRAFT_FILES as usize],
            prompt: None,
            denied: false,
        }
    }

    fn count(&self) -> usize {
        // Plain --draft has one scratch file and no project target.
        self.targets.len().max(1)
    }

    fn scratch(&self, part: Option<DraftPart>) -> io::Result<(&'static str, Option<&str>)> {
        let count = self.count() as u32;
        let index = match part {
            None if count == 1 => 0,
            Some(part) if count > 1 && part.count == count => part.index,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        let name = draft_name(count, index).ok_or(io::ErrorKind::InvalidData)?;
        if self.approved[index as usize].is_some() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((name, self.targets.get(index as usize).copied()))
    }

    fn record(&mut self, part: Option<DraftPart>, sha256: [u8; 32]) {
        let index = part.map_or(0, |p| p.index as usize);
        self.approved[index] = Some(sha256);
    }

    pub(super) fn interrupted(&self) -> bool {
        self.denied || self.prompt.is_some()
    }

    pub(super) fn verified_label(&self, answer: &str) -> io::Result<&'static str> {
        if self.interrupted() || answer.len() > MAX_TEXT {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if self.count() == 1 {
            return (self.approved[0] == Some(review_digest(answer.as_bytes())))
                .then_some("Verified scratch draft.txt")
                .ok_or(io::ErrorKind::InvalidData.into());
        }
        let texts: Vec<String> = serde_json::from_str(answer)?;
        if texts.len() != self.count()
            || texts
                .iter()
                .enumerate()
                .any(|(i, text)| self.approved[i] != Some(review_digest(text.as_bytes())))
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok("Verified scratch draft set")
    }
}

fn select_indices(line: &str, count: usize) -> io::Result<Vec<u32>> {
    let mut indices = Vec::with_capacity(count);
    let mut previous = 0;
    for item in line.split(',') {
        let number = item
            .parse::<u32>()
            .ok()
            .filter(|&n| !item.starts_with(['+', '0']) && n > previous && n as usize <= count)
            .ok_or_else(|| io::Error::other("Invalid selection. No files applied."))?;
        indices.push(number - 1);
        previous = number;
    }
    Ok(indices)
}

impl Client {
    // Called only after arming WatchTurns. Consume a wake or decide once,
    // then let the caller take a fresh snapshot even after a denial.
    pub(super) fn draft_step(&mut self, session: &str, state: &mut Draft<'_>) -> io::Result<()> {
        if state.denied || state.approved[..state.count()].iter().all(Option::is_some) {
            return read_session_change(&mut self.hints);
        }
        if state.prompt.is_none() {
            match self.host.call(Request::DraftStatus {
                session: session.into(),
            })? {
                Reply::DraftApproval {
                    call,
                    phrase,
                    sha256,
                    bytes,
                    text,
                    part,
                    ..
                } => {
                    let expires = Instant::now() + cataly_protocol::APPROVAL_WINDOW;
                    let (name, target) = state.scratch(part)?;
                    writeln!(
                        self.out,
                        "Temporary scratch target: {name} ({bytes} bytes). Untrusted content: {text:?}"
                    )?;
                    if let Some(target) = target {
                        writeln!(
                            self.out,
                            "Local replacement target: {target:?} (not written now)."
                        )?;
                    }
                    writeln!(
                        self.out,
                        "Type {phrase} to write once within 30 seconds, or Enter to decline. No further POST."
                    )?;
                    write!(self.out, "> ")?;
                    self.out.flush()?;
                    state.prompt = Some(Prompt {
                        call,
                        phrase,
                        sha256,
                        part,
                        expires,
                    });
                }
                Reply::Error(Fault::Busy) => return read_session_change(&mut self.hints),
                Reply::Error(Fault::Denied | Fault::Changed | Fault::UnknownSession) => {
                    state.denied = true;
                    return Ok(());
                }
                reply => return Err(unexpected(reply)),
            }
        }
        let prompt = state.prompt.take().ok_or(io::ErrorKind::InvalidData)?;
        let Some(approved) = self.confirm_write(&prompt.phrase, prompt.expires, true)? else {
            state.prompt = Some(prompt);
            return read_session_change(&mut self.hints);
        };
        let input = if approved {
            prompt.phrase
        } else {
            String::new()
        };
        let request = match prompt.part {
            None => Request::DecideDraft {
                session: session.into(),
                call: prompt.call,
                sha256: prompt.sha256,
                input,
            },
            Some(part) => Request::DecideDraftPart {
                session: session.into(),
                call: prompt.call,
                sha256: prompt.sha256,
                input,
                part,
            },
        };
        match self.host.call(request)? {
            Reply::Acknowledged { id } if approved && id == session => {
                state.record(prompt.part, prompt.sha256);
            }
            Reply::Error(Fault::Denied | Fault::Changed | Fault::UnknownSession) => {
                state.denied = true;
            }
            reply => return Err(unexpected(reply)),
        }
        // Do not sleep here: the next part can already be pending when we re-arm.
        Ok(())
    }

    // A turn hint interrupts scratch approval (None). Verification and apply
    // follow a finished turn; pending hints must not dismiss either prompt.
    fn confirm_write(
        &self,
        phrase: &str,
        expires: Instant,
        watch_turn: bool,
    ) -> io::Result<Option<bool>> {
        let stdin = io::stdin();
        let mut fds = [
            PollFd::new(&stdin, PollFlags::IN),
            PollFd::new(&self.hints, PollFlags::IN),
        ];
        let left = expires.saturating_duration_since(Instant::now());
        let timeout = Timespec {
            tv_sec: left.as_secs() as _,
            tv_nsec: left.subsec_nanos() as _,
        };
        let count = if watch_turn { 2 } else { 1 };
        let ready = poll(&mut fds[..count], Some(&timeout))?;
        if watch_turn && !fds[1].revents().is_empty() {
            return Ok(None);
        }
        if ready == 0 || fds[0].revents() != PollFlags::IN {
            return Ok(Some(false));
        }
        // On a canonical tty Ctrl+D can release a partial line. A second
        // blocking read would outlive the deadline; require one complete line.
        let mut line = [0; 64];
        let n = stdin.lock().read(&mut line)?;
        Ok(Some(
            line[..n].strip_suffix(b"\n") == Some(phrase.as_bytes()) && Instant::now() < expires,
        ))
    }

    fn verify_edit(
        &mut self,
        session: &str,
        sha256: [u8; 32],
        indices: &[u32],
        paths: &[String],
        tool: &str,
    ) -> io::Result<bool> {
        let selected: Vec<_> = indices.iter().map(|&i| paths[i as usize].clone()).collect();
        let args = selected.iter().map(|path| format!("./{path}")).collect();
        writeln!(
            self.out,
            "Local check: {tool:?} on isolated copies of proposed replacements {selected:?}. No output goes to the model."
        )?;
        let expires = Instant::now() + cataly_protocol::APPROVAL_WINDOW;
        let offer = self.host.call(Request::OfferEditCheck {
            session: session.into(),
            sha256,
            indices: indices.to_vec(),
            paths: selected,
            tool: tool.into(),
            args,
        })?;
        // Connection binds the manifest to the canonical tool, exact arguments,
        // ordered paths, parent preview and subset before we display it.
        let Reply::CheckOffer {
            session,
            phrase,
            sha256,
            manifest,
        } = offer
        else {
            return Err(unexpected(offer));
        };
        writeln!(self.out, "Check manifest: {manifest:?}")?;
        writeln!(
            self.out,
            "Type {phrase} to run once within 30 seconds, or Enter to decline."
        )?;
        write!(self.out, "> ")?;
        self.out.flush()?;
        let approved = self.confirm_write(&phrase, expires, false)? == Some(true);
        match self.host.call(Request::DecideCheck {
            session: session.clone(),
            input: if approved { phrase } else { String::new() },
            sha256,
        })? {
            Reply::CheckStatus(_) if approved => {
                if self.show_check(session)? != 0 {
                    return Err(io::Error::other("Check failed. No files applied."));
                }
                Ok(true)
            }
            Reply::Error(Fault::Denied) => Ok(false),
            reply => Err(unexpected(reply)),
        }
    }

    pub(super) fn apply_draft(
        &mut self,
        project: &str,
        targets: &[&str],
        verify_with: Option<&str>,
    ) -> io::Result<()> {
        // Only a successfully displayed, digest-verified scratch turn is retained.
        let turn = self.previous.as_ref().ok_or(io::ErrorKind::InvalidData)?;
        let preview = self.host.call(match targets {
            [path] => Request::StageDraft {
                session: turn.session.clone(),
                version: turn.version,
                path: (*path).into(),
            },
            _ => Request::StageDraftSet {
                session: turn.session.clone(),
                version: turn.version,
                paths: targets.iter().map(|&path| path.into()).collect(),
            },
        })?;
        let Reply::EditPreview {
            session,
            root,
            paths,
            sha256,
            text,
            ..
        } = preview
        else {
            return Err(unexpected(preview));
        };
        // Connection verifies the full preview body against sha256 before
        // returning it, and binds the offer to that digest, session and subset.
        if session != turn.session || root != project || paths != targets {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if let [path] = targets {
            writeln!(
                self.out,
                "Whole-file replacement: {path:?} in {root:?}. Full diff (untrusted, escaped lines):"
            )?;
        } else {
            writeln!(self.out, "Whole-file replacements in {root:?}:")?;
            for (i, path) in paths.iter().enumerate() {
                writeln!(self.out, "{}: {path:?}", i + 1)?;
            }
            writeln!(self.out, "Full diff (untrusted, escaped lines):")?;
        }
        for line in text.split_terminator('\n') {
            writeln!(self.out, "{line:?}")?;
        }
        self.out.flush()?;
        let indices = if paths.len() == 1 {
            vec![0]
        } else {
            let selection = self
                .prompt("Select files (1-based, comma-separated, increasing; Enter to cancel): ")?;
            let Some(line) = selection.filter(|line| !line.is_empty()) else {
                return writeln!(self.out, "Apply cancelled. No files applied.");
            };
            select_indices(&line, paths.len())?
        };
        if let Some(tool) = verify_with
            && !self.verify_edit(&session, sha256, &indices, &paths, tool)?
        {
            return writeln!(self.out, "Check denied or expired. No files applied.");
        }
        let expires = Instant::now() + cataly_protocol::APPROVAL_WINDOW;
        let offer = self.host.call(Request::OfferApply {
            session: session.clone(),
            sha256,
            indices,
        })?;
        let Reply::ApplyOffer {
            phrase, indices, ..
        } = offer
        else {
            return Err(unexpected(offer));
        };
        if !phrase
            .strip_prefix("APPLY-ONCE ")
            .is_some_and(valid_entry_id)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        write!(self.out, "Type {phrase} to replace ")?;
        for (position, &index) in indices.iter().enumerate() {
            if position != 0 {
                write!(self.out, ", ")?;
            }
            write!(self.out, "{:?}", paths[index as usize])?;
        }
        writeln!(
            self.out,
            " in {root:?} once within 30 seconds, or Enter to decline."
        )?;
        write!(self.out, "> ")?;
        self.out.flush()?;
        let approved = self.confirm_write(&phrase, expires, false)? == Some(true);
        let reply = self.host.call(Request::DecideApply {
            session,
            input: if approved { phrase } else { String::new() },
        });
        match reply {
            Ok(Reply::Error(Fault::Denied)) => {
                writeln!(self.out, "Apply denied or expired; not retrying.")
            }
            Ok(Reply::ApplyReport {
                files,
                storage_failed,
                ..
            }) if approved
                && files
                    .iter()
                    .map(|file| &file.path)
                    .eq(indices.iter().map(|&index| &paths[index as usize])) =>
            {
                for file in &files {
                    writeln!(
                        self.out,
                        "Apply {:?}: {:?}; storage_failed={storage_failed}",
                        file.path, file.status
                    )?;
                }
                if storage_failed || files.iter().any(|file| file.status != ApplyStatus::Applied) {
                    return Err(io::Error::other(
                        "Check the selected files and apply record; not retrying.",
                    ));
                }
                Ok(())
            }
            Ok(Reply::Error(fault)) => Err(unexpected(Reply::Error(fault))),
            Ok(_) => Err(io::Error::other(
                "Apply outcome uncertain: mismatched report. Check the selected files; not retrying.",
            )),
            Err(error) if approved => Err(io::Error::other(format!(
                "Apply outcome uncertain: {error}. Check the selected files; not retrying."
            ))),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approvals_follow_scratch_indices_not_arrival_order() {
        let mut state = Draft::new(&["one", "two"]);
        let part = |index| Some(DraftPart { index, count: 2 });
        assert!(state.scratch(None).is_err());
        assert!(
            state
                .scratch(Some(DraftPart { index: 0, count: 3 }))
                .is_err()
        );
        assert!(state.scratch(part(2)).is_err());
        assert_eq!(
            state.scratch(part(1)).unwrap(),
            ("draft-2.txt", Some("two"))
        );
        state.record(part(1), review_digest(b"second\n"));
        assert!(state.scratch(part(1)).is_err());
        let answer = r#"["first","second\n"]"#;
        assert!(state.verified_label(answer).is_err());
        state.record(part(0), review_digest(b"first"));
        assert!(state.verified_label(answer).is_ok());
        for invalid in [
            r#"["second\n","first"]"#,
            r#"["first","second"]"#,
            r#"["first"]"#,
            r#"["first","second\n","extra"]"#,
        ] {
            assert!(state.verified_label(invalid).is_err());
        }
    }

    #[test]
    fn selection_is_an_explicit_increasing_subset() {
        assert_eq!(select_indices("1,3,4", 4).unwrap(), [0, 2, 3]);
        for invalid in ["", "0", "5", "1,1", "3,2", "1,", ",2", "1,,2", "+1", "01"] {
            assert!(select_indices(invalid, 4).is_err());
        }
    }
}
