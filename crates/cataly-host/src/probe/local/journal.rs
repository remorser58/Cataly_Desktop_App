//! Minimal crash evidence, never a conversation store or a replay queue.
mod inventory;
#[cfg(target_os = "linux")]
pub(crate) mod snapshot;
#[cfg(target_os = "linux")]
mod writer;
#[cfg(target_os = "linux")]
pub(in crate::probe::local) use inventory::{MAX_SCAN, startup, unresolved};
pub(crate) use inventory::{inspect_records, record_detail, recovery};
#[cfg(target_os = "linux")]
pub(super) use writer::Writer;

#[cfg(target_os = "linux")]
use super::Target;
use super::history::{self, MAX_TURNS};
use crate::probe::receipt::storage;
#[cfg(target_os = "linux")]
use crate::probe::receipt::storage::Pending;
use cataly_protocol::{Fault, review_digest};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, ErrorKind, Write},
    path::Path,
};

const LIMIT: usize = 1024;

// A receipt fingerprint binds the entire previous receipt, including its
// archive digest, approved input, target and any earlier link. Never persist
// paths, prompts or generated text in the journal.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Source {
    pub(super) session: String,
    pub(super) receipt: [u8; 32],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalReviewV1<'a> {
    session: &'a str,
    revision: u64,
    bundle: [u8; 32],
    target: [u8; 32],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<Source>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct End<'a> {
    session: &'a str,
    started: bool,
    cause: Option<Fault>,
    confirmed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    archive_failed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    missing_from: Option<u64>,
}

