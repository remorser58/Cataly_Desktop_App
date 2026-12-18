use std::io::{Error, ErrorKind, Result};
use std::path::Path;

use cataly_protocol::{Coverage, Fault, PieceKind, review_digest, valid_entry_id};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;

use crate::probe::receipt::storage;

pub(super) mod answer;
mod branch;
mod content;
mod continuation;

pub(crate) use branch::Catalog;
#[cfg(target_os = "linux")]
pub(super) use continuation::Continuation;
pub(super) use continuation::continued_answer;

const MAX_SOURCE: usize = 16 << 20;

pub(crate) struct Source<'a> {
    bytes: Vec<u8>,
    digest: [u8; 32],
    leaf: Option<&'a str>,
}

impl<'a> Source<'a> {
    /// Always pin and verify the current private file, even on a snapshot hit.
    pub(crate) fn read(path: &Path, leaf: Option<&'a str>) -> std::result::Result<Self, Fault> {
        Self::read_bounded(path, leaf, MAX_SOURCE)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn read_context(path: &Path, leaf: &'a str) -> std::result::Result<Self, Fault> {
        Self::read_bounded(path, Some(leaf), MAX_TOTAL)
    }

    fn read_bounded(
        path: &Path,
        leaf: Option<&'a str>,
        limit: usize,
    ) -> std::result::Result<Self, Fault> {
        if !path.is_absolute() || path.extension().is_none_or(|ext| ext != "jsonl") {
            return Err(Fault::InvalidPath);
        }
        if leaf.is_some_and(|id| !valid_entry_id(id)) {
            return Err(Fault::Protocol);
        }
        let bytes = storage::read(path, limit).map_err(|e| match e.kind() {
            ErrorKind::InvalidInput => Fault::InvalidPath,
            ErrorKind::NotFound => Fault::Missing,
            ErrorKind::PermissionDenied => Fault::Denied,
            ErrorKind::WouldBlock => Fault::Busy,
            _ => Fault::Storage,
        })?;
        Ok(Self {
            digest: review_digest(&bytes),
            bytes,
            leaf,
        })
    }

    /// Adopts archive bytes whose digest a review receipt already verified.
    /// Always the latest unique tip; receipts never select an interior leaf.
    pub(super) fn receipted(bytes: Vec<u8>, digest: [u8; 32]) -> Self {
        Self {
            bytes,
            digest,
            leaf: None,
        }
    }

    pub(crate) fn digest(&self) -> [u8; 32] {
        self.digest
    }

    pub(crate) fn catalog(self) -> std::result::Result<Catalog, Fault> {
        branch::catalog(self)
    }

    pub(crate) fn matches(&self, identity: &Identity) -> bool {
        self.digest == identity.digest
            && match self.leaf {
                Some(id) => id == identity.leaf,
                None => identity.unique_tip,
            }
    }

    pub(crate) fn parse(self) -> std::result::Result<Transcript, Fault> {
        branch::transcript(self)
    }

    pub(crate) fn excerpts(self) -> std::result::Result<Excerpts, Fault> {
        branch::excerpts(self)
    }
}

pub(crate) struct Identity {
    pub session: String,
    pub leaf: String,
    pub digest: [u8; 32],
    unique_tip: bool,
}

pub(crate) struct Transcript {
    pub identity: Identity,
    pub blocks: Vec<Block>,
}

pub(crate) struct Block {
    pub id: String,
    pub user: bool,
    pub text: String,
}

pub(crate) struct Excerpts {
    pub identity: Identity,
    pub coverage: Coverage,
    pub gaps: u32,
    pub bytes: u64,
    pub pieces: Vec<Piece>,
}

pub(crate) struct Piece {
    pub id: [u8; 8],
    pub kind: PieceKind,
    pub text: String,
}

pub(super) const MAX_TOTAL: usize = 4 << 20;
pub(super) const MAX_TURNS: usize = 32;
const MAX_LINE: usize = 1 << 20;
const MAX_RECORDS: usize = 128;

#[derive(Deserialize)]
struct Title<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    v: u64,
}

#[derive(Deserialize)]
struct Session<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    version: u64,
    id: &'a str,
}

#[derive(Deserialize)]
struct Entry<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    id: &'a str,
    #[serde(rename = "parentId", borrow, deserialize_with = "nullable")]
    parent: Option<&'a str>,
    #[serde(borrow)]
    message: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Message<'a> {
    role: &'a str,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Part<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    text: String,
}

