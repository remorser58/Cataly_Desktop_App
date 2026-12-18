//! One explicit, in-memory selection per project connection. A review is a
//! sequence of individually validated reads, not an atomic filesystem snapshot.
mod bundle;
mod diff;
#[cfg(target_os = "linux")]
pub(crate) mod edit;
#[cfg(target_os = "linux")]
pub(crate) mod snapshot;

use super::{Project, check_rel};
use cataly_protocol::{Fault, MAX_REVIEW_FILES, Reply, ReviewFile, ReviewSide};
use std::ffi::OsString;
use std::io::{self, BufRead, Read, Write};
use std::process::ExitCode;

type Capture = Result<String, Fault>;

enum Current {
    Same,
    Captured(Capture),
}

struct Item {
    path: String,
    before: Capture,
    after: Option<Current>,
    version: Option<rustix::fs::Stat>,
}

impl Item {
    fn after(&self) -> Option<&Capture> {
        self.after.as_ref().map(|current| match current {
            Current::Same => &self.before,
            Current::Captured(text) => text,
        })
    }

    fn summary(&self) -> ReviewFile {
        let size = |value: &Capture| value.as_ref().map(|s| s.len() as u64).map_err(|e| *e);
        ReviewFile {
            path: self.path.clone(),
            before: size(&self.before),
            after: self.after().map(size),
            changed: match &self.after {
                Some(Current::Same) => Some(false),
                Some(Current::Captured(Ok(_))) if self.before.is_ok() => Some(true),
                _ => None,
            },
        }
    }

    fn body(&self, side: ReviewSide) -> Capture {
        let before = || self.before.as_deref().map_err(|e| *e);
        let after = || {
            self.after()
                .ok_or(Fault::Changed)?
                .as_deref()
                .map_err(|e| *e)
        };
        match side {
            ReviewSide::Before => before().map(str::to_owned),
            ReviewSide::After => after().map(str::to_owned),
            ReviewSide::Diff => diff::render(before()?, after()?),
        }
    }
}

pub(super) struct Review {
    baseline: u64,
    revision: u64,
    items: Vec<Item>,
    prepared: Option<Prepared>,
}

struct Prepared {
    #[cfg(target_os = "linux")]
    editing: bool,
    indices: Vec<u32>,
    digest: [u8; 32],
}

pub(crate) fn recovery_name(attempt: &str, index: u32) -> String {
    format!(".cataly-{attempt}-{index}")
}

fn private(path: &str) -> bool {
    const REFERENCE: &str = "docs/reference/";
    // Darwin volumes can resolve a mixed-case spelling to the same directory.
    let reference = if cfg!(target_os = "macos") {
        path.get(..REFERENCE.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(REFERENCE))
    } else {
        path.starts_with(REFERENCE)
    };
    reference
        || path.split('/').any(|part| {
            part.starts_with('.')
                || part.eq_ignore_ascii_case("design.md")
                || part
                    .rsplit_once('.')
                    .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("pdf"))
        })
}

impl Review {
    fn manifest(&self) -> Reply {
        Reply::Review {
            baseline: self.baseline,
            revision: self.revision,
            files: self.items.iter().map(Item::summary).collect(),
        }
    }
}

impl Project {
    fn capture(&self, path: &str) -> Capture {
        self.read_checked(path, 0, None, true)
            .map(|(_, _, text)| text)
    }

    pub(crate) fn baseline(&mut self, paths: Vec<String>, id: u64) -> Result<Reply, Fault> {
        if paths.len() > MAX_REVIEW_FILES {
            return Err(Fault::Capacity);
        }
        if paths.is_empty() {
            return Err(Fault::InvalidPath);
        }
        for (index, path) in paths.iter().enumerate() {
            check_rel(path)?;
            if paths[..index].contains(path) {
                return Err(Fault::InvalidPath);
            }
        }
        self.verify()?;
        let items = paths
            .into_iter()
            .map(|path| Item {
                before: self.capture(&path),
                path,
                after: None,
                version: None,
            })
            .collect();
        self.verify()?;
        let review = Review {
            baseline: id,
            revision: id,
            items,
            prepared: None,
        };
        let reply = review.manifest();
        self.review = Some(review);
        Ok(reply)
    }

    pub(crate) fn compare(&mut self, baseline: u64, id: u64) -> Result<Reply, Fault> {
        if self.review.as_ref().is_none_or(|r| r.baseline != baseline) {
            return Err(Fault::Changed);
        }
        self.verify()?;
        let mut review = self.review.take().ok_or(Fault::Changed)?;
        for item in &mut review.items {
            // Release the old comparison before allocating its replacement.
            item.after = None;
            item.version = None;
            let after = self
                .read_checked(&item.path, 0, None, true)
                .map(|(stat, _, text)| {
                    item.version = Some(stat);
                    text
                });
            item.after = Some(if after.is_ok() && after == item.before {
                Current::Same
            } else {
                Current::Captured(after)
            });
        }
        self.verify()?;
        review.revision = id;
        review.prepared = None;
        let reply = review.manifest();
        self.review = Some(review);
        Ok(reply)
    }

