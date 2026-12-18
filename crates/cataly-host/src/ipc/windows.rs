//! A trusted GUI connection multiplexes views, not principals. Connection
//! sequence numbers are also non-reusable window and snapshot generations.
use crate::probe::local::history;
use cataly_core::text::Document;
use cataly_protocol::{self as wire, Fault, Reply, Request, TextBlock, TextQuery, TextSource};
use std::path::Path;
use std::rc::Rc;

struct Pinned {
    id: u64,
    snapshot: Rc<Snapshot>,
}

struct Directory {
    id: u64,
    path: String,
    catalog: Rc<history::Catalog>,
}

enum Snapshot {
    Text {
        identity: history::Identity,
        text: Document<String>,
        blocks: Vec<TextBlock>,
    },
    Excerpts(history::Excerpts),
}

impl Snapshot {
    fn load<T>(
        views: &[View<T>],
        source: history::Source<'_>,
        excerpts: bool,
    ) -> Result<Rc<Self>, Fault> {
        // Never upgrade a partial projection to a complete transcript on a
        // cache hit. Both modes still verify the private file before lookup.
        for pin in views.iter().filter_map(|v| v.transcript.as_ref()) {
            let identity = match pin.snapshot.as_ref() {
                Self::Text { identity, .. } if !excerpts => identity,
                Self::Excerpts(data) if excerpts => &data.identity,
                _ => continue,
            };
            if source.matches(identity) {
                return Ok(Rc::clone(&pin.snapshot));
            }
        }
        if excerpts {
            return Ok(Rc::new(Self::Excerpts(source.excerpts()?)));
        }

        let original = source.parse()?;
        let mut offset = 0;
        let mut blocks = Vec::with_capacity(original.blocks.len());
        let text = Document::from_blocks(original.blocks.into_iter().map(|block| {
            let start = offset;
            offset += block.text.len() as u64;
            blocks.push(TextBlock {
                id: block.id,
                user: block.user,
                start,
                end: offset,
            });
            block.text
        }))
        .ok_or(Fault::TooLarge)?;
        Ok(Rc::new(Self::Text {
            identity: original.identity,
            text,
            blocks,
        }))
    }

    fn reply(&self, document: u64) -> Reply {
        match self {
            Self::Text {
                identity,
                text,
                blocks,
            } => Reply::Transcript {
                document,
                session: identity.session.clone(),
                leaf: identity.leaf.clone(),
                digest: identity.digest,
                bytes: text.len(),
                blocks: blocks.len() as u32,
            },
            Self::Excerpts(data) => Reply::Excerpts {
                document,
                session: data.identity.session.clone(),
                leaf: data.identity.leaf.clone(),
                digest: data.identity.digest,
                bytes: data.bytes,
                pieces: data.pieces.len() as u32,
                gaps: data.gaps,
                coverage: data.coverage,
            },
        }
    }

    fn excerpts(&self) -> Result<&history::Excerpts, Fault> {
        match self {
            Self::Excerpts(data) => Ok(data),
            Self::Text { .. } => Err(Fault::Changed),
        }
    }

    fn pieces(&self, document: u64, first: u32) -> Result<Reply, Fault> {
        let pieces = &self.excerpts()?.pieces;
        let page = pieces.get(first as usize..).ok_or(Fault::InvalidPath)?;
        let entries = page
            .iter()
            .take(wire::BLOCK_PAGE)
            .map(|piece| {
                Ok(wire::PieceInfo {
                    id: std::str::from_utf8(&piece.id)
                        .map_err(|_| Fault::Protocol)?
                        .to_owned(),
                    kind: piece.kind,
                    bytes: piece.text.len() as u64,
                })
            })
            .collect::<Result<_, Fault>>()?;
        Ok(Reply::Pieces {
            document,
            first,
            total: pieces.len() as u32,
            entries,
        })
    }
}

