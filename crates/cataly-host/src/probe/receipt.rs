//! Optional evidence for one fixed diagnostic, never a replay queue. A file
//! without a complete final record cannot distinguish before/after send.

pub(super) mod storage;

use super::{Failure, Review, command_outcome};
use cataly_core::{CancelCheck, Execution, Storage, valid_session};
use cataly_protocol::CommandOutcome;
use serde::{Deserialize, Serialize};
use std::io::{self, ErrorKind, Write};
use std::path::Path;
pub(super) use storage::Pending;

const LIMIT: usize = 1024;

#[derive(Serialize, Deserialize)]
enum Operation {
    Sleep2AbortV1,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record<'a> {
    session: &'a str,
    operation: Operation,
    state: State,
}

#[derive(Serialize, Deserialize, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
enum State {
    Pending,
    NotSent {
        cleanup_failed: bool,
        storage_failed: bool,
    },
    Observed {
        ended: bool,
        outcome: CommandOutcome,
        abort_acknowledged: bool,
        storage_failed: bool,
        cleanup_failed: bool,
        verified: bool,
    },
}

impl State {
    fn observed(check: &CancelCheck, result: &Result<(), Failure>) -> Self {
        let snapshot = check.snapshot();
        let cleanup_failed = *result == Err(Failure::Cleanup);
        let storage_failed =
            snapshot.storage == Storage::Failed || *result == Err(Failure::Storage);
        if !check.started() {
            return Self::NotSent {
                cleanup_failed,
                storage_failed,
            };
        }
        Self::Observed {
            ended: snapshot.execution == Execution::Ended,
            outcome: command_outcome(snapshot.outcome),
            abort_acknowledged: check.abort_acknowledged(),
            storage_failed,
            cleanup_failed,
            verified: result.is_ok() && check.verified(),
        }
    }
}

fn line(session: &str, state: State) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(&Record {
        session,
        operation: Operation::Sleep2AbortV1,
        state,
    })?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub(super) fn execute(
    engine: &Path,
    session: &str,
    review: Option<&mut Review>,
    path: Option<&Path>,
) -> Result<(), Failure> {
    let (path, review) = match (path, review) {
        (Some(path), Some(review)) => (path, review),
        (_, other) => return super::execute(engine, session, other),
    };
    // Before startup, outside the async RPC loop. The live permission is
    // rechecked after startup, immediately before writing to the child.
    review.receipt = Some(
        line(session, State::Pending)
            .and_then(|bytes| storage::create(path, &bytes))
            .map_err(|_| Failure::Storage)?,
    );
    let result = super::execute(engine, session, Some(review));
    let pending = review.receipt.take().ok_or(Failure::Storage)?;
    let state = State::observed(&review.check, &result);
    if line(session, state)
        .and_then(|bytes| pending.finish(&bytes))
        .is_err()
    {
        review.check.storage_failed();
        if result != Err(Failure::Cleanup) {
            return Err(Failure::Storage);
        }
    }
    result
}

fn parse(bytes: &[u8]) -> io::Result<Record<'_>> {
    let invalid = || io::Error::from(ErrorKind::InvalidData);
    let data = bytes.strip_suffix(b"\n").ok_or_else(invalid)?;
    let mut lines = data.split(|&b| b == b'\n');
    fn decode(line: &[u8]) -> io::Result<Record<'_>> {
        if !line.starts_with(b"{") {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(serde_json::from_slice(line)?)
    }
    let first = decode(lines.next().ok_or_else(invalid)?)?;
    if !valid_session(first.session) || first.state != State::Pending {
        return Err(invalid());
    }
    let Some(next) = lines.next() else {
        return Ok(first);
    };
    let last = decode(next)?;
    if lines.next().is_some() || last.session != first.session || last.state == State::Pending {
        return Err(invalid());
    }
    if let State::Observed {
        ended,
        outcome,
        abort_acknowledged,
        storage_failed,
        cleanup_failed,
        verified,
    } = &last.state
        && ((!ended && *outcome != CommandOutcome::Unknown)
            || (*verified
                && (!abort_acknowledged
                    || *outcome != CommandOutcome::Cancelled
                    || *storage_failed
                    || *cleanup_failed)))
    {
        return Err(invalid());
    }
    Ok(last)
}