    pub(crate) fn read_review(
        &self,
        revision: u64,
        index: u32,
        side: ReviewSide,
        id: u64,
    ) -> Result<Reply, Fault> {
        let review = self
            .review
            .as_ref()
            .filter(|r| r.revision == revision)
            .ok_or(Fault::Changed)?;
        let item = review.items.get(index as usize).ok_or(Fault::InvalidPath)?;
        self.verify()?;
        let text = item.body(side)?;
        Ok(Reply::Preview {
            path: item.path.clone(),
            offset: 0,
            total: text.len() as u64,
            cursor: id,
            text,
        })
    }

    fn check_selection(&self, review: &Review, indices: &[u32]) -> Result<(), Fault> {
        for &i in indices {
            let item = &review.items[i as usize];
            let stat = item.version.as_ref().ok_or(Fault::Changed)?;
            let (_, _, text) = self
                .read_checked(&item.path, 0, Some(stat), true)
                .map_err(|_| Fault::Changed)?;
            if item.after().and_then(|c| c.as_ref().ok()) != Some(&text) {
                return Err(Fault::Changed);
            }
        }
        Ok(())
    }

    pub(crate) fn prepare_review(
        &mut self,
        revision: u64,
        indices: Vec<u32>,
        instruction: &str,
    ) -> Result<Reply, Fault> {
        let review = self
            .review
            .as_mut()
            .filter(|r| r.revision == revision && r.baseline != revision)
            .ok_or(Fault::Changed)?;
        review.prepared = None;
        if indices.is_empty() || indices.len() > review.items.len() {
            return Err(Fault::InvalidPath);
        }
        for (pos, &index) in indices.iter().enumerate() {
            if indices[..pos].contains(&index) {
                return Err(Fault::InvalidPath);
            }
            let item = review.items.get(index as usize).ok_or(Fault::InvalidPath)?;
            if private(&item.path) || matches!(item.after, Some(Current::Same)) {
                return Err(Fault::Denied);
            }
        }
        let text = bundle::encode(revision, instruction, &indices, |index| {
            let item = &review.items[index as usize];
            Ok((item.path.as_str(), item.body(ReviewSide::Diff)?))
        })?;
        let digest = cataly_protocol::review_digest(text.as_bytes());
        let review = self.review.as_ref().ok_or(Fault::Changed)?;
        self.check_selection(review, &indices)?;
        self.review.as_mut().ok_or(Fault::Changed)?.prepared = Some(Prepared {
            indices,
            digest,
            #[cfg(target_os = "linux")]
            editing: false,
        });
        Ok(Reply::ReviewBundle {
            revision,
            bytes: text.len() as u64,
            sha256: digest,
            text,
        })
    }

    pub(crate) fn verify_review(&self, revision: u64, sha256: [u8; 32]) -> Result<Reply, Fault> {
        let review = self
            .review
            .as_ref()
            .filter(|r| r.revision == revision)
            .ok_or(Fault::Changed)?;
        let prepared = review
            .prepared
            .as_ref()
            .filter(|p| p.digest == sha256)
            .ok_or(Fault::Changed)?;
        self.check_selection(review, &prepared.indices)?;
        Ok(Reply::Verified)
    }

    pub(crate) fn release_review(&mut self, baseline: u64) -> Result<Reply, Fault> {
        if self.review.as_ref().is_none_or(|r| r.baseline != baseline) {
            return Err(Fault::Changed);
        }
        self.review = None;
        Ok(Reply::Released)
    }
}

#[cfg(target_os = "linux")]
impl Project {
    pub(crate) fn root(&self) -> &str {
        &self.root
    }

    fn pinned_root(&self) -> Result<Project, Fault> {
        Ok(Project {
            fd: self.fd.try_clone().map_err(|_| Fault::Unavailable)?,
            root: self.root.clone(),
            selected: None,
            review: None,
            listing: None,
        })
    }

    // Move, never clone, the reviewed before/after material. The browser
    // retains its page cursor and may start a new baseline independently.
    pub(crate) fn detach_review(&mut self) -> Result<Project, Fault> {
        let mut project = self.pinned_root()?;
        project.review = self.review.take();
        Ok(project)
    }
}

// Only Local has a model destination. Comparison and packaging need neither
// an engine nor an account, and nothing is executed in the selected project.
pub(crate) enum Mode {
    Compare,
    Bundle,
    #[cfg(target_os = "linux")]
    Local(crate::probe::local::Target),
}
pub(crate) fn cli(
    root: Option<OsString>,
    paths: impl Iterator<Item = OsString>,
    mode: Mode,
) -> ExitCode {
    match run(root, paths, mode) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(2),
        Err(error) => {
            eprintln!("review: {error:?}");
            ExitCode::from(2)
        }
    }
}

