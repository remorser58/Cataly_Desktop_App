use std::io::{self, Write};
use std::path::Path;

use cataly_core::valid_session;
use cataly_protocol::{
    ApplyResult, ApplyStep, Fault, MAX_REVIEW_FILES, RecordEvidence, RecordState,
};
use serde::{Deserialize, Serialize};

use crate::probe::receipt::storage;
use crate::project::review::recovery_name;

pub(super) const FORMAT: &str = "apply-v1";
pub(super) const LIMIT: usize = 2048;

type Header<'a> = (&'a str, &'a str, &'a str, [u8; 32], Vec<u32>);
type Outcome = Result<Vec<ApplyStep>, Fault>;

struct Receipt<'a> {
    session: &'a str,
    attempt: &'a str,
    digest: [u8; 32],
    indices: Vec<u32>,
    // A torn line is printable by inspect-apply, never usable as evidence.
    completion: Option<(ApplyResult, RecordState)>,
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid apply receipt")
}

/// Decodes once, then requires the bytes to be the canonical compact encoding.
fn canonical<'a, T: Deserialize<'a> + Serialize>(line: &'a [u8]) -> io::Result<T> {
    let value: T = serde_json::from_slice(line).map_err(|_| invalid())?;
    match serde_json::to_vec(&value) {
        Ok(bytes) if bytes == line => Ok(value),
        _ => Err(invalid()),
    }
}

fn split_line(bytes: &[u8]) -> (&[u8], Option<&[u8]>) {
    match bytes.iter().position(|&b| b == b'\n') {
        Some(i) => (&bytes[..i], Some(&bytes[i + 1..])),
        None => (bytes, None),
    }
}

fn classify<'a>(path: &Path, data: &'a [u8]) -> io::Result<Receipt<'a>> {
    let (head, rest) = split_line(data);
    let (tag, session, attempt, digest, indices): Header<'_> = canonical(head)?;
    let max = MAX_REVIEW_FILES;
    let stem = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".apply"));
    if tag != FORMAT
        || stem != Some(session)
        || !valid_session(session)
        || !valid_session(attempt)
        || !(1..=max).contains(&indices.len())
        || indices.iter().any(|&i| i as usize >= max)
        || indices.windows(2).any(|w| w[0] >= w[1])
    {
        return Err(invalid());
    }

    let outcome = match rest {
        None => None,
        Some([]) => Some(ApplyResult::Pending),
        Some(tail) => match split_line(tail) {
            (_, None) => None,
            (line, Some([])) => Some(match canonical::<Outcome>(line)? {
                Ok(list) => ApplyResult::Finished(list),
                Err(fault) => ApplyResult::Rejected(fault),
            }),
            _ => return Err(invalid()),
        },
    };
    let completion = match outcome {
        Some(outcome) => {
            let state = outcome.state(indices.len()).ok_or_else(invalid)?;
            Some((outcome, state))
        }
        None => None,
    };
    Ok(Receipt {
        session,
        attempt,
        digest,
        indices,
        completion,
    })
}

pub(super) fn inventory(
    path: &Path,
    data: &[u8],
    detailed: bool,
) -> io::Result<(RecordState, Option<RecordEvidence>)> {
    let receipt = classify(path, data)?;
    let (outcome, state) = receipt.completion.ok_or_else(invalid)?;
    let evidence = detailed.then(|| RecordEvidence::Apply {
        attempt: receipt.attempt.to_owned(),
        diff: receipt.digest,
        indices: receipt.indices,
        outcome,
    });
    Ok((state, evidence))
}

/// Read-only inspection of `<session>.apply`. Never retries; prints no raw data or paths.
/// Returns `true` only for a final receipt in which every index was applied.
pub(crate) fn inspect_apply(path: &Path) -> io::Result<bool> {
    let data = storage::read(path, LIMIT)?;
    let Receipt {
        session,
        attempt,
        digest,
        indices,
        completion,
    } = classify(path, &data)?;
    let success = matches!(completion, Some((_, RecordState::Applied)));
    let (state, default, outcomes) = match completion {
        None => ("indeterminate", "unknown", None),
        Some((ApplyResult::Pending, _)) => ("pending", "pending", None),
        Some((ApplyResult::Rejected(_), _)) => ("final", "rejected", None),
        Some((ApplyResult::Finished(list), _)) => ("final", "", Some(list)),
    };

    let mut out = io::stdout().lock();
    write!(
        out,
        "state={state} session={session} attempt={attempt} retry=never diff_sha256="
    )?;
    for byte in digest {
        write!(out, "{byte:02x}")?;
    }
    writeln!(out)?;
    for (position, &index) in indices.iter().enumerate() {
        let outcome = outcomes
            .as_ref()
            .map_or(default, |list| match list[position] {
                ApplyStep::Applied => "applied",
                ApplyStep::Failed => "failed",
                ApplyStep::Unknown => "unknown",
                ApplyStep::NotApplied => "not-applied",
            });
        write!(out, "index={index} outcome={outcome}")?;
        if matches!(outcome, "unknown" | "pending") {
            write!(out, " candidate={}", recovery_name(attempt, index))?;
        }
        writeln!(out)?;
    }
    out.flush()?;
    Ok(success)
}