impl End<'_> {
    fn validate(&self) -> io::Result<()> {
        // Cleanup can fail after retention. A digest alone never confirms a turn.
        if self.confirmed != self.cause.is_none()
            || (!self.started && (self.confirmed || self.archive_failed || self.history.is_some()))
            || (self.archive_failed && self.history.is_some())
            || self.missing_from.is_some_and(|offset| {
                !self.started
                    || self.confirmed
                    || self.history.is_some()
                    || offset > cataly_protocol::MAX_TEXT as u64
            })
        {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}

#[cfg(any(target_os = "linux", test))]
fn line(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

#[cfg(target_os = "linux")]
pub(super) fn start(
    dir: &Path,
    session: &str,
    revision: u64,
    bundle: [u8; 32],
    target: &Target,
) -> io::Result<Pending> {
    begin(dir, session, revision, bundle, target, None)
}

#[cfg(target_os = "linux")]
pub(super) fn start_resume(
    dir: &Path,
    session: &str,
    revision: u64,
    bundle: [u8; 32],
    target: &Target,
    plan: &history::Continuation,
) -> io::Result<Pending> {
    if target.archive.as_deref() != Some(dir)
        || plan.target != target_digest(target.endpoint.port, &target.endpoint.model)
        || !cataly_core::valid_session(session)
        || session == plan.id
        || session == plan.source.session
    {
        return Err(ErrorKind::PermissionDenied.into());
    }
    // The dispatcher verified the source at consent. Staging rechecks the
    // exact bytes it copies; a separate read here cannot protect that copy.
    begin(
        dir,
        session,
        revision,
        bundle,
        target,
        Some(plan.source.clone()),
    )
}

#[cfg(target_os = "linux")]
pub(super) fn target_digest(port: u16, model: &str) -> [u8; 32] {
    review_digest(format!("127.0.0.1:{port}\n{model}").as_bytes())
}

#[cfg(target_os = "linux")]
fn begin(
    dir: &Path,
    session: &str,
    revision: u64,
    bundle: [u8; 32],
    target: &Target,
    source: Option<Source>,
) -> io::Result<Pending> {
    let record = LocalReviewV1 {
        session,
        revision,
        bundle,
        target: target_digest(target.endpoint.port, &target.endpoint.model),
        source,
    };
    storage::create(&dir.join(format!("{session}.review")), &line(&record)?)
}

#[cfg(target_os = "linux")]
pub(super) fn finish(
    pending: Pending,
    session: &str,
    started: bool,
    cause: Option<Fault>,
    history: Option<[u8; 32]>,
    archive_failed: bool,
    missing_from: Option<u64>,
) -> io::Result<()> {
    let end = End {
        session,
        started,
        cause,
        confirmed: started && cause.is_none(),
        history,
        archive_failed,
        missing_from,
    };
    end.validate()?;
    pending.finish(&line(&end)?)
}

fn parse(bytes: &[u8]) -> io::Result<(LocalReviewV1<'_>, Option<End<'_>>)> {
    let invalid = || io::Error::from(ErrorKind::InvalidData);
    let mut lines = bytes
        .strip_suffix(b"\n")
        .ok_or_else(invalid)?
        .split(|b| *b == b'\n');
    let head = lines
        .next()
        .filter(|l| l.starts_with(b"{"))
        .ok_or_else(invalid)?;
    let record: LocalReviewV1 = serde_json::from_slice(head)?;
    if record.revision == 0
        || !cataly_core::valid_session(record.session)
        || record.source.as_ref().is_some_and(|source| {
            source.session == record.session || !cataly_core::valid_session(&source.session)
        })
    {
        return Err(invalid());
    }
    let Some(last) = lines.next() else {
        return Ok((record, None));
    };
    let end: End = serde_json::from_slice(last)?;
    if !last.starts_with(b"{") || lines.next().is_some() || record.session != end.session {
        return Err(invalid());
    }
    end.validate()?;
    Ok((record, Some(end)))
}

#[derive(Clone)]
struct Archive {
    target: [u8; 32],
    source: Option<Source>,
    receipt: [u8; 32],
    turn: Turn,
}

#[derive(Clone)]
pub(super) struct Turn {
    pub(super) bundle: [u8; 32],
    pub(super) digest: [u8; 32],
}

pub(super) struct Proof {
    pub(super) id: String,
    #[cfg(target_os = "linux")]
    pub(super) target: [u8; 32],
    pub(super) turns: Vec<Turn>,
    #[cfg(target_os = "linux")]
    pub(super) source: Source,
}

impl Archive {
    fn new(header: LocalReviewV1<'_>, digest: [u8; 32], data: &[u8]) -> Self {
        Self {
            target: header.target,
            source: header.source,
            receipt: review_digest(data),
            turn: Turn {
                bundle: header.bundle,
                digest,
            },
        }
    }

    fn proof(
        self,
        session: &str,
        mut lookup: impl FnMut(&str) -> Result<Archive, Fault>,
    ) -> Result<Proof, Fault> {
        #[cfg(target_os = "linux")]
        let source = Source {
            session: session.to_owned(),
            receipt: self.receipt,
        };
        let mut id = session.to_owned();
        let target = self.target;
        let mut turns = vec![self.turn];
        let mut link = self.source;
        while let Some(parent) = link {
            if turns.len() == MAX_TURNS {
                return Err(Fault::TooLarge);
            }
            let prior = lookup(&parent.session)?;
            if prior.receipt != parent.receipt || prior.target != target {
                return Err(Fault::Changed);
            }
            turns.push(prior.turn);
            id = parent.session;
            link = prior.source;
        }
        turns.reverse();
        Ok(Proof {
            id,
            #[cfg(target_os = "linux")]
            target,
            turns,
            #[cfg(target_os = "linux")]
            source,
        })
    }
}

fn archived(path: &Path) -> Result<Archive, Fault> {
    let bytes = storage::read(path, LIMIT).map_err(|_| Fault::Storage)?;
    let (record, end) = parse(&bytes).map_err(|_| Fault::Protocol)?;
    if path.file_stem().and_then(|s| s.to_str()) != Some(record.session)
        || path.extension().and_then(|s| s.to_str()) != Some("review")
    {
        return Err(Fault::Denied);
    }
    let end = end.ok_or(Fault::Busy)?;
    if end.archive_failed {
        return Err(Fault::Storage);
    }
    if !end.confirmed {
        return Err(if end.started {
            Fault::Unavailable
        } else {
            Fault::NotSent
        });
    }
    Ok(Archive::new(
        record,
        end.history.ok_or(Fault::Unsupported)?,
        &bytes,
    ))
}

#[cfg(target_os = "linux")]
pub(super) fn proof(records: &Path, session: &str) -> Result<Proof, Fault> {
    if !cataly_core::valid_session(session) {
        return Err(Fault::Denied);
    }
    let lookup = |id: &str| archived(&records.join(format!("{id}.review")));
    lookup(session)?.proof(session, lookup)
}

#[cfg(target_os = "linux")]
pub(super) fn check_archive(path: &Path, digest: [u8; 32]) -> Result<(), Fault> {
    // A Cataly-owned UUID archive is not a standalone import. Its linked
    // receipt must still certify the exact bytes the user selected.
    if let Some(session) = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| cataly_core::valid_session(s))
    {
        let archive = archived(&path.with_extension("review"))?;
        if archive.turn.digest != digest {
            return Err(Fault::Changed);
        }
        if archive.source.is_some() {
            let bytes = storage::read(path, history::MAX_TOTAL).map_err(|_| Fault::Storage)?;
            verified_history(&bytes, session, archive, |id| {
                archived(&path.with_file_name(format!("{id}.review")))
            })?;
        }
    }
    Ok(())
}

pub(crate) fn recover(path: &Path) -> Result<String, Fault> {
    verified(path).map(|(_, _, answer)| answer)
}

/// Read-only review of the full conversation a selected receipt certifies.
/// The transcript parser receives the exact bytes hashed here, never a reread.
pub(crate) fn review_source(path: &Path) -> Result<history::Source<'static>, Fault> {
    let (bytes, digest, _) = verified(path)?;
    Ok(history::Source::receipted(bytes, digest))
}