/// Writes `value` as one compact JSON line. Wrap stdout in `BufWriter` to batch syscalls.
fn emit(out: &mut impl Write, value: &impl serde::Serialize) -> Result<(), Fault> {
    serde_json::to_writer(&mut *out, value).map_err(|_| Fault::Unavailable)?;
    out.write_all(b"\n").map_err(|_| Fault::Unavailable)
}

fn run(
    root: Option<OsString>,
    paths: impl Iterator<Item = OsString>,
    mode: Mode,
) -> Result<bool, Fault> {
    let root = root
        .as_deref()
        .and_then(|s| s.to_str())
        .ok_or(Fault::InvalidPath)?;
    let paths = paths
        .take(MAX_REVIEW_FILES + 1)
        .map(|s| s.into_string().map_err(|_| Fault::InvalidPath))
        .collect::<Result<Vec<_>, _>>()?;
    let mut project = Project::open(root)?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    emit(&mut out, &project.baseline(paths, 1)?)?;
    out.flush().map_err(|_| Fault::Unavailable)?;
    eprintln!("파일을 수정한 뒤 compare를 입력하세요. 다른 입력은 비교하지 않고 종료합니다.");
    let mut input = String::new();
    io::stdin()
        .lock()
        .take(10)
        .read_line(&mut input)
        .map_err(|_| Fault::Denied)?;
    if !matches!(input.as_str(), "compare\n" | "compare\r\n") {
        return Err(Fault::Denied);
    }
    let manifest = project.compare(1, 2)?;
    emit(&mut out, &manifest)?;
    if !matches!(mode, Mode::Compare) {
        out.flush().map_err(|_| Fault::Unavailable)?;
        return inspect_bundle(&mut project, &mut out, mode);
    }
    let Reply::Review { files, .. } = manifest else {
        unreachable!()
    };
    let mut complete = true;
    for (index, file) in files.iter().enumerate() {
        match file.changed {
            None => complete = false,
            Some(false) => continue,
            Some(true) => {
                let patch = project
                    .read_review(2, index as u32, ReviewSide::Diff, 3 + index as u64)
                    .map(|reply| {
                        let Reply::Preview { text, .. } = reply else {
                            unreachable!()
                        };
                        text
                    });
                complete &= patch.is_ok();
                emit(&mut out, &(index, patch))?;
            }
        }
    }
    out.flush().map_err(|_| Fault::Unavailable)?;
    Ok(complete)
}

fn inspect_bundle(project: &mut Project, out: &mut impl Write, _mode: Mode) -> Result<bool, Fault> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Selection {
        instruction: String,
        indices: Vec<u32>,
    }

    eprintln!(r#"로컬 검토 대상 입력 예: {{"indices":[0],"instruction":"변경점을 검토해 줘"}}"#);
    let mut input = String::new();
    let mut stdin = io::stdin().lock();
    (&mut stdin)
        .take(32 * 1024)
        .read_line(&mut input)
        .map_err(|_| Fault::InvalidPath)?;
    if !input.ends_with('\n') || !input.trim_start().starts_with('{') {
        return Err(Fault::InvalidPath);
    }
    let selected: Selection = serde_json::from_str(&input).map_err(|_| Fault::InvalidPath)?;
    let reply = project.prepare_review(2, selected.indices, &selected.instruction)?;
    let Reply::ReviewBundle { text, sha256, .. } = &reply else {
        unreachable!()
    };
    emit(out, &reply)?;
    writeln!(out, "{text}")
        .and_then(|_| out.flush())
        .map_err(|_| Fault::Unavailable)?;
    #[cfg(target_os = "linux")]
    if let Mode::Local(target) = _mode {
        drop(stdin);
        let answer = target.review(project, 2, *sha256, text)?;
        emit(out, &answer)?;
        out.flush().map_err(|_| Fault::Unavailable)?;
        return Ok(true);
    }
    eprintln!("선택한 파일을 다시 대조하려면 verify를 입력하세요. 외부 전송은 없습니다.");
    input.clear();
    stdin
        .take(10)
        .read_line(&mut input)
        .map_err(|_| Fault::Denied)?;
    if !matches!(input.as_str(), "verify\n" | "verify\r\n") {
        return Err(Fault::Denied);
    }
    emit(out, &project.verify_review(2, *sha256)?)?;
    out.flush().map_err(|_| Fault::Unavailable)?;
    Ok(true)
}

#[cfg(test)]
mod output_tests {
    use super::*;

    #[test]
    fn newline_only_failure_propagates() {
        let mut buf = [0u8; 3];
        let mut w: &mut [u8] = &mut buf;
        assert!(matches!(emit(&mut w, &"x"), Err(Fault::Unavailable)));
        assert_eq!(&buf, b"\"x\"");
    }

    #[test]
    fn esc_is_escaped() {
        let mut out = Vec::new();
        assert!(emit(&mut out, &"a\u{1b}b").is_ok());
        assert_eq!(out, b"\"a\\u001bb\"\n");
    }
}