/// Inspect the same pinned snapshot as the desktop. Only explicit page and
/// copy commands print source text; JSON quoting keeps terminal escapes inert.
pub(crate) fn inspect(open: Request) -> std::io::Result<()> {
    use std::io::{self, BufRead, Read, Write};
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    enum Browse {
        BranchPage { first: u32 },
        Select { leaf: String },
        SelectExcerpts { leaf: String },
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    enum ExcerptQuery {
        Pieces { first: u32 },
        Read { index: u32, query: TextQuery },
    }
    enum Mode {
        Branches(u64, [u8; 32]),
        Text(u64),
        Excerpts(u64),
    }
    fn emit(out: &mut impl Write, reply: Reply) -> io::Result<()> {
        match &reply {
            Reply::Viewport { text, .. } => serde_json::to_writer(&mut *out, &(&reply, text))?,
            Reply::Preview {
                offset,
                total,
                text,
                ..
            } => serde_json::to_writer(&mut *out, &(offset, total, text))?,
            other => serde_json::to_writer(&mut *out, other)?,
        }
        writeln!(out)?;
        out.flush()
    }
    let mut views = Windows::<()>::new(wire::HostRole::Files);
    let mut out = io::stdout().lock();
    let head = views
        .dispatch(open, 1, |_, _, _| Err(Fault::Denied))
        .map_err(|e| io::Error::other(format!("{e:?}")))?;
    let mut mode = match &head {
        Reply::Branches {
            catalog, digest, ..
        } => Mode::Branches(*catalog, *digest),
        Reply::Transcript { document, .. } => Mode::Text(*document),
        Reply::Excerpts { document, .. } => Mode::Excerpts(*document),
        _ => return Err(io::ErrorKind::InvalidData.into()),
    };
    emit(&mut out, head)?;
    let mut input = io::stdin().lock();
    let mut line = Vec::new();
    for id in 2..=u64::MAX {
        line.clear();
        if input.by_ref().take(32769).read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if line.len() > 32768 || !line.ends_with(b"\n") {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let request = match mode {
            Mode::Branches(catalog, digest) => {
                match serde_json::from_slice(&line).map_err(|_| io::ErrorKind::InvalidData)? {
                    Browse::BranchPage { first } => Request::BranchPage { catalog, first },
                    Browse::SelectExcerpts { leaf } => Request::OpenBranchExcerpts {
                        catalog,
                        digest,
                        leaf,
                    },
                    Browse::Select { leaf } => Request::OpenBranch {
                        catalog,
                        digest,
                        leaf,
                    },
                }
            }
            Mode::Excerpts(document) => {
                match serde_json::from_slice(&line).map_err(|_| io::ErrorKind::InvalidData)? {
                    ExcerptQuery::Pieces { first } => Request::Pieces { document, first },
                    ExcerptQuery::Read { index, query } => Request::Text {
                        source: TextSource::Piece { document, index },
                        query,
                    },
                }
            }
            Mode::Text(document) => Request::Text {
                source: TextSource::Transcript { document },
                query: serde_json::from_slice(&line).map_err(|_| io::ErrorKind::InvalidData)?,
            },
        };
        let reply = views
            .dispatch(request, id, |_, _, _| Err(Fault::Denied))
            .unwrap_or_else(Reply::Error);
        match &reply {
            Reply::Transcript { document, .. } => mode = Mode::Text(*document),
            Reply::Excerpts { document, .. } => mode = Mode::Excerpts(*document),
            _ => {}
        }
        if matches!(reply, Reply::Transcript { .. } | Reply::Excerpts { .. }) {
            views.0[0].directory = None;
        }
        emit(&mut out, reply)?;
    }
    Ok(())
}

pub(crate) fn query_text<B: AsRef<str>>(
    id: u64,
    doc: &Document<B>,
    query: TextQuery,
) -> Result<Reply, Fault> {
    let backwards = matches!(query, TextQuery::FindPrevious { .. });
    let (offset, text) = match query {
        TextQuery::Find { from, ref query }
        | TextQuery::FindPrevious {
            before: from,
            ref query,
        } => {
            if !doc.is_boundary(from)
                || query.is_empty()
                || query.len() > 4096
                || query.contains('\0')
            {
                return Err(Fault::InvalidPath);
            }
            let found = if backwards {
                doc.find_previous(query, from)
            } else {
                doc.find(query, from)
            };
            return Ok(Reply::TextMatch {
                range: found.map(|r| (r.start, r.end)),
            });
        }
        TextQuery::Utf16Range {
            offset,
            bytes,
            location,
            length,
        } => {
            if bytes as usize > wire::TURN_PAGE {
                return Err(Fault::TooLarge);
            }
            let end = offset
                .checked_add(u64::from(bytes))
                .ok_or(Fault::InvalidPath)?;
            let stop = location.checked_add(length).ok_or(Fault::InvalidPath)?;
            let range = doc
                .utf16_range(offset..end, location..stop)
                .ok_or(Fault::InvalidPath)?;
            return Ok(Reply::TextRange {
                from: range.start,
                to: range.end,
            });
        }
        TextQuery::Copy { from, to } => {
            if to.saturating_sub(from) > wire::MAX_TEXT as u64 {
                return Err(Fault::TooLarge);
            }
            (from, doc.copy(from..to, wire::MAX_TEXT))
        }
        TextQuery::Page { from } => (from, doc.page(from, wire::TURN_PAGE)),
        TextQuery::PreviousPage { before } => {
            let text = doc
                .previous_page(before, wire::TURN_PAGE)
                .ok_or(Fault::InvalidPath)?;
            (before - text.len() as u64, Some(text))
        }
        TextQuery::Blocks { .. }
        | TextQuery::Locate { .. }
        | TextQuery::Viewport { .. }
        | TextQuery::PreviousViewport { .. } => return Err(Fault::Unsupported),
    };
    Ok(Reply::Preview {
        path: String::new(),
        offset,
        total: doc.len(),
        cursor: id,
        text: text.ok_or(Fault::InvalidPath)?,
    })
}

/// One nonempty transcript page with exactly the blocks it overlaps. Limits
/// are fixed before any text is copied: positions are binary searches over
/// the block table, and only the selected bytes and block rows are cloned.
fn viewport(
    cursor: u64,
    document: u64,
    text: &Document<String>,
    blocks: &[TextBlock],
    query: TextQuery,
) -> Result<Reply, Fault> {
    let total = text.len();
    let turn = wire::TURN_PAGE as u64;
    // The block table and document index are built from the same nonempty
    // blocks; a mismatch is a broken snapshot, never a client position error.
    let (offset, first, page) = match query {
        TextQuery::Viewport { at } => {
            if at >= total {
                return Err(Fault::InvalidPath);
            }
            let offset = (at.saturating_sub(3)..=at)
                .rev()
                .find(|&o| text.is_boundary(o))
                .ok_or(Fault::InvalidPath)?;
            let first = blocks.partition_point(|b| b.end <= offset);
            let last = first.saturating_add(wire::BLOCK_PAGE).min(blocks.len());
            let cap = last
                .checked_sub(1)
                .filter(|&l| l >= first)
                .and_then(|l| blocks.get(l))
                .ok_or(Fault::Protocol)?
                .end
                .min(offset.saturating_add(turn));
            let limit = cap
                .checked_sub(offset)
                .and_then(|n| usize::try_from(n).ok())
                .ok_or(Fault::Protocol)?;
            (
                offset,
                first,
                text.page(offset, limit).ok_or(Fault::Protocol)?,
            )
        }
        TextQuery::PreviousViewport { before } => {
            if before == 0 || !text.is_boundary(before) {
                return Err(Fault::InvalidPath);
            }
            let last = blocks.partition_point(|b| b.start < before);
            let floor = last.saturating_sub(wire::BLOCK_PAGE);
            let lower = blocks
                .get(floor)
                .filter(|_| floor < last)
                .ok_or(Fault::Protocol)?
                .start
                .max(before.saturating_sub(turn));
            let limit = before
                .checked_sub(lower)
                .and_then(|n| usize::try_from(n).ok())
                .ok_or(Fault::Protocol)?;
            let page = text.previous_page(before, limit).ok_or(Fault::Protocol)?;
            let offset = before - page.len() as u64;
            let skip = blocks[floor..last].partition_point(|b| b.end <= offset);
            (offset, floor + skip, page)
        }
        _ => return Err(Fault::Unsupported),
    };
    let end = offset + page.len() as u64;
    let rest = blocks.get(first..).ok_or(Fault::Protocol)?;
    let rest = &rest[..rest.len().min(wire::BLOCK_PAGE + 1)];
    let count = rest.partition_point(|b| b.start < end);
    let included = rest
        .get(..count)
        .filter(|s| !page.is_empty() && !s.is_empty() && s.len() <= wire::BLOCK_PAGE)
        .ok_or(Fault::Protocol)?;
    Ok(Reply::Viewport {
        document,
        cursor,
        offset,
        total,
        first: u32::try_from(first).map_err(|_| Fault::Protocol)?,
        blocks: included.to_vec(),
        text: page,
    })
}

#[derive(Default)]
struct View<T> {
    id: u64,
    data: T,
    transcript: Option<Pinned>,
    directory: Option<Directory>,
}

impl<T> View<T> {
    fn snapshot(&self, document: u64) -> Result<&Snapshot, Fault> {
        self.transcript
            .as_ref()
            .filter(|pin| pin.id == document)
            .map(|pin| pin.snapshot.as_ref())
            .ok_or(Fault::Changed)
    }
    fn directory(&self, catalog: u64) -> Result<&Directory, Fault> {
        self.directory
            .as_ref()
            .filter(|pin| pin.id == catalog)
            .ok_or(Fault::Changed)
    }
}

// Bind the role before unwrapping InWindow. Snapshot requests are handled
// here, before the role-specific action closure has a chance to deny them.
pub(crate) struct Windows<T>(Vec<View<T>>, wire::HostRole);

impl<T: Default> Windows<T> {
    pub(crate) fn new(role: wire::HostRole) -> Self {
        Self(vec![View::default()], role)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn views_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.0.iter_mut().map(|view| &mut view.data)
    }

    fn pin(
        &mut self,
        pos: usize,
        id: u64,
        source: history::Source<'_>,
        excerpts: bool,
    ) -> Result<Reply, Fault> {
        let snapshot = Snapshot::load(&self.0, source, excerpts)?;
        let reply = snapshot.reply(id);
        self.0[pos].transcript = Some(Pinned { id, snapshot });
        Ok(reply)
    }

    pub(crate) fn dispatch(
        &mut self,
        request: Request,
        id: u64,
        action: impl FnOnce(&mut T, u64, Request) -> Result<Reply, Fault>,
    ) -> Result<Reply, Fault> {
        let (window, request) = match request {
            Request::OpenWindow => {
                if self.0.len() >= wire::MAX_WINDOWS {
                    return Err(Fault::Capacity);
                }
                self.0.push(View {
                    id,
                    ..View::default()
                });
                return Ok(Reply::Window { window: id });
            }
            Request::CloseWindow { window } => {
                let pos = self
                    .0
                    .iter()
                    .position(|v| v.id == window)
                    .ok_or(Fault::Changed)?;
                self.0.swap_remove(pos);
                return Ok(Reply::WindowClosed { window });
            }
            Request::InWindow { window, request }
                if window != 0
                    && !matches!(
                        *request,
                        Request::InWindow { .. }
                            | Request::OpenWindow
                            | Request::CloseWindow { .. }
                    ) =>
            {
                (window, *request)
            }
            Request::InWindow { .. } => return Err(Fault::Denied),
            Request::WatchTurns
            | Request::ReadTurn { .. }
            | Request::StopTurn { .. }
            | Request::ResumeTurns
            | Request::Revoke
            | Request::PendingRecords => (self.0.first().ok_or(Fault::Changed)?.id, request),
            _ => (0, request),
        };
        let pos = self
            .0
            .iter()
            .position(|v| v.id == window)
            .ok_or(Fault::Changed)?;
        let excerpts = matches!(
            request,
            Request::OpenExcerpts { .. }
                | Request::OpenBranchExcerpts { .. }
                | Request::OpenReviewExcerpts { .. }
        );
        match request {
            Request::ListBranches { path } => {
                let source = history::Source::read(Path::new(&path), None)?;
                let cached = self
                    .0
                    .iter()
                    .filter_map(|v| v.directory.as_ref())
                    .find(|d| d.catalog.digest == source.digest());
                let catalog = match cached {
                    Some(d) => Rc::clone(&d.catalog),
                    None => Rc::new(source.catalog()?),
                };
                let reply = catalog.page(id, 0)?;
                self.0[pos].directory = Some(Directory { id, path, catalog });
                Ok(reply)
            }
            Request::BranchPage { catalog, first } => {
                self.0[pos].directory(catalog)?.catalog.page(catalog, first)
            }
            Request::CloseBranches { catalog } => {
                self.0[pos].directory(catalog)?;
                self.0[pos].directory = None;
                Ok(Reply::Released)
            }
            Request::OpenBranch {
                catalog,
                leaf,
                digest,
            }
            | Request::OpenBranchExcerpts {
                catalog,
                leaf,
                digest,
            } => {
                let pin = self.0[pos].directory(catalog)?;
                if pin.catalog.digest != digest {
                    return Err(Fault::Changed);
                }
                if !pin.catalog.contains(&leaf) {
                    return Err(Fault::Missing);
                }
                // Recheck ownership, permissions and bytes before even a shared
                // snapshot hit. A failed selection must not replace the old pin.
                let source = history::Source::read(Path::new(&pin.path), Some(&leaf))?;
                if source.digest() != digest {
                    return Err(Fault::Changed);
                }
                self.pin(pos, id, source, excerpts)
            }
            Request::OpenReviewTranscript { path } | Request::OpenReviewExcerpts { path } => {
                if self.1 != wire::HostRole::Files {
                    return Err(Fault::Denied);
                }
                // Revalidate even when another window has already pinned the
                // same transcript. Only replace this pin after every check.
                let source = crate::probe::local::review_source(Path::new(&path))?;
                self.pin(pos, id, source, excerpts)
            }
            Request::OpenTranscript { path, leaf } | Request::OpenExcerpts { path, leaf } => self
                .pin(
                    pos,
                    id,
                    history::Source::read(Path::new(&path), leaf.as_deref())?,
                    excerpts,
                ),
            Request::Pieces { document, first } => {
                self.0[pos].snapshot(document)?.pieces(document, first)
            }
            Request::Text {
                source: TextSource::Piece { document, index },
                query,
            } => {
                let data = self.0[pos].snapshot(document)?.excerpts()?;
                let piece = data.pieces.get(index as usize).ok_or(Fault::InvalidPath)?;
                if !piece.kind.visible() {
                    return Err(Fault::Denied);
                }
                let doc = Document::new(&[piece.text.as_str()]).ok_or(Fault::TooLarge)?;
                query_text(id, &doc, query)
            }
            Request::CloseTranscript { document } => {
                let pin = &mut self.0[pos].transcript;
                if pin.as_ref().is_none_or(|s| s.id != document) {
                    return Err(Fault::Changed);
                }
                *pin = None;
                Ok(Reply::Released)
            }
            Request::Text {
                source: TextSource::Transcript { document },
                query,
            } => {
                let Snapshot::Text { text, blocks, .. } = self.0[pos].snapshot(document)? else {
                    return Err(Fault::Changed);
                };
                if let TextQuery::Locate { at } = query {
                    let index = text.block_index(at).ok_or(Fault::InvalidPath)?;
                    return Ok(Reply::Located {
                        index: index as u32,
                        block: blocks.get(index).ok_or(Fault::Protocol)?.clone(),
                    });
                }
                if matches!(
                    query,
                    TextQuery::Viewport { .. } | TextQuery::PreviousViewport { .. }
                ) {
                    return viewport(id, document, text, blocks, query);
                }
                if let TextQuery::Blocks { first } = query {
                    let page = blocks.get(first as usize..).ok_or(Fault::InvalidPath)?;
                    return Ok(Reply::Blocks {
                        entries: page.iter().take(wire::BLOCK_PAGE).cloned().collect(),
                    });
                }
                query_text(id, text, query)
            }
            other => action(&mut self.0[pos].data, window, other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    const LINEAR: &str = r#"{"type":"title","v":1}
{"type":"session","version":3,"id":"synthetic"}
{"type":"message","id":"00000001","parentId":null,"message":{"role":"user","content":"one"}}
{"type":"message","id":"00000002","parentId":"00000001","message":{"role":"user","content":"two"}}
"#;

    fn source(dir: &Path, name: &str, body: &str) -> String {
        let path = dir.canonicalize().unwrap().join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        path.into_os_string().into_string().unwrap()
    }

    fn call(
        views: &mut Windows<()>,
        id: u64,
        window: u64,
        request: Request,
    ) -> Result<Reply, Fault> {
        let request = if window == 0 {
            request
        } else {
            Request::InWindow {
                window,
                request: Box::new(request),
            }
        };
        views.dispatch(request, id, |_, _, _| panic!("unexpected request"))
    }

    fn open(path: &str, leaf: Option<&str>) -> Request {
        Request::OpenTranscript {
            path: path.into(),
            leaf: leaf.map(str::to_owned),
        }
    }

    fn page(document: u64) -> Request {
        Request::Text {
            source: TextSource::Transcript { document },
            query: TextQuery::Page { from: 0 },
        }
    }

    fn transcript(contents: &[String]) -> String {
        let mut body = String::from(
            "{\"type\":\"title\",\"v\":1}\n{\"type\":\"session\",\"version\":3,\"id\":\"synthetic\"}\n",
        );
        for (i, content) in contents.iter().enumerate() {
            let parent = match i {
                0 => "null".to_owned(),
                _ => format!("\"{i:08}\""),
            };
            body += &format!(
                "{{\"type\":\"message\",\"id\":\"{:08}\",\"parentId\":{parent},\"message\":{{\"role\":\"user\",\"content\":{}}}}}\n",
                i + 1,
                serde_json::to_string(content).unwrap()
            );
        }
        body
    }

    type Viewport = (u64, u32, Vec<(u64, u64)>, String);

    fn viewport(
        views: &mut Windows<()>,
        id: u64,
        document: u64,
        query: TextQuery,
    ) -> Result<Viewport, Fault> {
        let request = Request::Text {
            source: TextSource::Transcript { document },
            query,
        };
        match call(views, id, 0, request)? {
            Reply::Viewport {
                document: pinned,
                cursor,
                offset,
                first,
                blocks,
                text,
                ..
            } => {
                assert_eq!((pinned, cursor), (document, id));
                let spans = blocks.iter().map(|b| (b.start, b.end)).collect();
                Ok((offset, first, spans, text))
            }
            other => panic!("unexpected reply {other:?}"),
        }
    }

    fn fixture() -> (tempfile::TempDir, Windows<()>) {
        let dir = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let mut views = Windows::new(wire::HostRole::Files);
        call(&mut views, 1, 0, Request::OpenWindow).unwrap();
        (dir, views)
    }

    #[test]
    fn same_bytes_and_resolved_tip_share_until_the_last_window_releases() {
        let (dir, mut views) = fixture();
        let a = source(dir.path(), "a.jsonl", LINEAR);
        let b = source(dir.path(), "b.jsonl", LINEAR);
        call(&mut views, 2, 0, open(&a, Some("00000002"))).unwrap();
        let weak = Rc::downgrade(&views.0[0].transcript.as_ref().unwrap().snapshot);
        assert!(matches!(
            call(&mut views, 3, 1, open(&b, None)),
            Ok(Reply::Transcript { document: 3, leaf, .. }) if leaf == "00000002"
        ));
        assert_eq!(weak.strong_count(), 2);
        assert!(matches!(
            call(&mut views, 4, 1, page(2)),
            Err(Fault::Changed)
        ));
        call(&mut views, 5, 0, Request::CloseTranscript { document: 2 }).unwrap();
        assert_eq!(weak.strong_count(), 1);
        fs::remove_file(b).unwrap();
        assert!(matches!(
            call(&mut views, 6, 1, page(3)),
            Ok(Reply::Preview { text, .. }) if text == "onetwo"
        ));
        call(&mut views, 7, 0, Request::CloseWindow { window: 1 }).unwrap();
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn replacement_and_failed_reopen_leave_other_generations_pinned() {
        let (dir, mut views) = fixture();
        let path = source(dir.path(), "session.jsonl", LINEAR);
        call(&mut views, 2, 0, open(&path, None)).unwrap();
        call(&mut views, 3, 1, open(&path, None)).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            call(&mut views, 4, 1, open(&path, None)),
            Err(Fault::Denied)
        ));
        assert!(matches!(
            call(&mut views, 5, 1, page(3)),
            Ok(Reply::Preview { text, .. }) if text == "onetwo"
        ));
        let newer = source(dir.path(), "new.jsonl", &LINEAR.replace("two", "six"));
        fs::rename(newer, &path).unwrap();
        call(&mut views, 6, 1, open(&path, None)).unwrap();
        assert!(matches!(
            call(&mut views, 7, 1, page(3)),
            Err(Fault::Changed)
        ));
        fs::write(&path, "incomplete").unwrap();
        assert!(matches!(
            call(&mut views, 8, 1, open(&path, None)),
            Err(Fault::Protocol)
        ));
        assert!(matches!(
            call(&mut views, 9, 1, page(6)),
            Ok(Reply::Preview { text, .. }) if text == "onesix"
        ));
        assert!(matches!(
            call(&mut views, 10, 0, page(2)),
            Ok(Reply::Preview { text, .. }) if text == "onetwo"
        ));
    }

    #[test]
    fn viewports_snap_forward_and_end_exactly_backwards() {
        let (dir, mut views) = fixture();
        let path = source(
            dir.path(),
            "utf8.jsonl",
            &transcript(&["one".into(), "가나".into()]),
        );
        call(&mut views, 2, 0, open(&path, None)).unwrap();
        let both = vec![(0, 3), (3, 9)];
        let mut ask = |id, query| viewport(&mut views, id, 2, query);
        assert_eq!(
            ask(3, TextQuery::Viewport { at: 0 }),
            Ok((0, 0, both.clone(), "one가나".into()))
        );
        assert_eq!(
            ask(4, TextQuery::Viewport { at: 4 }),
            Ok((3, 1, vec![(3, 9)], "가나".into()))
        );
        assert_eq!(
            ask(5, TextQuery::Viewport { at: 8 }),
            Ok((6, 1, vec![(3, 9)], "나".into()))
        );
        assert_eq!(
            ask(6, TextQuery::PreviousViewport { before: 9 }),
            Ok((0, 0, both.clone(), "one가나".into()))
        );
        assert_eq!(
            ask(7, TextQuery::PreviousViewport { before: 2 }),
            Ok((0, 0, vec![(0, 3)], "on".into()))
        );
        assert_eq!(
            ask(8, TextQuery::PreviousViewport { before: 6 }),
            Ok((0, 0, both, "one가".into()))
        );
        for query in [
            TextQuery::Viewport { at: 9 },
            TextQuery::Viewport { at: u64::MAX },
            TextQuery::PreviousViewport { before: 0 },
            TextQuery::PreviousViewport { before: 4 },
            TextQuery::PreviousViewport { before: 10 },
            TextQuery::PreviousViewport { before: u64::MAX },
        ] {
            assert_eq!(ask(9, query), Err(Fault::InvalidPath));
        }
        let piece = Document::new(&["x"]).unwrap();
        for query in [
            TextQuery::Viewport { at: 0 },
            TextQuery::PreviousViewport { before: 1 },
        ] {
            assert!(matches!(
                query_text(10, &piece, query),
                Err(Fault::Unsupported)
            ));
        }
    }

    #[test]
    fn viewports_stop_at_block_and_byte_limits() {
        let (dir, mut views) = fixture();
        let mut contents = vec!["ab".to_owned(); 200];
        contents.push("가".repeat(5462));
        let path = source(dir.path(), "large.jsonl", &transcript(&contents));
        call(&mut views, 2, 0, open(&path, None)).unwrap();
        let large = (400, 16786);
        let summary = |r: Result<Viewport, Fault>| {
            r.map(|(offset, first, spans, text)| {
                assert_eq!(spans.first().unwrap().0, 2 * first as u64);
                (
                    offset,
                    first,
                    spans.len(),
                    *spans.last().unwrap(),
                    text.len(),
                )
            })
        };
        let mut ask = |id, query| summary(viewport(&mut views, id, 2, query));
        assert_eq!(
            ask(3, TextQuery::Viewport { at: 1 }),
            Ok((1, 0, wire::BLOCK_PAGE, (254, 256), 255))
        );
        assert_eq!(
            ask(4, TextQuery::PreviousViewport { before: 400 }),
            Ok((144, 72, wire::BLOCK_PAGE, (398, 400), 256))
        );
        assert_eq!(
            ask(5, TextQuery::Viewport { at: 399 }),
            Ok((399, 199, 2, large, wire::TURN_PAGE))
        );
        assert_eq!(
            ask(6, TextQuery::Viewport { at: 401 }),
            Ok((400, 200, 1, large, wire::TURN_PAGE - 1))
        );
        assert_eq!(
            ask(7, TextQuery::Viewport { at: 16785 }),
            Ok((16783, 200, 1, large, 3))
        );
        assert_eq!(
            ask(8, TextQuery::PreviousViewport { before: 16786 }),
            Ok((403, 200, 1, large, wire::TURN_PAGE - 1))
        );
        assert_eq!(
            ask(9, TextQuery::PreviousViewport { before: 16785 }),
            Err(Fault::InvalidPath)
        );
    }

    #[test]
    fn interior_and_fork_cursors_never_supply_an_implicit_tip() {
        let (dir, mut views) = fixture();
        let path = source(dir.path(), "linear.jsonl", LINEAR);
        call(&mut views, 2, 0, open(&path, Some("00000001"))).unwrap();
        call(&mut views, 3, 1, open(&path, None)).unwrap();
        assert!(matches!(
            call(&mut views, 4, 0, page(2)),
            Ok(Reply::Preview { text, .. }) if text == "one"
        ));
        assert!(matches!(
            call(&mut views, 5, 1, page(3)),
            Ok(Reply::Preview { text, .. }) if text == "onetwo"
        ));

        let fork = format!(
            "{LINEAR}{}\n",
            r#"{"type":"custom","id":"00000003","parentId":"00000001"}"#
        );
        fs::write(&path, fork).unwrap();
        call(&mut views, 6, 0, open(&path, Some("00000002"))).unwrap();
        assert!(matches!(
            call(&mut views, 7, 1, open(&path, None)),
            Err(Fault::Protocol)
        ));
        call(&mut views, 8, 1, open(&path, Some("00000003"))).unwrap();
        assert!(matches!(
            call(&mut views, 9, 1, page(8)),
            Ok(Reply::Preview { text, .. }) if text == "one"
        ));
    }
}