#[derive(Clone, Copy)]
enum Stage {
    Setup,
    Asked,
    Answered,
}

/// Required-but-nullable: `deserialize_with` makes a missing key an error.
fn nullable<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<&'de str>, D::Error> {
    Option::<&'de str>::deserialize(d)
}

fn bad() -> Error {
    Error::from(ErrorKind::InvalidData)
}

/// Parses only JSON objects; derived visitors would otherwise accept positional arrays.
fn object<'a, T: Deserialize<'a>>(raw: &'a str) -> Result<T> {
    if !raw.starts_with('{') {
        return Err(bad());
    }
    serde_json::from_str(raw).map_err(|_| bad())
}

fn entries(
    bytes: &[u8],
    max_line: usize,
) -> Result<(&str, impl Iterator<Item = Result<Entry<'_>>>)> {
    let body = bytes.strip_suffix(b"\n").ok_or_else(bad)?;
    let mut lines = std::str::from_utf8(body)
        .map_err(|_| bad())?
        .split('\n')
        .map(move |line| {
            if line.len() > max_line || !line.ends_with('}') {
                return Err(bad());
            }
            Ok(line)
        });
    let title: Title = object(lines.next().ok_or_else(bad)??)?;
    let head: Session = object(lines.next().ok_or_else(bad)??)?;
    if title.kind != "title" || title.v != 1 || head.kind != "session" || head.version != 3 {
        return Err(bad());
    }
    Ok((head.id, lines.map(|line| object(line?))))
}

pub(super) fn extract(bytes: &[u8], session: &str, bundle: [u8; 32]) -> Result<String> {
    if bytes.len() > MAX_TOTAL {
        return Err(bad());
    }
    let (id, chain) = entries(bytes, MAX_LINE)?;
    if id != session {
        return Err(bad());
    }

    let mut ids = Vec::new();
    let mut stage = Stage::Setup;
    let mut answer = None;
    for entry in chain {
        let entry = entry?;
        if ids.len() == MAX_RECORDS - 2
            || !valid_entry_id(entry.id)
            || ids.contains(&entry.id)
            || entry.parent != ids.last().copied()
        {
            return Err(bad());
        }
        ids.push(entry.id);
        stage = match (stage, entry.kind) {
            (Stage::Setup, "model_change" | "thinking_level_change" | "custom") => Stage::Setup,
            (Stage::Setup, "message") => {
                user(entry.message, bundle)?;
                Stage::Asked
            }
            (Stage::Asked, "message") => {
                answer = Some(assistant(entry.message)?);
                Stage::Answered
            }
            (Stage::Answered, "custom") => Stage::Answered,
            _ => return Err(bad()),
        };
    }
    answer.ok_or_else(bad)
}

fn user(raw: Option<&RawValue>, bundle: [u8; 32]) -> Result<()> {
    let message: Message = object(raw.ok_or_else(bad)?.get())?;
    let content = message.content.ok_or_else(bad)?;
    if message.role != "user" {
        return Err(bad());
    }
    let [part]: [&RawValue; 1] = serde_json::from_str(content.get()).map_err(|_| bad())?;
    let part: Part = object(part.get())?;
    if part.kind != "text" || cataly_protocol::review_digest(part.text.as_bytes()) != bundle {
        return Err(bad());
    }
    Ok(())
}

fn assistant(raw: Option<&RawValue>) -> Result<String> {
    let raw = raw.ok_or_else(bad)?;
    let message: Message = object(raw.get())?;
    if message.role != "assistant" {
        return Err(bad());
    }
    answer::read_text(raw, answer::Source::Archive).map_err(|_| bad())
}

pub(super) fn reminder_workspace(reminder: &str) -> Option<&str> {
    const PREFIX: &str = "<system-reminder>\nToday: ";
    const SEPARATOR: &str = "; current working directory: '";
    const SUFFIX: &str = "'. Do not repeat this information in your reply.\n</system-reminder>";

    let (date, directory) = reminder
        .strip_prefix(PREFIX)?
        .strip_suffix(SUFFIX)?
        .split_once(SEPARATOR)?;
    (Path::new(directory).is_absolute()
        && date.len() == 10
        && date.bytes().enumerate().all(|(index, byte)| match index {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        }))
    .then_some(directory)
}