pub(crate) fn inspect(path: &Path) -> io::Result<bool> {
    let bytes = storage::read(path, LIMIT)?;
    let Record { session, state, .. } = parse(&bytes)?;
    let mut out = io::stdout().lock();
    write!(out, "session={session} retry=never ")?;
    match state {
        State::Pending => {
            writeln!(out, "state=pending send=unknown outcome=Unknown")?;
            Ok(false)
        }
        State::NotSent {
            cleanup_failed,
            storage_failed,
        } => {
            writeln!(
                out,
                "state=not-sent storage_failed={storage_failed} cleanup_failed={cleanup_failed}"
            )?;
            Ok(!cleanup_failed && !storage_failed)
        }
        State::Observed {
            ended,
            outcome,
            abort_acknowledged,
            storage_failed,
            cleanup_failed,
            verified,
        } => {
            writeln!(
                out,
                "state=observed ended={ended} outcome={outcome:?} abort_acknowledged={abort_acknowledged} storage_failed={storage_failed} cleanup_failed={cleanup_failed} verified={verified}"
            )?;
            Ok(verified)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "a1b2c3d4-0000-4000-8000-000000000000";

    fn cancelled() -> State {
        State::Observed {
            ended: true,
            outcome: CommandOutcome::Cancelled,
            abort_acknowledged: true,
            storage_failed: false,
            cleanup_failed: false,
            verified: true,
        }
    }

    #[test]
    fn no_cut_or_cross_session_record_can_confirm_a_cancellation() {
        let mut bytes = line(ID, State::Pending).unwrap();
        let pending_len = bytes.len();
        let final_line = line(ID, cancelled()).unwrap();
        bytes.extend_from_slice(&final_line);
        for i in 0..bytes.len() {
            let partial = parse(&bytes[..i]);
            if i == pending_len {
                assert_eq!(partial.unwrap().state, State::Pending);
            } else {
                assert!(partial.is_err(), "cut at {i}");
            }
        }
        assert_eq!(parse(&bytes).unwrap().state, cancelled());
        bytes.extend_from_slice(&final_line);
        assert!(parse(&bytes).is_err());
        bytes.truncate(pending_len);
        bytes.extend(line("a1b2c3d4-0000-4000-8000-000000000001", cancelled()).unwrap());
        assert!(parse(&bytes).is_err());
        bytes.truncate(pending_len);
        let mut invalid = cancelled();
        if let State::Observed {
            abort_acknowledged, ..
        } = &mut invalid
        {
            *abort_acknowledged = false;
        }
        bytes.extend(line(ID, invalid).unwrap());
        assert!(parse(&bytes).is_err());
    }

    #[test]
    fn receipt_replacement_revokes_permission_before_send() {
        use std::{
            fs,
            os::unix::{fs::PermissionsExt, net::UnixStream},
            time::{Duration, Instant},
        };
        let dir = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let path = dir.path().join("pending");
        let bytes = line(ID, State::Pending).unwrap();
        let pending = storage::create(&path, &bytes).unwrap();
        assert!(storage::read(&path, LIMIT).is_err());
        fs::rename(&path, dir.path().join("old")).unwrap();
        fs::write(&path, &bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let (channel, _peer) = UnixStream::pair().unwrap();
        let now = Instant::now();
        let mut check = CancelCheck::new(ID, "deadbeef", now + Duration::from_secs(5));
        assert!(check.decide("RUN-ONCE deadbeef", now));
        let mut review = Review {
            check,
            channel: channel.into(),
            receipt: Some(pending),
        };
        assert!(!review.begin(ID));
        assert!(!review.check.started());
        assert_eq!(review.check.snapshot().storage, Storage::Failed);
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}
