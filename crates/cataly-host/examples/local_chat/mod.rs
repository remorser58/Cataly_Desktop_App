mod check;
mod draft;

use cataly_protocol::{
    Connection, ContextSource, Fault, Reply, Request, TextQuery, TextSource, TurnInfo, TurnOutcome,
    TurnPhase, draft_set_prompt, read_session_change,
};
use draft::Draft;
use std::{
    io::{self, BufRead, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
};

#[derive(Clone, Copy)]
pub(super) enum Mode<'a> {
    Chat,
    Draft {
        replace: Option<(&'a str, &'a [&'a str])>,
        verify_with: Option<&'a str>,
    },
    Save {
        records: &'a Path,
        resume: Option<&'a str>,
    },
}

struct Client {
    host: Connection,
    hints: UnixStream,
    out: io::StdoutLock<'static>,
    conversation: Option<String>,
    previous: Option<TurnInfo>,
    check: Option<String>,
}

#[derive(PartialEq)]
enum Decision {
    Approved,
    Declined,
    End,
}

pub(super) fn run(
    host: Connection,
    hints: UnixStream,
    project: Option<&str>,
    branch: Option<(&str, &str)>,
    mode: Mode<'_>,
) -> io::Result<()> {
    let mut client = Client {
        host,
        hints,
        out: io::stdout().lock(),
        conversation: None,
        previous: None,
        check: None,
    };
    let chat = client.chat(project, branch, mode);
    if chat.is_err()
        && let Ok(Reply::ProviderStatus {
            hold: Some(hold), ..
        }) = client.host.call(Request::ProviderStatus)
    {
        let _ = writeln!(
            client.out,
            "Provider hold: {hold:?}. Stopping; not retrying."
        );
    }
    // Attempt each release even if a prior operation failed; never retry a decision.
    let released = client.replace_parent(None);
    let closed = client.conversation.take().map(|id| client.end(id));
    chat?;
    released?;
    closed.transpose()?;
    client.out.flush()
}

fn unexpected(reply: Reply) -> io::Error {
    match reply {
        Reply::Error(fault) => io::Error::other(format!("local chat: {fault:?}")),
        _ => io::ErrorKind::InvalidData.into(),
    }
}

impl Client {
    fn prompt(&mut self, label: &str) -> io::Result<Option<String>> {
        write!(self.out, "{label}")?;
        self.out.flush()?;
        let mut line = String::new();
        if io::stdin().lock().take(4097).read_line(&mut line)? == 0 {
            return Ok(None);
        }
        if line.pop() != Some('\n') {
            return Err(io::Error::other("expected one line of at most 4096 bytes"));
        }
        Ok(Some(line))
    }

    fn decide(
        &mut self,
        phrase: &str,
        verb: &str,
        request: impl FnOnce(String) -> Request,
    ) -> io::Result<Decision> {
        // Connection validates the operation-specific prefix and hex nonce before display.
        writeln!(
            self.out,
            "Type {phrase} to {verb} once, or Enter to decline."
        )?;
        let decision = self.prompt("> ")?;
        let eof = decision.is_none();
        let input = decision.filter(|s| s == phrase).unwrap_or_default();
        let approved = !input.is_empty();
        match self.host.call(request(input))? {
            Reply::Turn(_) | Reply::CheckStatus(_) if approved => Ok(Decision::Approved),
            Reply::Error(Fault::Denied) if !approved && eof => Ok(Decision::End),
            Reply::Error(Fault::Denied) if !approved => Ok(Decision::Declined),
            reply => Err(unexpected(reply)),
        }
    }

    fn branch(&mut self, path: &str, leaf: &str) -> io::Result<[u8; 32]> {
        let reply = self.host.call(Request::OpenTranscript {
            path: path.into(),
            leaf: Some(leaf.into()),
        })?;
        let Reply::Transcript {
            document,
            session,
            digest,
            ..
        } = reply
        else {
            return Err(unexpected(reply));
        };
        match self.host.call(Request::CloseTranscript { document })? {
            Reply::Released => {}
            reply => return Err(unexpected(reply)),
        }
        writeln!(
            self.out,
            "Selected branch: {path:?}, session {session:?}, leaf {leaf:?}."
        )?;
        Ok(digest)
    }

    fn open_project(&mut self, path: &str) -> io::Result<String> {
        match self.host.call(Request::Open { path: path.into() })? {
            Reply::Listing { root, .. } => Ok(root),
            reply => Err(unexpected(reply)),
        }
    }

    fn chat(
        &mut self,
        project: Option<&str>,
        branch: Option<(&str, &str)>,
        mode: Mode<'_>,
    ) -> io::Result<()> {
        if let Some(path) = project {
            let root = self.open_project(path)?;
            writeln!(self.out, "Local check project: {root:?}")?;
            writeln!(
                self.out,
                "For a check-copy suggestion: :check /abs/tool, then :explain <instruction>."
            )?;
        }
        let replacement = if let Mode::Draft {
            replace: Some((project, paths)),
            verify_with,
        } = mode
        {
            let root = self.open_project(project)?;
            if let [path] = paths {
                writeln!(
                    self.out,
                    "Local replacement target: {path:?} in {root:?}. Only your question goes to the model. Replacing the whole file requires a separate approval after diff review."
                )?;
            } else {
                writeln!(
                    self.out,
                    "Local replacement targets in {root:?}, in scratch order: {paths:?}. Project paths and contents stay local. Select files and approve separately after diff review."
                )?;
            }
            if let Some(tool) = verify_with {
                writeln!(
                    self.out,
                    "Before apply, separately approve {tool:?} on isolated copies of the selected replacements. Only a successful recorded check allows apply."
                )?;
            }
            Some((root, paths, verify_with))
        } else {
            None
        };
        let branch = match branch {
            Some((path, leaf)) => Some((path, leaf, self.branch(path, leaf)?)),
            None => None,
        };
        if matches!(mode, Mode::Chat) {
            writeln!(
                self.out,
                "After an answer: :delegate <instruction> for a separate one-shot response."
            )?;
        }
        // Turns and checks share one edge-triggered hint stream. Each watch re-arms it.
        match self.host.call(Request::WatchTurns)? {
            Reply::Turns(turns) if turns.is_empty() => {}
            reply => return Err(unexpected(reply)),
        }
        while let Some(message) = self.prompt("Question (Enter to end): ")? {
            let line = message.trim_start();
            if line.is_empty() {
                break;
            }
            let (source, instruction) = if line.starts_with(':') {
                let (command, arg) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
                let arg = arg.trim_start();
                let source = match (command, &self.previous, &self.check) {
                    (":check", _, _) if project.is_some() => {
                        if self.check(arg)? == Decision::End {
                            break;
                        }
                        continue;
                    }
                    (":delegate", Some(turn), _) => ContextSource::Delegate {
                        session: turn.session.clone(),
                        version: turn.version,
                    },
                    (":explain", _, Some(session)) => ContextSource::Check {
                        session: session.clone(),
                    },
                    _ => {
                        writeln!(
                            self.out,
                            "Unavailable command. :delegate needs an answer; :check also needs --project; :explain needs a completed check."
                        )?;
                        continue;
                    }
                };
                (Some(source), arg.to_owned())
            } else {
                let source =
                    branch
                        .filter(|_| self.previous.is_none())
                        .map(|(path, leaf, digest)| ContextSource::Branch {
                            path: path.into(),
                            leaf: leaf.into(),
                            digest,
                        });
                (source, message)
            };
            let plain = instruction.trim_start();
            if plain.is_empty() || plain.starts_with(['/', '!']) || instruction.contains('\0') {
                writeln!(self.out, "A plain question or instruction is required.")?;
                continue;
            }
            let decision = self.turn(source, instruction, mode)?;
            if decision == Decision::Approved
                && let Some((root, paths, verify_with)) = &replacement
            {
                self.apply_draft(root, paths, *verify_with)?;
            }
            if decision == Decision::End || !matches!(mode, Mode::Chat) {
                break;
            }
        }
        Ok(())
    }

    fn turn(
        &mut self,
        source: Option<ContextSource>,
        instruction: String,
        mode: Mode<'_>,
    ) -> io::Result<Decision> {
        let label = match &source {
            Some(ContextSource::Delegate { .. }) => Some("Delegated answer"),
            Some(ContextSource::Check { .. }) => Some("Check explanation"),
            _ => None,
        };
        let context = source.is_some();
        let targets = match mode {
            Mode::Draft { replace, .. } => Some(replace.map_or(&[][..], |(_, paths)| paths)),
            _ => None,
        };
        let request = if let Some(source) = source {
            let bundle = self.host.call(Request::PrepareContext {
                source,
                instruction,
            })?;
            let (revision, sha256, text) = match bundle {
                Reply::ReviewBundle {
                    revision,
                    sha256,
                    text,
                    ..
                } => (revision, sha256, text),
                Reply::Error(Fault::TooLarge) if label.is_some() => {
                    writeln!(self.out, "The full context is too large. Nothing sent.")?;
                    return Ok(Decision::Declined);
                }
                reply => return Err(unexpected(reply)),
            };
            writeln!(
                self.out,
                "Context preview (untrusted data, no files or tools): {text:?}"
            )?;
            Request::OfferContext { revision, sha256 }
        } else if let Mode::Save {
            resume: Some(session),
            ..
        } = mode
        {
            let bundle = self.host.call(Request::PrepareResume {
                session: session.into(),
                message: instruction,
            })?;
            let Reply::ReviewBundle {
                revision,
                sha256,
                text,
                ..
            } = bundle
            else {
                return Err(unexpected(bundle));
            };
            writeln!(
                self.out,
                "Resume preview for {session} (untrusted history and new question): {text:?}"
            )?;
            Request::OfferResume { revision, sha256 }
        } else if let Some(paths) = targets.filter(|paths| paths.len() > 1) {
            let count = paths.len() as u32;
            let prompt = draft_set_prompt(count, &instruction)
                .ok_or_else(|| io::Error::other("Invalid draft instruction. Nothing sent."))?;
            writeln!(self.out, "Exact draft set prompt: {prompt:?}")?;
            Request::OfferDraftSet { count, instruction }
        } else {
            writeln!(self.out, "Question: {instruction:?}")?;
            match mode {
                Mode::Draft { .. } => Request::OfferDraft {
                    message: instruction,
                },
                Mode::Save { .. } => Request::OfferSavedChat {
                    message: instruction,
                },
                Mode::Chat => Request::OfferChat {
                    previous: self.previous.as_ref().map(|t| t.session.clone()),
                    message: instruction,
                },
            }
        };
        let offer = self.host.call(request)?;
        if !context
            && self.previous.is_some()
            && matches!(offer, Reply::Error(Fault::UnknownSession))
        {
            writeln!(self.out, "Conversation ended. Question not sent.")?;
            return Ok(Decision::End);
        }
        let Reply::ChatOffer {
            conversation,
            session,
            phrase,
            destination,
            ..
        } = offer
        else {
            return Err(unexpected(offer));
        };
        if let Some(owner) = &self.conversation {
            let continuing = !context;
            if continuing != (owner == &conversation) {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        writeln!(self.out, "Destination: {destination:?}")?;
        if let Mode::Save { records, resume } = mode {
            if resume.is_some() {
                writeln!(
                    self.out,
                    "Continues a verified copy. The source is unchanged; the new history includes the earlier messages."
                )?;
            }
            writeln!(
                self.out,
                "WARNING: This saves the unencrypted OMP original, including your question and response, in {records:?}. One message only. No files or tools."
            )?;
        } else if let Some(paths) = targets {
            if paths.len() > 1 {
                writeln!(
                    self.out,
                    "One local POST to propose {} drafts. Each temporary scratch write requires separate approval. Declining cancels the set. No project access or follow-up POST.",
                    paths.len()
                )?;
            } else {
                writeln!(
                    self.out,
                    "One local POST to propose a draft. Writing draft.txt in temporary scratch requires separate approval. No project access or follow-up POST."
                )?;
            }
        } else if !context {
            writeln!(
                self.out,
                "Prior approved chat history is included. No files or tools."
            )?;
        }
        let decision = self.decide(&phrase, "send", |input| Request::DecideTurn {
            session: session.clone(),
            input,
        })?;
        if decision == Decision::Approved {
            if let Some(label) = label {
                let result = self.answer(&session, Some(label), None);
                result.and(self.end(conversation))?;
            } else {
                self.conversation = Some(conversation);
                self.answer(&session, None, targets.map(Draft::new))?;
                if let Mode::Save { records, .. } = mode {
                    let receipt = records.join(format!("{session}.review"));
                    let original = records.join(format!("{session}.jsonl"));
                    writeln!(self.out, "Receipt: {receipt:?}\nOMP original: {original:?}")?;
                    writeln!(
                        self.out,
                        "To continue a verified copy, use --resume {session}."
                    )?;
                    writeln!(
                        self.out,
                        "To start from a text branch later, use --branch {original:?} LEAF."
                    )?;
                }
            }
        }
        Ok(decision)
    }

    fn answer(
        &mut self,
        session: &str,
        side_label: Option<&str>,
        mut draft: Option<Draft<'_>>,
    ) -> io::Result<()> {
        if draft.is_none() {
            read_session_change(&mut self.hints)?;
        }
        let turn = loop {
            // Arm before checking for a write, even at startup: a prompt can
            // wake us without changing the turn phase or version.
            let turns = match self.host.call(Request::WatchTurns)? {
                Reply::Turns(turns) => turns,
                reply => return Err(unexpected(reply)),
            };
            let turn = turns
                .into_iter()
                .find(|t| t.session == session)
                .ok_or(io::ErrorKind::InvalidData)?;
            if turn.phase == TurnPhase::Finished {
                break turn;
            }
            if let Some(state) = &mut draft {
                self.draft_step(session, state)?;
            } else {
                read_session_change(&mut self.hints)?;
            }
        };
        let result = self.display(&turn, side_label.unwrap_or("Answer"), draft.as_ref());
        if side_label.is_none() && result.is_ok() {
            self.replace_parent(Some(turn))
        } else {
            result.and(self.forget(turn))
        }
    }

    fn display(
        &mut self,
        turn: &TurnInfo,
        label: &str,
        draft: Option<&Draft<'_>>,
    ) -> io::Result<()> {
        if draft.is_some_and(Draft::interrupted) {
            writeln!(self.out, "Scratch write denied or expired; not retrying.")?;
        }
        if turn.outcome() != TurnOutcome::ResponseConfirmed || turn.storage_failed {
            let content = match self.host.call(Request::PinTurn {
                session: turn.session.clone(),
                version: turn.version,
                partial_copy: false,
            })? {
                Reply::TurnPin { content, .. } => content,
                other => return Err(unexpected(other)),
            };
            return Err(io::Error::other(format!(
                "outcome={:?} content={content:?} cause={:?} storage_failed={}; not retrying",
                turn.outcome(),
                turn.cause,
                turn.storage_failed
            )));
        }
        let answer = copy_turn(&mut self.host, turn)?;
        let label = match draft {
            None => label,
            Some(state) => state.verified_label(&answer)?,
        };
        let out = &mut self.out;
        match self.host.call(Request::TurnUsage {
            session: turn.session.clone(),
            version: turn.version,
        })? {
            Reply::TurnUsage {
                attempted_body_bytes: Some(bytes),
                tokens,
                ..
            } => {
                write!(out, "Local POST attempt: {bytes} body bytes. OMP tokens: ")?;
                if let Some(tokens) = tokens {
                    write!(
                        out,
                        "input={} output={} cache-read={} cache-write={}",
                        tokens.input, tokens.output, tokens.cache_read, tokens.cache_write
                    )?;
                    if let Some(bp) = tokens.cache_basis_points() {
                        write!(out, " hit={}.{:02}%", bp / 100, bp % 100)?;
                    }
                    writeln!(out, ". Cost unknown.")?;
                } else {
                    writeln!(out, "unknown. Cost unknown.")?;
                }
            }
            reply => return Err(unexpected(reply)),
        }
        writeln!(out, "{label}: {answer:?}")
    }

    fn replace_parent(&mut self, next: Option<TurnInfo>) -> io::Result<()> {
        let check = self.forget_check();
        if let Some(previous) = std::mem::replace(&mut self.previous, next) {
            self.forget(previous)?;
        }
        check
    }

    fn forget(&mut self, turn: TurnInfo) -> io::Result<()> {
        match self.host.call(Request::ForgetTurn {
            session: turn.session,
            version: turn.version,
        })? {
            Reply::Acknowledged { .. } => Ok(()),
            reply => Err(unexpected(reply)),
        }
    }

    fn end(&mut self, conversation: String) -> io::Result<()> {
        match self.host.call(Request::EndChat { conversation })? {
            // One-shot children and the final (32nd) turn may already be reaped.
            Reply::ChatClosed { .. } | Reply::Error(Fault::UnknownSession) => Ok(()),
            reply => Err(unexpected(reply)),
        }
    }
}

fn copy_turn(host: &mut Connection, turn: &TurnInfo) -> io::Result<String> {
    match host.call(Request::Text {
        source: TextSource::Turn {
            session: turn.session.clone(),
            version: turn.version,
        },
        query: TextQuery::Copy {
            from: 0,
            to: turn.bytes,
        },
    })? {
        Reply::Preview { text, total, .. } if total == turn.bytes => Ok(text),
        other => Err(unexpected(other)),
    }
}