/// Called after the isolated writer is reaped; retain its original JSONL only
/// if both its input and final text match the live turn. No reconstruction.
#[cfg(target_os = "linux")]
pub(super) fn save(
    home: &std::path::Path,
    records: &std::path::Path,
    session: &str,
    bundle: [u8; 32],
    answer: &str,
) -> Result<[u8; 32]> {
    retain(home, records, session, None, |bytes| {
        if extract(bytes, session, bundle)? != answer {
            return Err(bad());
        }
        Ok(())
    })
}

#[cfg(target_os = "linux")]
fn retain(
    home: &Path,
    records: &Path,
    session: &str,
    expected_name: Option<&str>,
    validate: impl FnOnce(&[u8]) -> Result<()>,
) -> Result<[u8; 32]> {
    use std::{fs, io::Read, os::unix::fs::OpenOptionsExt};
    let directory = crate::project::open_local_dir(home.join("history").to_str().ok_or_else(bad)?)
        .map_err(|_| bad())?;
    let mut entries = fs::read_dir(crate::project::proc_path(&directory))?;
    let name = entries.next().ok_or_else(bad)??.file_name();
    if entries.next().is_some()
        || !name.as_encoded_bytes().ends_with(b".jsonl")
        || expected_name.is_some_and(|expected| name != expected)
    {
        return Err(bad());
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(std::path::Path::new(&crate::project::proc_path(&directory)).join(name))?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_TOTAL as u64 {
        return Err(bad());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize + 1);
    file.take(MAX_TOTAL as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != meta.len() {
        return Err(bad());
    }
    validate(&bytes)?;
    let digest = review_digest(&bytes);
    storage::create(&records.join(format!("{session}.jsonl")), &bytes)?;
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "s-1";
    const BUNDLE: &str = "번들\r\n본문";

    fn transcript(path: &Path, leaf: Option<&str>) -> std::result::Result<Transcript, Fault> {
        Source::read(path, leaf)?.parse()
    }

    fn lines() -> Vec<String> {
        [
            r#"{"type":"title","v":1,"title":"t","pad":"xx"}"#,
            r#"{"type":"session","version":3,"id":"s-1","cwd":"/x"}"#,
            r#"{"type":"model_change","id":"0000000a","parentId":null,"model":"m"}"#,
            r#"{"type":"message","id":"0000000b","parentId":"0000000a","message":{"role":"user","content":[{"type":"text","text":"\ubc88\ub4e4\r\n\ubcf8\ubb38"}]}}"#,
            r#"{"type":"message","id":"0000000c","parentId":"0000000b","message":{"role":"assistant","content":[{"type":"text","text":"\uac80\ud1a0\r\n\uc644\ub8cc"}],"stopReason":"stop"}}"#,
            r#"{"type":"custom","id":"0000000d","parentId":"0000000c","data":{}}"#,
        ]
        .map(String::from)
        .to_vec()
    }

    fn file(lines: &[String]) -> Vec<u8> {
        let mut out = lines.join("\n").into_bytes();
        out.push(b'\n');
        out
    }

    fn digest() -> [u8; 32] {
        cataly_protocol::review_digest(BUNDLE.as_bytes())
    }

    fn rejects(result: Result<String>) {
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
    }

    fn history(bytes: &[u8]) -> (tempfile::TempDir, tempfile::NamedTempFile) {
        use std::{io::Write, os::unix::fs::PermissionsExt};
        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut source = tempfile::Builder::new()
            .suffix(".jsonl")
            .tempfile_in(directory.path())
            .unwrap();
        source.write_all(bytes).unwrap();
        (directory, source)
    }

    #[test]
    fn unique_tip_includes_metadata_and_preserves_source_identity() {
        let bytes = file(&lines());
        let (_dir, source) = history(&bytes);
        let branch = transcript(source.path(), None).unwrap();
        assert_eq!(branch.identity.session, SESSION);
        assert_eq!(branch.identity.leaf, "0000000d");
        assert_eq!(branch.identity.digest, review_digest(&bytes));
        let [user, assistant] = branch.blocks.as_slice() else {
            panic!("expected one turn");
        };
        assert!(user.user);
        assert_eq!(user.id, "0000000b");
        assert_eq!(user.text, BUNDLE);
        assert!(!assistant.user);
        assert_eq!(assistant.id, "0000000c");
        assert_eq!(assistant.text, "검토\r\n완료");
    }

    #[test]
    fn forks_require_selection_and_do_not_leak_siblings() {
        let mut l = lines();
        l.push(r#"{"type":"message","id":"0000000e","parentId":"0000000b","message":{"role":"assistant","content":[{"type":"text","text":"다른"},{"type":"text","text":" 답변"}]}}"#.into());
        let bytes = file(&l);
        let (_dir, source) = history(&bytes);
        let path = source.path();
        assert!(transcript(path, None).is_err());
        assert!(transcript(path, Some("0000000f")).is_err());
        let branch = transcript(path, Some("0000000e")).unwrap();
        assert_eq!(branch.blocks.len(), 2);
        assert_eq!(branch.blocks[0].text, BUNDLE);
        assert_eq!(branch.blocks[1].text, "다른 답변");
        let previous = transcript(path, Some("0000000b")).unwrap();
        assert_eq!(previous.blocks.len(), 1);
        assert_eq!(previous.blocks[0].text, BUNDLE);
        rejects(extract(&bytes, SESSION, digest()));
    }

    #[test]
    fn broken_links_and_duplicates_invalidate_the_index() {
        for (id, parent) in [
            ("0000000e", "0000000f"),
            ("0000000e", "0000000e"),
            ("0000000b", "0000000d"),
        ] {
            let mut l = lines();
            l.push(format!(
                r#"{{"type":"custom","id":"{id}","parentId":"{parent}"}}"#
            ));
            let (_dir, source) = history(&file(&l));
            assert!(transcript(source.path(), Some("0000000d")).is_err());
        }
    }

    #[test]
    fn never_returns_a_partial_or_misattributed_message() {
        for message in [
            r#"{"role":"system","content":"secret"}"#,
            r#"{"role":"toolResult","content":[{"type":"text","text":"secret"}]}"#,
            r#"{"role":"system","role":"user","content":"secret"}"#,
            r#"{"role":"assistant","content":[{"type":"text","text":"partial"},{"type":"thinking","text":"secret"}]}"#,
            r#"{"role":"user","content":[["text","positional"]]}"#,
            r#"{"role":"user","content":"bad\u0000text"}"#,
            r#"{"role":"assistant","content":[]}"#,
        ] {
            let mut l = lines();
            l[4] = format!(
                r#"{{"type":"message","id":"0000000c","parentId":"0000000b","message":{message}}}"#
            );
            let (_dir, source) = history(&file(&l));
            assert!(transcript(source.path(), None).is_err());
        }
    }

    #[test]
    fn incomplete_tail_and_nonprivate_sources_fail_closed() {
        use std::os::unix::fs::PermissionsExt;
        let bytes = file(&lines());
        let (_dir, source) = history(&bytes[..bytes.len() - 1]);
        assert!(transcript(source.path(), None).is_err());
        let (_dir, source) = history(&bytes);
        std::fs::set_permissions(source.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(transcript(source.path(), None).is_err());
    }

    #[test]
    fn preserves_korean_crlf_from_escapes() {
        assert_eq!(
            extract(&file(&lines()), SESSION, digest()).unwrap(),
            "검토\r\n완료"
        );
    }

    #[test]
    fn rejects_missing_or_extra_final_lf() {
        let mut bytes = file(&lines());
        bytes.pop();
        rejects(extract(&bytes, SESSION, digest()));
        bytes.extend_from_slice(b"\n\n");
        rejects(extract(&bytes, SESSION, digest()));
    }

    #[test]
    fn rejects_truncation() {
        let bytes = file(&lines());
        rejects(extract(&bytes[..bytes.len() - 10], SESSION, digest()));
        rejects(extract(&file(&lines()[..4]), SESSION, digest()));
    }

    #[test]
    fn rejects_wrong_parent() {
        let mut l = lines();
        l[4] = l[4].replace(r#""parentId":"0000000b""#, r#""parentId":"0000000a""#);
        rejects(extract(&file(&l), SESSION, digest()));
    }

    #[test]
    fn rejects_wrong_session_or_bundle() {
        rejects(extract(&file(&lines()), "s-2", digest()));
        rejects(extract(&file(&lines()), SESSION, [0; 32]));
    }

    #[test]
    fn rejects_duplicate_id_or_key() {
        let mut l = lines();
        l[5] = l[5].replace(r#""id":"0000000d""#, r#""id":"0000000a""#);
        rejects(extract(&file(&l), SESSION, digest()));
        let mut l = lines();
        l[5] = l[5].replace(r#""id":"0000000d""#, r#""id":"0000000d","id":"0000000d""#);
        rejects(extract(&file(&l), SESSION, digest()));
    }
}
