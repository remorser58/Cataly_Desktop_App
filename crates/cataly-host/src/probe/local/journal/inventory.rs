//! Read evidence only. A known rejection is resolved, not a successful action.
use super::super::{apply_record, check::journal as check, history};
use super::{Archive, storage};
use crate::project::unchanged;
use cataly_core::valid_session;
use cataly_protocol::{
    Fault, RecordDetail, RecordEvidence, RecordKind, RecordState, RecoveryRecord,
};
use rustix::fs::Dir;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Write};
use std::path::Path;

// Count all entries, including ignored history files, so a directory full of
// unrelated names cannot force an unbounded scan or a partial clean report.
pub(in crate::probe::local) const MAX_SCAN: usize = 1024;

const MAX_BYTES: usize = 256 << 20;

pub(crate) struct RecoveryRow {
    pub(crate) record: RecoveryRecord,
    evidence: Option<RecordEvidence>,
}

// Keep evidence attached during sorting, without enlarging the local admission
// or backup inventory. Only the standalone recovery role requests details.
enum Rows<'a> {
    Summary(&'a mut Vec<RecoveryRecord>),
    Detailed(&'a mut Vec<RecoveryRow>),
}

fn review(
    session: &str,
    data: &[u8],
    with_history: Option<bool>,
    archives: &mut BTreeMap<String, Archive>,
    detailed: bool,
) -> io::Result<(RecordState, bool, Option<RecordEvidence>)> {
    let (header, end) = super::parse(data)?;
    if header.session != session
        || (with_history.is_some()
            && end
                .as_ref()
                .is_some_and(|e| !e.confirmed && e.history.is_some()))
    {
        return Err(ErrorKind::InvalidData.into());
    }
    let evidence = detailed.then(|| RecordEvidence::Review {
        revision: header.revision,
        bundle: header.bundle,
        target: header.target,
        missing_from: end.as_ref().and_then(|e| e.missing_from),
    });
    let history = end.as_ref().filter(|e| e.confirmed).and_then(|e| e.history);
    if let (Some(enabled), Some(digest)) = (with_history, history)
        && (!enabled
            || archives
                .insert(session.to_owned(), Archive::new(header, digest, data))
                .is_some())
    {
        return Err(ErrorKind::InvalidData.into());
    }
    let state = match end {
        None => RecordState::Pending,
        Some(end) if end.archive_failed && end.confirmed => RecordState::ConfirmedStorageFailed,
        Some(end) if end.archive_failed => RecordState::StorageFailed,
        Some(end) if end.confirmed => RecordState::Confirmed,
        Some(end) if end.cause == Some(Fault::Storage) => RecordState::StorageFailed,
        Some(end) if end.cause == Some(Fault::Cleanup) => RecordState::CleanupFailed,
        Some(end) if !end.started => RecordState::NotSent,
        Some(_) => RecordState::Unknown,
    };
    Ok((state, history.is_some(), evidence))
}

fn kind_name(kind: RecordKind) -> &'static str {
    match kind {
        RecordKind::Review => "review",
        RecordKind::Apply => "apply",
        RecordKind::Check => "check",
    }
}

fn compare(record: &RecoveryRecord, session: &str, kind: RecordKind) -> Ordering {
    record
        .session
        .as_str()
        .cmp(session)
        .then_with(|| kind_name(record.kind).cmp(kind_name(kind)))
}