// Read the private archive once. Its digest is the receipt's, checked once
// against these bytes together with every ancestor receipt and prefix.
fn verified(path: &Path) -> Result<(Vec<u8>, [u8; 32], String), Fault> {
    let archive = archived(path)?;
    let session = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or(Fault::Denied)?;
    let digest = archive.turn.digest;
    let history = storage::read(&path.with_extension("jsonl"), history::MAX_TOTAL)
        .map_err(|_| Fault::Storage)?;
    let answer = verified_history(&history, session, archive, |id| {
        archived(&path.with_file_name(format!("{id}.review")))
    })?;
    Ok((history, digest, answer))
}

fn verified_history(
    bytes: &[u8],
    session: &str,
    archive: Archive,
    lookup: impl FnMut(&str) -> Result<Archive, Fault>,
) -> Result<String, Fault> {
    if archive.source.is_some() {
        return history::continued_answer(bytes, &archive.proof(session, lookup)?);
    }
    if review_digest(bytes) != archive.turn.digest {
        return Err(Fault::Changed);
    }
    history::extract(bytes, session, archive.turn.bundle).map_err(|_| Fault::Protocol)
}

pub(crate) fn inspect(path: &Path) -> io::Result<bool> {
    let bytes = storage::read(path, LIMIT)?;
    let (record, end) = parse(&bytes)?;
    let session = record.session;
    if path.file_name() != Some(std::ffi::OsStr::new(&format!("{session}.review"))) {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut out = io::stdout().lock();
    let text = if end.as_ref().is_some_and(|e| e.history.is_some()) {
        "recorded"
    } else {
        "unavailable"
    };
    write!(out, "session={session} retry=never text={text} ")?;
    let Some(end) = end else {
        writeln!(out, "state=pending send=unknown outcome=Unknown")?;
        return Ok(false);
    };
    let state = if !end.started {
        "not-sent"
    } else if end.confirmed {
        "confirmed"
    } else {
        "unknown"
    };
    write!(out, "state={state} cause={:?}", end.cause)?;
    if end.archive_failed {
        write!(out, " storage=failed")?;
    }
    if let Some(offset) = end.missing_from {
        write!(out, " missing_from={offset}")?;
    }
    writeln!(out)?;
    Ok(end.confirmed && !end.archive_failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use history::Continuation;
    use serde_json::json;
    #[cfg(target_os = "linux")]
    use std::{fs, os::unix::fs::PermissionsExt};

    const FIRST: &str = "df38ea90-4a3a-4b43-8ee0-8edfcc23287c";
    const SECOND: &str = "6fc0c480-8595-4cd3-9fbf-f1d6073f0b31";
    #[cfg(target_os = "linux")]
    const THIRD: &str = "a959ef8a-d686-4f85-ab9c-377dc0afe331";
    const MODEL: &str = "test-local";
    const CWD: &str = "/tmp/cataly-probe-test/workspace";

    // Synthetic schema examples, independent of any user's OMP data.
    fn turn(index: usize, question: &str, answer: &str) -> String {
        let mut rows = Vec::new();
        if index == 0 {
            rows.push(json!({"type":"title","v":1,"title":"","updatedAt":"t","pad":"  "}));
            rows.push(json!({"type":"session","version":3,"id":FIRST,"cwd":CWD,"timestamp":"t"}));
            rows.push(json!({"type":"model_change","model":format!("cataly-local/{MODEL}"),"resolvedModelIsFallback":false}));
            rows.push(
                json!({"type":"thinking_level_change","thinkingLevel":null,"configured":null}),
            );
        }
        rows.push(json!({"type":"custom","customType":"session_activation"}));
        if index == 0 {
            rows.push(json!({"type":"custom","customType":"date-cwd-reminder","data":{
                "conversation":"user:42:user","turn":"user:42:user","firstTurn":"abcde01234567890",
                "placement":"prefix","reminder":format!("<system-reminder>\nToday: 2026-01-01; current working directory: '{CWD}'. Do not repeat this information in your reply.\n</system-reminder>")
            }}));
            let key = format!("cataly-local\0{MODEL}\0");
            rows.push(json!({"type":"custom","customType":"committed-head","data":{
                "version":"19.8.1","modelKey":key,"parameterHashes":{},
                "systemPrompt":["You are omp's trusted coding assistant.","<project-context>test</project-context>"],
                "wire":{"modelKey":key,"tools":[],"standby":[],"dialect":"glm","intentTracing":false,"pruned":false}
            }}));
        }
        if index != 0 {
            rows.push(json!({"type":"custom","customType":"date-cwd-reminder","data":{
                "conversation":"user:42:user","turn":format!("user:{}:user",42+index),
                "placement":"prefix","reminder":format!("<system-reminder>\nToday: 2026-01-01; current working directory: '{CWD}'. Do not repeat this information in your reply.\n</system-reminder>")
            }}));
        }
        rows.push(
            json!({"type":"message","message":{"role":"user","attribution":"user","timestamp":42+index,
            "content":[{"type":"text","text":question}]}}),
        );
        rows.push(json!({"type":"message","message":{
            "role":"assistant","model":MODEL,"api":"openai-completions","provider":"cataly-local",
            "content":[{"type":"text","text":answer}],"timestamp":43,"duration":2,"ttft":1,
            "completedAt":45,"stopReason":"stop",
            "usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,
                "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
            "contextSnapshot":{"promptTokens":0,"nonMessageTokens":0,"toolSchemaTokens":0,"compactionEpoch":0}
        }}));
        rows.push(json!({"type":"custom","customType":"session_exit","data":{
            "reason":"dispose","kind":"normal","recordedAt":"t"
        }}));
        let skip = if index == 0 { 2 } else { 0 };
        for (offset, row) in rows.iter_mut().skip(skip).enumerate() {
            let id = if index == 0 { 0 } else { 3 + 5 * index } + offset;
            row["id"] = json!(format!("{id:08x}"));
            row["parentId"] = json!(id.checked_sub(1).map(|p| format!("{p:08x}")));
            let runtime = if index == 0 { "19.8.1" } else { "19.8.2" };
            row["runtime"] = json!({"version":runtime});
            row["timestamp"] = json!("t");
        }
        rows.into_iter().map(|row| format!("{row}\n")).collect()
    }

    #[test]
    fn recovery_requires_the_exact_ancestor_prefix_even_when_the_last_digest_matches() {
        let first = turn(0, "q", "a");
        let history = format!("{first}{}", turn(1, "next", "마지막"));
        let parent = Archive {
            target: [1; 32],
            source: None,
            receipt: [2; 32],
            turn: Turn {
                bundle: review_digest(b"q"),
                digest: review_digest(first.as_bytes()),
            },
        };
        let recover_last = |bytes: &[u8]| {
            let archive = Archive {
                target: parent.target,
                source: Some(Source {
                    session: FIRST.into(),
                    receipt: parent.receipt,
                }),
                receipt: [3; 32],
                turn: Turn {
                    bundle: review_digest(b"next"),
                    digest: review_digest(bytes),
                },
            };
            verified_history(bytes, SECOND, archive, |id| {
                assert_eq!(id, FIRST);
                Ok(parent.clone())
            })
        };
        assert_eq!(recover_last(history.as_bytes()).as_deref(), Ok("마지막"));
        let changed = history.replace("\"a\"", "\"foreign\"");
        assert_eq!(recover_last(changed.as_bytes()), Err(Fault::Changed));
    }

    #[cfg(target_os = "linux")]
    fn seed(bytes: &str) -> (tempfile::TempDir, Target) {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let exe = std::env::current_exe().unwrap();
        let mut target = Target::new(&exe, &exe, "11434", MODEL).unwrap();
        target.archive = Some(dir.path().to_owned());
        let first = start(dir.path(), FIRST, 1, review_digest(b"q"), &target).unwrap();
        let path = dir.path().join(format!("{FIRST}.jsonl"));
        drop(storage::create(&path, bytes.as_bytes()).unwrap());
        let digest = review_digest(bytes.as_bytes());
        finish(first, FIRST, true, None, Some(digest), false, None).unwrap();
        (dir, target)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn continuations_keep_the_engine_id_and_certify_each_new_pair() {
        let mut original = turn(0, "q", "a");
        let (dir, target) = seed(&original);
        let records = dir.path();
        let mut parent = FIRST;
        for (index, next, q, a) in [(1, SECOND, "다음\r\n", "둘"), (2, THIRD, "more", "three")] {
            let plan = Continuation::load(records, parent, 11434, MODEL).unwrap();
            assert_eq!(plan.id, FIRST);
            assert_eq!(plan.reminders.len(), index);
            let preview: serde_json::Value =
                serde_json::from_str(&plan.preview(q).unwrap()).unwrap();
            assert_eq!(preview["session"], parent);
            assert_eq!(preview["messages"][0], json!({"role":"user","content":"q"}));
            assert_eq!(
                preview["messages"][1],
                json!({"role":"assistant","content":"a"})
            );
            assert_eq!(
                preview["messages"][2 * index],
                json!({"role":"user","content":q})
            );
            assert_eq!(
                plan.preview(&"\"".repeat(cataly_protocol::MAX_TEXT / 2)),
                Err(Fault::TooLarge)
            );
            let bundle = review_digest(q.as_bytes());
            let pending = start_resume(records, next, 2, bundle, &target, &plan).unwrap();
            let home = tempfile::tempdir().unwrap();
            fs::create_dir(home.path().join("history")).unwrap();
            plan.stage(records, home.path()).unwrap();
            let staged = home.path().join(format!("history/cataly_{FIRST}.jsonl"));
            assert_eq!(fs::read_to_string(&staged).unwrap(), original);
            let appended =
                turn(index, q, a).replace(CWD, home.path().join("workspace").to_str().unwrap());
            fs::write(
                &staged,
                format!("{}{appended}", original.replace("\"a\"", "\"x\"")),
            )
            .unwrap();
            assert!(plan.save(home.path(), records, next, bundle, a).is_err());
            fs::write(&staged, format!("{original}{}", appended.trim_end())).unwrap();
            assert!(plan.save(home.path(), records, next, bundle, a).is_err());
            fs::write(&staged, format!("{original}{appended}")).unwrap();
            assert!(
                plan.save(home.path(), records, next, bundle, "foreign")
                    .is_err()
            );
            assert!(plan.save(home.path(), records, next, [0; 32], a).is_err());
            let digest = plan.save(home.path(), records, next, bundle, a).unwrap();
            finish(pending, next, true, None, Some(digest), false, None).unwrap();
            let prior = records.join(format!("{parent}.jsonl"));
            assert_eq!(fs::read_to_string(prior).unwrap(), original);
            original.push_str(&appended);
            let receipt = records.join(format!("{next}.review"));
            assert_eq!(recover(&receipt).unwrap(), a);
            // Reopening shows the whole certified conversation under the
            // original engine id, not only the latest receipt's answer.
            let full = review_source(&receipt).unwrap().parse().unwrap();
            assert_eq!(full.identity.session, FIRST);
            assert_eq!(full.identity.digest, review_digest(original.as_bytes()));
            assert!(review_source(&receipt).unwrap().matches(&full.identity));
            let texts: Vec<_> = full.blocks.iter().map(|b| (b.user, &*b.text)).collect();
            assert_eq!(texts.len(), 2 * (index + 1));
            assert_eq!(texts[..2], [(true, "q"), (false, "a")]);
            assert_eq!(texts[2 * index..], [(true, q), (false, a)]);
            inventory::snapshot(records, true, |_, _| Ok(())).unwrap();
            parent = next;
        }

        // A descendant receipt rewritten for a foreign archive still fails:
        // its earliest pair no longer ends at the root receipt's digest.
        let leaf = records.join(format!("{THIRD}.jsonl"));
        let receipt = leaf.with_extension("review");
        let (archive, journal) = (fs::read(&leaf).unwrap(), fs::read(&receipt).unwrap());
        let forged = original.replacen(r#""text":"a""#, r#""text":"foreign""#, 1);
        assert_ne!(forged, original);
        let (head, end) = std::str::from_utf8(&journal)
            .unwrap()
            .split_once('\n')
            .unwrap();
        let mut end: serde_json::Value = serde_json::from_str(end.trim_end()).unwrap();
        end["history"] = json!(review_digest(forged.as_bytes()));
        fs::write(&leaf, &forged).unwrap();
        fs::write(&receipt, format!("{head}\n{end}\n")).unwrap();
        assert_eq!(recover(&receipt), Err(Fault::Changed));
        assert_eq!(review_source(&receipt).err(), Some(Fault::Changed));
        fs::write(&leaf, archive).unwrap();
        fs::write(&receipt, journal).unwrap();
        assert!(review_source(&receipt).unwrap().parse().is_ok());

        // Even an internally consistent changed ancestor is not the receipt
        // to which the descendant committed.
        let root = records.join(format!("{FIRST}.review"));
        let altered = fs::read_to_string(&root)
            .unwrap()
            .replace("\"revision\":1", "\"revision\":9");
        fs::write(root, altered).unwrap();
        assert_eq!(recover(&receipt), Err(Fault::Changed));
        assert_eq!(review_source(&receipt).err(), Some(Fault::Changed));
        assert!(Continuation::load(records, THIRD, 11434, MODEL).is_err());
        assert!(inventory::snapshot(records, true, |_, _| Ok(())).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn full_review_transcripts_never_hide_gaps_that_recovery_accepts() {
        use cataly_protocol::{Coverage, PieceKind};
        let truncated = "a\n\n[Session persistence truncated large content]";
        let thinking: String = turn(0, "q", "a")
            .lines()
            .map(|line| {
                let mut row: serde_json::Value = serde_json::from_str(line).unwrap();
                if row["message"]["role"] == "assistant" {
                    row["message"]["content"] =
                        json!([{"type":"thinking","text":"secret"},{"type":"text","text":"a"}]);
                }
                format!("{row}\n")
            })
            .collect();
        for (bytes, answer, gap) in [
            (thinking, "a", PieceKind::Thinking),
            (turn(0, "q", truncated), truncated, PieceKind::Truncated),
        ] {
            let (dir, _) = seed(&bytes);
            let receipt = dir.path().join(format!("{FIRST}.review"));
            assert_eq!(recover(&receipt).unwrap(), answer);
            assert_eq!(
                review_source(&receipt).unwrap().parse().err(),
                Some(Fault::Unsupported)
            );
            let excerpts = review_source(&receipt).unwrap().excerpts().unwrap();
            assert_eq!(excerpts.identity.session, FIRST);
            assert_eq!(excerpts.identity.digest, review_digest(bytes.as_bytes()));
            assert_eq!((excerpts.coverage, excerpts.gaps), (Coverage::Partial, 1));
            assert!(!excerpts.pieces.iter().any(|piece| piece.text == "secret"));
            assert!(excerpts.pieces.iter().any(|piece| piece.kind == gap));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_the_same_confirmed_private_tool_free_source_can_be_staged() {
        let bytes = turn(0, "q", "a");
        let (dir, _) = seed(&bytes);
        let records = dir.path();
        assert!(Continuation::load(records, FIRST, 11435, MODEL).is_err());
        assert!(Continuation::load(records, FIRST, 11434, "foreign").is_err());
        let plan = Continuation::load(records, FIRST, 11434, MODEL).unwrap();
        let home = tempfile::tempdir().unwrap();
        fs::create_dir(home.path().join("history")).unwrap();
        let path = records.join(format!("{FIRST}.jsonl"));
        fs::write(&path, bytes.replace("\"a\"", "\"b\"")).unwrap();
        assert_eq!(plan.stage(records, home.path()), Err(Fault::Changed));
        fs::write(&path, &bytes).unwrap();
        let receipt = path.with_extension("review");
        let header = fs::read_to_string(&receipt).unwrap();
        fs::write(&receipt, format!("{}\n", header.lines().next().unwrap())).unwrap();
        assert_eq!(plan.verify(records), Err(Fault::Busy));

        for bytes in [
            bytes.replacen("19.8.1", "19.8.2", 1),
            bytes.replace("19.8.1", "19.8.3"),
            bytes.replace(
                r#""version":"19.8.1","wire""#,
                r#""version":"19.8.2","wire""#,
            ),
        ] {
            let (dir, _) = seed(&bytes);
            assert!(Continuation::load(dir.path(), FIRST, 11434, MODEL).is_err());
        }

        // A matching receipt hash alone cannot authorize unknown OMP state.
        for (old, new) in [
            ("\"tools\":[]", "\"tools\":[\"write\"]"),
            ("\"tools\":[]", "\"tools\":[],\"extra\":true"),
            ("\"session_exit\"", "\"unexpected\""),
            ("\"role\":\"assistant\"", "\"role\":\"system\""),
            ("\"provider\":\"cataly-local\"", "\"provider\":\"foreign\""),
            ("\"type\":\"text\"", "\"type\":\"toolCall\""),
            ("\"stopReason\":\"stop\"", "\"stopReason\":\"aborted\""),
            (
                "\"resolvedModelIsFallback\":false",
                "\"resolvedModelIsFallback\":true",
            ),
            (
                "\"attribution\":\"user\"",
                "\"attribution\":\"user\",\"state\":{}",
            ),
        ] {
            let (dir, _) = seed(&bytes.replace(old, new));
            assert!(
                Continuation::load(dir.path(), FIRST, 11434, MODEL).is_err(),
                "{new}"
            );
        }
    }

    #[test]
    fn partial_or_foreign_completion_never_confirms() {
        let session = "a1b2c3d4-0000-4000-8000-000000000000";
        let mut bytes = line(&LocalReviewV1 {
            session,
            revision: 2,
            bundle: [7; 32],
            target: [9; 32],
            source: None,
        })
        .unwrap();
        let n = bytes.len();
        bytes.extend(
            line(&End {
                session,
                started: true,
                confirmed: true,
                cause: None,
                history: None,
                archive_failed: false,
                missing_from: None,
            })
            .unwrap(),
        );
        for cut in 0..bytes.len() {
            assert!(!matches!(parse(&bytes[..cut]), Ok((_, Some(_)))));
        }
        assert!(parse(&bytes).unwrap().1.unwrap().confirmed);
        bytes.truncate(n);
        assert!(parse(&bytes).unwrap().1.is_none());
        bytes.extend(
            line(&End {
                session: "foreign",
                started: true,
                confirmed: true,
                cause: None,
                history: None,
                archive_failed: false,
                missing_from: None,
            })
            .unwrap(),
        );
        assert!(parse(&bytes).is_err());
    }

    #[test]
    fn omissions_require_an_incomplete_started_turn_and_a_bounded_offset() {
        let session = "a1b2c3d4-0000-4000-8000-000000000000";
        let mut bytes = line(&LocalReviewV1 {
            session,
            revision: 2,
            bundle: [7; 32],
            target: [9; 32],
            source: None,
        })
        .unwrap();
        let header_len = bytes.len();
        let mut accepts = |end: &End<'_>| {
            bytes.truncate(header_len);
            bytes.extend(line(end).unwrap());
            matches!(parse(&bytes), Ok((_, Some(_))))
        };
        let mut end = End {
            session,
            started: true,
            cause: Some(Fault::TooLarge),
            confirmed: false,
            history: None,
            archive_failed: false,
            missing_from: Some(0),
        };
        assert!(accepts(&end));
        end.missing_from = Some(cataly_protocol::MAX_TEXT as u64);
        assert!(accepts(&end));
        end.missing_from = Some(cataly_protocol::MAX_TEXT as u64 + 1);
        assert!(!accepts(&end));
        end.missing_from = Some(8);
        end.started = false;
        assert!(!accepts(&end));
        end.missing_from = None;
        end.archive_failed = true;
        assert!(!accepts(&end));
        end.started = true;
        end.cause = None;
        end.confirmed = true;
        end.history = Some([4; 32]);
        assert!(!accepts(&end));
        end.archive_failed = false;
        end.history = None;
        end.missing_from = Some(8);
        assert!(!accepts(&end));
    }
}