fn sort_records<T>(rows: &mut [T], record: impl Fn(&T) -> &RecoveryRecord) -> io::Result<()> {
    rows.sort_unstable_by(|a, b| {
        let b = record(b);
        compare(record(a), &b.session, b.kind)
    });
    // Multiple check paths must not supply conflicting evidence for one ID.
    if rows.windows(2).any(|pair| {
        let (a, b) = (record(&pair[0]), record(&pair[1]));
        a.session == b.session && a.kind == b.kind
    }) {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(())
}

fn inventory(dir: &Path) -> io::Result<(Vec<RecoveryRecord>, usize)> {
    let mut records = Vec::new();
    let scanned = scan(dir, None, Rows::Summary(&mut records), |_, _| Ok(()))?;
    Ok((records, scanned))
}

pub(super) fn snapshot(
    dir: &Path,
    with_history: bool,
    visit: impl FnMut(&str, &[u8]) -> io::Result<()>,
) -> io::Result<Vec<RecoveryRecord>> {
    let mut records = Vec::new();
    scan(dir, Some(with_history), Rows::Summary(&mut records), visit)?;
    Ok(records)
}

// None is the receipt-only policy: ignore unrelated names and never open history.
fn scan(
    dir: &Path,
    with_history: Option<bool>,
    mut rows: Rows<'_>,
    mut visit: impl FnMut(&str, &[u8]) -> io::Result<()>,
) -> io::Result<usize> {
    let strict = with_history.is_some();
    let detailed = matches!(rows, Rows::Detailed(_));
    let mut remaining = MAX_BYTES;
    let mut archives = BTreeMap::new();
    let mut histories = Vec::new();
    let path = dir.to_str().ok_or(ErrorKind::InvalidInput)?;
    let (fd, before) = storage::pin_dir(path)?;
    let mut entries = Dir::new(storage::directory_file(&fd, &before)?)?;
    let mut versions = Vec::new();
    let mut scanned = 0;
    while let Some(entry) = entries.read() {
        let entry = entry?;
        let raw = entry.file_name().to_bytes();
        if matches!(raw, b"." | b"..") {
            continue;
        }
        scanned += 1;
        if scanned > MAX_SCAN {
            return Err(ErrorKind::FileTooLarge.into());
        }
        let (kind, limit) = if raw.ends_with(b".review") {
            (RecordKind::Review, super::LIMIT)
        } else if raw.ends_with(b".apply") {
            (RecordKind::Apply, apply_record::LIMIT)
        } else if raw.ends_with(b".check") {
            (RecordKind::Check, check::LIMIT)
        } else if !strict {
            continue;
        } else if with_history == Some(true) && raw.ends_with(b".jsonl") {
            let name = std::str::from_utf8(raw).map_err(|_| ErrorKind::InvalidData)?;
            histories.push(name.to_owned());
            continue;
        } else if raw.ends_with(b".jsonl") {
            return Err(ErrorKind::InvalidData.into());
        } else {
            // Never silently discard extra files such as Finder metadata.
            return Err(ErrorKind::Unsupported.into());
        };
        let name = entry
            .file_name()
            .to_str()
            .map_err(|_| ErrorKind::InvalidData)?;
        let (stem, _) = name.rsplit_once('.').ok_or(ErrorKind::InvalidData)?;
        let read = storage::read_at(&fd, name, limit.min(remaining));
        let (session, state, archived, evidence) = match read {
            Ok((data, version)) => {
                let (id, state, archived, evidence) = match kind {
                    RecordKind::Review => {
                        let (state, archived, evidence) =
                            review(stem, &data, with_history, &mut archives, detailed)?;
                        (stem, state, archived, evidence)
                    }
                    RecordKind::Apply => {
                        let (state, evidence) =
                            apply_record::inventory(Path::new(name), &data, detailed)?;
                        (stem, state, false, evidence)
                    }
                    RecordKind::Check => {
                        // Check paths are user-selected. Only the body identifies the session.
                        let (id, manifest, state) = check::parse(&data)?;
                        let evidence = detailed.then_some(RecordEvidence::Check { manifest });
                        (id, state, false, evidence)
                    }
                };
                if strict {
                    remaining -= data.len();
                    storage::check_at(&fd, name, &version)?;
                    visit(name, &data)?;
                }
                versions.push((name.to_owned(), version));
                (id.to_owned(), state, archived, evidence)
            }
            Err(e) if !strict && e.kind() == ErrorKind::WouldBlock && valid_session(stem) => {
                (stem.to_owned(), RecordState::Busy, false, None)
            }
            Err(e) => return Err(e),
        };
        let record = RecoveryRecord {
            session,
            kind,
            state,
            archived,
        };
        match &mut rows {
            Rows::Summary(records) => records.push(record),
            Rows::Detailed(records) => records.push(RecoveryRow { record, evidence }),
        }
    }
    // Match both ways, independently of readdir order. Never open an orphan.
    if histories.len() != archives.len() {
        return Err(ErrorKind::InvalidData.into());
    }
    for name in histories {
        let session = name.strip_suffix(".jsonl").ok_or(ErrorKind::InvalidData)?;
        let archive = archives.get(session).ok_or(ErrorKind::InvalidData)?;
        let (bytes, version) = storage::read_at(&fd, &name, history::MAX_TOTAL.min(remaining))?;
        remaining -= bytes.len();
        super::verified_history(&bytes, session, archive.clone(), |id| {
            archives.get(id).cloned().ok_or(Fault::Missing)
        })
        .map_err(|_| ErrorKind::InvalidData)?;
        storage::check_at(&fd, &name, &version)?;
        visit(&name, &bytes)?;
        versions.push((name, version));
    }
    // Check for changes during the scan before exposing any results. A busy
    // writer never supplied bytes and can only contribute an unresolved ID.
    for (name, version) in versions {
        storage::check_at(&fd, &name, &version)?;
    }
    let (_, after) = storage::pin_dir(path)?;
    if !unchanged(&before, &after) {
        return Err(ErrorKind::InvalidData.into());
    }
    match rows {
        Rows::Summary(records) => sort_records(records, |record| record)?,
        Rows::Detailed(records) => sort_records(records, |row| &row.record)?,
    }
    Ok(scanned)
}

#[cfg(target_os = "linux")]
pub(in crate::probe::local) fn startup(dir: &Path) -> Result<(Vec<RecoveryRecord>, usize), Fault> {
    inventory(dir).map_err(|_| Fault::Storage)
}

pub(crate) fn recovery(dir: &Path) -> Result<Vec<RecoveryRow>, Fault> {
    let mut rows = Vec::new();
    scan(dir, None, Rows::Detailed(&mut rows), |_, _| Ok(())).map_err(|_| Fault::Storage)?;
    Ok(rows)
}

pub(crate) fn record_detail(
    rows: &[RecoveryRow],
    session: String,
    kind: RecordKind,
) -> Result<RecordDetail, Fault> {
    let index = rows
        .binary_search_by(|row| compare(&row.record, &session, kind))
        .map_err(|_| Fault::Missing)?;
    let row = &rows[index];
    Ok(RecordDetail {
        record: RecoveryRecord {
            session,
            ..row.record
        },
        evidence: row.evidence.clone().ok_or(Fault::Busy)?,
    })
}

pub(in crate::probe::local) fn unresolved(records: &[RecoveryRecord]) -> Vec<&str> {
    let mut ids: Vec<_> = records
        .iter()
        .filter(|record| record.state.unresolved())
        .map(|record| record.session.as_str())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

pub(crate) fn inspect_records(dir: &Path) -> io::Result<bool> {
    let (records, _) = inventory(dir)?;
    let mut out = io::stdout().lock();
    let mut resolved = true;
    for record in records {
        let session = record.session;
        let kind = kind_name(record.kind);
        resolved &= !record.state.unresolved();
        let state = match record.state {
            RecordState::Pending => "pending",
            RecordState::Busy => "busy",
            RecordState::Confirmed => "confirmed",
            RecordState::ConfirmedStorageFailed => "confirmed storage=failed",
            RecordState::NotSent => "not-sent",
            RecordState::StorageFailed => "storage-failed",
            RecordState::CleanupFailed => "cleanup-failed",
            RecordState::Unknown => "unknown",
            RecordState::Rejected => "rejected",
            RecordState::Failed => "failed",
            RecordState::Applied => "applied",
            RecordState::Exited(exit) => {
                writeln!(
                    out,
                    "session={session} kind={kind} state=observed retry=never exit={exit}"
                )?;
                continue;
            }
        };
        writeln!(
            out,
            "session={session} kind={kind} state={state} retry=never"
        )?;
    }
    out.flush()?;
    Ok(resolved)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions, Permissions};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    #[test]
    fn locked_review_and_apply_share_one_gate_entry() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
        let first = "0b9f6c1e-3d2a-4f5b-8c7d-1e2f3a4b5c6d";
        let last = "5e4d3c2b-1a09-4f8e-9d7c-6b5a4f3e2d1c";
        let busy = |session, kind| {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(dir.path().join(format!("{session}.{kind}")))
                .unwrap();
            file.lock().unwrap();
            file
        };
        let _apply = busy(last, "apply");
        let _review = busy(last, "review");
        assert!(snapshot(dir.path(), false, |_, _| panic!("busy receipt")).is_err());
        let torn = busy(first, "review");
        let rows = recovery(dir.path()).unwrap();
        assert_eq!(
            record_detail(&rows, last.into(), RecordKind::Review),
            Err(Fault::Busy)
        );
        let mut records: Vec<_> = rows.into_iter().map(|row| row.record).collect();
        records.reverse();
        assert_eq!(unresolved(&records), [first, last]);
        drop(torn);
        assert!(matches!(recovery(dir.path()), Err(Fault::Storage)));
    }

    #[test]
    fn custom_check_name_requires_a_readable_identity_and_uses_the_recorded_exit() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
        let id = "0b9f6c1e-3d2a-4f5b-8c7d-1e2f3a4b5c6d";
        let digest = [7u8; 32];
        let header = serde_json::json!({
            "state": "OfflineCheckV1", "session": id, "digest": digest,
        });
        let pending = storage::create(
            &dir.path().join("test.check"),
            format!("{header}\n").as_bytes(),
        )
        .unwrap();
        assert!(matches!(recovery(dir.path()), Err(Fault::Storage)));
        let end = serde_json::json!({"state": "Observed", "session": id, "exit": 23});
        pending.finish(format!("{end}\n").as_bytes()).unwrap();
        let rows = recovery(dir.path()).unwrap();
        assert_eq!(rows.len(), 1);
        let detail = record_detail(&rows, id.into(), RecordKind::Check).unwrap();
        assert_eq!(
            detail.record,
            RecoveryRecord {
                session: id.into(),
                kind: RecordKind::Check,
                state: RecordState::Exited(23),
                archived: false,
            }
        );
        assert_eq!(detail.evidence, RecordEvidence::Check { manifest: digest });
        assert!(unresolved(&[detail.record]).is_empty());
        let conflicting = storage::create(
            &dir.path().join("second.check"),
            format!("{header}\n").as_bytes(),
        )
        .unwrap();
        drop(conflicting);
        assert!(matches!(recovery(dir.path()), Err(Fault::Storage)));
    }

    #[test]
    fn snapshot_validates_history_before_visiting_and_rechecks_it_afterwards() {
        use cataly_protocol::review_digest;
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
        let session = "0b9f6c1e-3d2a-4f5b-8c7d-1e2f3a4b5c6d";
        let path = dir.path().join(format!("{session}.jsonl"));
        let bytes = [
            r#"{"type":"title","v":1}"#,
            &format!(r#"{{"type":"session","version":3,"id":"{session}"}}"#),
            r#"{"type":"message","id":"00000001","parentId":null,"message":{"role":"user","content":[{"type":"text","text":"input"}]}}"#,
            r#"{"type":"message","id":"00000002","parentId":"00000001","message":{"role":"assistant","content":[{"type":"text","text":"output"}],"stopReason":"stop"}}"#,
            "",
        ]
        .join("\n");
        drop(storage::create(&path, bytes.as_bytes()).unwrap());
        assert!(snapshot(dir.path(), true, |_, _| panic!("orphan")).is_err());
        let header = super::super::LocalReviewV1 {
            session,
            revision: 1,
            bundle: review_digest(b"input"),
            target: [1; 32],
            source: None,
        };
        let pending = storage::create(
            &dir.path().join(format!("{session}.review")),
            &super::super::line(&header).unwrap(),
        )
        .unwrap();
        let digest = review_digest(bytes.as_bytes());
        super::super::finish(pending, session, true, None, Some(digest), false, None).unwrap();
        let mut visited = Vec::new();
        snapshot(dir.path(), true, |name, data| {
            assert_eq!(data, fs::read(dir.path().join(name))?);
            visited.push(name.to_owned());
            Ok(())
        })
        .unwrap();
        visited.sort_unstable();
        assert_eq!(
            visited,
            [format!("{session}.jsonl"), format!("{session}.review")]
        );
        let changed = snapshot(dir.path(), true, |name, _| {
            if name.ends_with(".jsonl") {
                fs::write(&path, bytes.replace("output", "different"))?;
            }
            Ok(())
        });
        assert!(changed.is_err());
        let tampered = snapshot(dir.path(), true, |name, _| {
            assert!(!name.ends_with(".jsonl"));
            Ok(())
        });
        assert!(tampered.is_err());
    }

    #[test]
    fn archive_failure_keeps_confirmation_independent_and_fences_restart() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
        let session = "0b9f6c1e-3d2a-4f5b-8c7d-1e2f3a4b5c6d";
        let other = "5e4d3c2b-1a09-4f8e-9d7c-6b5a4f3e2d1c";
        for (id, cause, missing) in [
            (session, None, None),
            (other, Some(Fault::Cleanup), Some(3)),
        ] {
            let path = dir.path().join(format!("{id}.review"));
            let header = super::super::LocalReviewV1 {
                session: id,
                revision: 1,
                bundle: [0; 32],
                target: [1; 32],
                source: None,
            };
            let pending = storage::create(&path, &super::super::line(&header).unwrap()).unwrap();
            super::super::finish(pending, id, true, cause, None, true, missing).unwrap();
            let bytes = storage::read(&path, super::super::LIMIT).unwrap();
            let end = super::super::parse(&bytes).unwrap().1.unwrap();
            assert_eq!(end.cause, cause);
            assert_eq!(end.missing_from, missing);
            assert_eq!(super::super::recover(&path), Err(Fault::Storage));
        }
        let records = snapshot(dir.path(), false, |_, _| Ok(())).unwrap();
        assert_eq!(unresolved(&records), [session, other]);
        assert_eq!(records[0].state, RecordState::ConfirmedStorageFailed);
        assert_eq!(records[1].state, RecordState::StorageFailed);
        assert!(records.iter().all(|r| !r.archived));

        // A leftover untrusted file consumes admission capacity but cannot be
        // paired to a failed archive or published by a backup.
        fs::write(dir.path().join(format!("{session}.jsonl")), b"orphan").unwrap();
        assert!(snapshot(dir.path(), true, |_, _| Ok(())).is_err());
        assert_eq!(startup(dir.path()).unwrap(), (records, 3));
    }

    #[test]
    fn archived_is_only_a_confirmed_receipt_hint_not_a_history_read() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
        let session = "0b9f6c1e-3d2a-4f5b-8c7d-1e2f3a4b5c6d";
        let header = super::super::LocalReviewV1 {
            session,
            revision: 1,
            bundle: [0; 32],
            target: [1; 32],
            source: None,
        };
        let pending = storage::create(
            &dir.path().join(format!("{session}.review")),
            &super::super::line(&header).unwrap(),
        )
        .unwrap();
        super::super::finish(pending, session, true, None, Some([2; 32]), false, None).unwrap();
        assert!(snapshot(dir.path(), false, |_, _| panic!("history not enabled")).is_err());
        assert!(snapshot(dir.path(), true, |_, _| Ok(())).is_err());
        assert!(matches!(
            recovery(dir.path()).unwrap().as_slice(),
            [RecoveryRow {
                record: RecoveryRecord {
                    kind: RecordKind::Review,
                    state: RecordState::Confirmed,
                    archived: true,
                    ..
                },
                evidence: Some(RecordEvidence::Review { .. }),
            }]
        ));
    }
}
