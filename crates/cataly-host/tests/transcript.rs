#![cfg(any(target_os = "linux", target_os = "macos"))]

use cataly_protocol::{
    BLOCK_PAGE, Connection, Fault, HostLaunch, Reply, Request, TURN_PAGE, TextQuery, TextSource,
    review_digest,
};
use std::fmt::Write as _;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const HEADER: &str = r#"{"type":"title","v":1}
{"type":"session","version":3,"id":"synthetic-session"}
"#;

fn with_host(jsonl: &str, test: impl FnOnce(&mut Connection, &str)) {
    let dir = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(fs::canonicalize("/tmp").unwrap())
        .unwrap();
    let path = dir.path().join("session.jsonl");
    fs::write(&path, jsonl).unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();

    let mut host = HostLaunch::Files
        .spawn(Path::new(env!("CARGO_BIN_EXE_cataly-host")))
        .unwrap();
    test(&mut host.connection, path.to_str().unwrap());
    assert!(host.shutdown().unwrap().success());
}

fn text(document: u64, query: TextQuery) -> Request {
    Request::Text {
        source: TextSource::Transcript { document },
        query,
    }
}

fn native(offset: u64, bytes: u32, location: u32, length: u32) -> TextQuery {
    TextQuery::Utf16Range {
        offset,
        bytes,
        location,
        length,
    }
}

#[test]
fn partial_history_never_becomes_a_contiguous_transcript() {
    use cataly_protocol::{Coverage, PieceKind};

    let mut jsonl = String::from(HEADER);
    jsonl.push_str(r#"{"type":"message","id":"00000001","parentId":null,"message":{"role":"user","content":"start"}}
{"type":"message","id":"00000002","parentId":"00000001","message":{"role":"assistant","content":[{"type":"text","text":"앞\n\n[Session persistence truncated large content]"},{"type":"thinking","text":"CANARY"},{"type":"text","text":"뒤"}]}}
"#);
    with_host(&jsonl, |client, path| {
        let Reply::Excerpts {
            document,
            coverage: Coverage::Partial,
            bytes: 11,
            pieces: 5,
            gaps: 2,
            ..
        } = client
            .call(Request::OpenExcerpts {
                path: path.into(),
                leaf: None,
            })
            .unwrap()
        else {
            panic!("missing partial snapshot")
        };
        let read = |index, query| Request::Text {
            source: TextSource::Piece { document, index },
            query,
        };
        let page = || TextQuery::Page { from: 0 };
        assert!(matches!(
            client
                .call(Request::OpenTranscript {
                    path: path.into(),
                    leaf: None
                })
                .unwrap(),
            Reply::Error(Fault::Unsupported)
        ));
        assert!(matches!(
            client.call(text(document, page())).unwrap(),
            Reply::Error(Fault::Changed)
        ));
        let Reply::Pieces { entries, .. } =
            client.call(Request::Pieces { document, first: 1 }).unwrap()
        else {
            panic!("missing piece metadata")
        };
        assert!(entries.iter().map(|p| (p.kind, p.bytes)).eq([
            (PieceKind::Assistant, 3),
            (PieceKind::Truncated, 0),
            (PieceKind::Thinking, 0),
            (PieceKind::Assistant, 3)
        ]));
        for index in [2, 3] {
            for query in [
                page(),
                native(0, 0, 0, 0),
                TextQuery::Copy { from: 0, to: 1 },
                TextQuery::Find {
                    from: 0,
                    query: "CANARY".into(),
                },
            ] {
                assert!(matches!(
                    client.call(read(index, query)).unwrap(),
                    Reply::Error(Fault::Denied)
                ));
            }
        }
        assert!(matches!(
            client
                .call(read(1, TextQuery::Copy { from: 0, to: 6 }))
                .unwrap(),
            Reply::Error(Fault::InvalidPath)
        ));
        assert!(matches!(
            client
                .call(read(
                    1,
                    TextQuery::Find {
                        from: 0,
                        query: "앞뒤".into()
                    }
                ))
                .unwrap(),
            Reply::TextMatch { range: None }
        ));
        assert!(
            matches!(client.call(read(4,page())).unwrap(),Reply::Preview{text,..} if text=="뒤")
        );
        assert!(matches!(
            client.call(read(4, native(0, 3, 0, 1))).unwrap(),
            Reply::TextRange { from: 0, to: 3 }
        ));
        for query in [
            TextQuery::Viewport { at: 0 },
            TextQuery::PreviousViewport { before: 3 },
        ] {
            assert!(matches!(
                client.call(read(4, query)).unwrap(),
                Reply::Error(Fault::Unsupported)
            ));
        }
        let Reply::Window { window } = client.call(Request::OpenWindow).unwrap() else {
            panic!("missing window")
        };
        for request in [read(1, page()), Request::Pieces { document, first: 0 }] {
            assert!(matches!(
                client
                    .call(Request::InWindow {
                        window,
                        request: Box::new(request)
                    })
                    .unwrap(),
                Reply::Error(Fault::Changed)
            ));
        }
    });
}

#[test]
fn switching_view_of_the_same_file_invalidates_old_handles() {
    let mut jsonl = String::from(HEADER);
    writeln!(jsonl,r#"{{"type":"message","id":"00000001","parentId":null,"message":{{"role":"user","content":"same"}}}}"#).unwrap();
    with_host(&jsonl, |client, path| {
        let open = || Request::OpenTranscript {
            path: path.into(),
            leaf: None,
        };
        let Reply::Transcript {
            document: first, ..
        } = client.call(open()).unwrap()
        else {
            panic!("missing strict view")
        };
        let Reply::Excerpts {
            document,
            coverage: cataly_protocol::Coverage::TextOnly,
            ..
        } = client
            .call(Request::OpenExcerpts {
                path: path.into(),
                leaf: None,
            })
            .unwrap()
        else {
            panic!("missing pieces")
        };
        let page = || TextQuery::Page { from: 0 };
        assert!(matches!(
            client.call(text(first, page())).unwrap(),
            Reply::Error(Fault::Changed)
        ));
        assert!(
            matches!(client.call(open()).unwrap(),Reply::Transcript{document:next,..} if next!=first && next!=document)
        );
        for stale in [
            Request::Pieces { document, first: 0 },
            Request::Text {
                source: TextSource::Piece { document, index: 0 },
                query: page(),
            },
            Request::CloseTranscript { document },
        ] {
            assert!(matches!(
                client.call(stale).unwrap(),
                Reply::Error(Fault::Changed)
            ));
        }
    });
}

#[test]
fn fork_selection_preserves_raw_bytes_and_scopes_snapshots_to_one_window() {
    let mut jsonl = String::from(HEADER);
    jsonl.push_str(
        r#"{"type":"message","id":"00000001","parentId":null,"message":{"role":"user","content":"한글\r"}}
{"type":"message","id":"00000002","parentId":"00000001","message":{"role":"assistant","content":[{"type":"text","text":"\n\ud83d\ude42"},{"type":"text","text":"끝"}]}}
{"type":"message","id":"00000003","parentId":"00000001","message":{"role":"assistant","content":[{"type":"text","text":"other"}]}}
"#,
    );
    with_host(&jsonl, |client, path| {
        let open = |leaf: Option<&str>| Request::OpenTranscript {
            path: path.into(),
            leaf: leaf.map(str::to_owned),
        };
        assert!(matches!(
            client.call(open(None)).unwrap(),
            Reply::Error(Fault::Protocol)
        ));
        let Reply::Transcript {
            document,
            session,
            leaf,
            digest,
            bytes,
            blocks,
        } = client.call(open(Some("00000002"))).unwrap()
        else {
            panic!("expected the selected branch");
        };
        assert_eq!(session, "synthetic-session");
        assert_eq!(leaf, "00000002");
        assert_eq!(digest, review_digest(jsonl.as_bytes()));
        assert_eq!((bytes, blocks), (15, 2));
        let mut query = |q| client.call(text(document, q)).unwrap();
        let Reply::Blocks { entries } = query(TextQuery::Blocks { first: 0 }) else {
            panic!("expected message boundaries");
        };
        let [user, assistant] = entries.as_slice() else {
            panic!("expected only the selected messages");
        };
        assert_eq!(user.id, "00000001");
        assert_eq!((user.user, user.start, user.end), (true, 0, 7));
        assert_eq!(assistant.id, leaf);
        assert_eq!(
            (assistant.user, assistant.start, assistant.end),
            (false, 7, 15)
        );

        let needle = "글\r\n\u{1f642}";
        let Reply::TextRange { from, to } = query(native(3, 12, 0, 5)) else {
            panic!("missing native selection across two messages");
        };
        assert_eq!((from, to), (3, 12));
        assert!(matches!(
            query(native(3, 12, 5, 1)),
            Reply::TextRange { from: 12, to: 15 }
        ));
        assert!(matches!(
            query(native(3, 12, 6, 0)),
            Reply::TextRange { from: 15, to: 15 }
        ));
        assert!(matches!(
            query(native(0, TURN_PAGE as u32 + 1, 0, 1)),
            Reply::Error(Fault::TooLarge)
        ));
        assert!(matches!(
            query(TextQuery::Find {
                from: 0,
                query: needle.into()
            }),
            Reply::TextMatch {
                range: Some((3, 12))
            }
        ));
        for (before, expected) in [(12, Some((3, 12))), (8, None), (0, None)] {
            assert!(matches!(
                query(TextQuery::FindPrevious {
                    before,
                    query: needle.into()
                }),
                Reply::TextMatch { range } if range == expected
            ));
        }
        for (at, expected, entry) in [(6, 0, user), (7, 1, assistant), (12, 1, assistant)] {
            assert!(matches!(
                query(TextQuery::Locate { at }),
                Reply::Located { index, block } if index == expected && block.id == entry.id
                    && (block.start, block.end, block.user) == (entry.start, entry.end, entry.user)
            ));
        }
        assert!(matches!(
            query(TextQuery::PreviousPage { before: 0 }),
            Reply::Preview { offset: 0, total: 15, text, .. } if text.is_empty()
        ));
        assert!(matches!(
            query(TextQuery::PreviousPage { before: 8 }),
            Reply::Preview { offset: 0, total: 15, text, .. } if text == "한글\r\n"
        ));
        assert!(matches!(
            query(TextQuery::Copy { from, to }),
            Reply::Preview { offset: 3, total: 15, text, .. } if text == needle
        ));
        assert!(matches!(
            query(TextQuery::Page { from: 0 }),
            Reply::Preview { offset: 0, total: 15, text, .. } if text == "한글\r\n\u{1f642}끝"
        ));
        for invalid in [
            TextQuery::Find {
                from: 1,
                query: needle.into(),
            },
            TextQuery::Page { from: 9 },
            TextQuery::PreviousPage { before: 9 },
            TextQuery::PreviousPage { before: 16 },
            TextQuery::FindPrevious {
                before: 4,
                query: needle.into(),
            },
            TextQuery::Locate { at: 1 },
            TextQuery::Locate { at: bytes },
            TextQuery::Viewport { at: bytes },
            TextQuery::Viewport { at: u64::MAX },
            TextQuery::PreviousViewport { before: 0 },
            TextQuery::PreviousViewport { before: 9 },
            TextQuery::PreviousViewport { before: bytes + 1 },
            TextQuery::PreviousViewport { before: u64::MAX },
            TextQuery::Copy { from: 4, to: 12 },
            TextQuery::Copy { from: 0, to: 11 },
            native(3, 12, 3, 1),
            native(3, 12, 4, 0),
            native(3, 12, 5, 2),
            native(4, 11, 0, 0),
            native(3, 8, 0, 0),
            native(3, 12, u32::MAX, 1),
            native(u64::MAX, 1, 0, 0),
        ] {
            assert!(matches!(query(invalid), Reply::Error(Fault::InvalidPath)));
        }

        let Reply::Window { window } = client.call(Request::OpenWindow).unwrap() else {
            panic!("expected another window");
        };
        let page = |id| text(id, TextQuery::Page { from: 0 });
        assert!(matches!(
            client
                .call(Request::InWindow {
                    window,
                    request: Box::new(open(Some("00000003")))
                })
                .unwrap(),
            Reply::Transcript { .. }
        ));
        let scoped = || {
            [
                page(document),
                text(document, TextQuery::Viewport { at: 0 }),
                text(document, TextQuery::PreviousViewport { before: bytes }),
                text(document, native(3, 12, 0, 5)),
                Request::CloseTranscript { document },
            ]
        };
        for request in scoped() {
            assert!(matches!(
                client
                    .call(Request::InWindow {
                        window,
                        request: Box::new(request)
                    })
                    .unwrap(),
                Reply::Error(Fault::Changed)
            ));
        }
        assert!(matches!(
            client.call(page(document)).unwrap(),
            Reply::Preview { .. }
        ));
        let Reply::Transcript { document: next, .. } = client.call(open(Some("00000003"))).unwrap()
        else {
            panic!("expected the sibling branch");
        };
        for stale in scoped() {
            assert!(matches!(
                client.call(stale).unwrap(),
                Reply::Error(Fault::Changed)
            ));
        }
        assert!(matches!(
            client.call(page(next)).unwrap(),
            Reply::Preview { text, .. } if text == "한글\rother"
        ));
        assert!(matches!(
            client
                .call(Request::CloseTranscript { document: next })
                .unwrap(),
            Reply::Released
        ));
        assert!(matches!(
            client.call(page(next)).unwrap(),
            Reply::Error(Fault::Changed)
        ));
    });
}

#[test]
fn branch_pages_pin_selection_but_not_the_open_document() {
    let mut jsonl = String::from(HEADER);
    jsonl.push_str(
        r#"{"type":"message","id":"aaaaaaaa","parentId":null,"message":{"role":"user","content":"root"}}
{"type":"message","id":"ffffffff","parentId":"aaaaaaaa","message":{"role":"user","content":"sibling"}}
{"type":"message","id":"eeeeeeee","parentId":"aaaaaaaa","message":{"role":"assistant","content":[{"type":"image"}]}}
"#,
    );
    for id in 2..BLOCK_PAGE {
        writeln!(
            jsonl,
            r#"{{"type":"custom","id":"{id:08x}","parentId":null}}"#
        )
        .unwrap();
    }
    jsonl.push_str(
        r#"{"type":"custom","id":"bbbbbbbb","parentId":"aaaaaaaa"}
{"type":"message","id":"00000001","parentId":"bbbbbbbb","message":{"role":"user","content":"chosen"}}
"#,
    );
    with_host(&jsonl, |client, path| {
        let list = || Request::ListBranches { path: path.into() };
        let Reply::Branches {
            catalog,
            session,
            digest,
            first,
            total,
            entries,
        } = client.call(list()).unwrap()
        else {
            panic!("expected branch catalog");
        };
        assert_eq!(session, "synthetic-session");
        assert_eq!(digest, review_digest(jsonl.as_bytes()));
        assert_eq!((first, total), (0, BLOCK_PAGE as u32 + 1));
        assert_eq!(entries.len(), BLOCK_PAGE);
        for (i, tip) in entries.iter().enumerate() {
            let (leaf, depth, messages) = match i {
                0 => ("ffffffff".to_owned(), 2, 2),
                1 => ("eeeeeeee".to_owned(), 2, 2),
                _ => (format!("{i:08x}"), 1, 0),
            };
            assert_eq!(tip.leaf, leaf);
            assert_eq!((tip.depth, tip.messages), (depth, messages));
        }
        let page = || Request::BranchPage {
            catalog,
            first: total - 1,
        };
        let open = |leaf: &str, digest| Request::OpenBranch {
            catalog,
            leaf: leaf.into(),
            digest,
        };
        let close = || Request::CloseBranches { catalog };
        let selected = "00000001";
        let Reply::Window { window } = client.call(Request::OpenWindow).unwrap() else {
            panic!("expected another window");
        };
        for request in [page(), open(selected, digest), close()] {
            assert!(matches!(
                client
                    .call(Request::InWindow {
                        window,
                        request: Box::new(request)
                    })
                    .unwrap(),
                Reply::Error(Fault::Changed)
            ));
        }
        let Reply::Branches {
            catalog: handle,
            session: name,
            digest: hash,
            first,
            total: count,
            entries,
        } = client.call(page()).unwrap()
        else {
            panic!("expected the remaining tip");
        };
        assert_eq!((handle, name, hash), (catalog, session, digest));
        assert_eq!((first, count), (total - 1, total));
        let [tip] = entries.as_slice() else {
            panic!("expected one remaining tip");
        };
        assert_eq!(tip.leaf, selected);
        assert_eq!((tip.depth, tip.messages), (3, 2));
        assert!(matches!(
            client.call(open("bbbbbbbb", digest)).unwrap(),
            Reply::Error(Fault::Missing)
        ));
        let mut forged = digest;
        forged[0] ^= 1;
        assert!(matches!(
            client.call(open(selected, forged)).unwrap(),
            Reply::Error(Fault::Changed)
        ));
        let Reply::Transcript {
            document,
            leaf,
            digest: hash,
            blocks,
            ..
        } = client.call(open(selected, digest)).unwrap()
        else {
            panic!("expected selected tip");
        };
        assert_eq!(leaf, selected);
        assert_eq!((hash, blocks), (digest, 2));
        assert!(matches!(client.call(close()).unwrap(), Reply::Released));
        for stale in [page(), open(selected, digest), close()] {
            assert!(matches!(
                client.call(stale).unwrap(),
                Reply::Error(Fault::Changed)
            ));
        }
        let read = || text(document, TextQuery::Page { from: 0 });
        assert!(matches!(
            client.call(read()).unwrap(),
            Reply::Preview { text, .. } if text == "rootchosen"
        ));
        let Reply::Branches { catalog: next, .. } = client.call(list()).unwrap() else {
            panic!("expected fresh catalog");
        };
        assert!(matches!(
            client.call(page()).unwrap(),
            Reply::Error(Fault::Changed)
        ));
        assert!(matches!(
            client
                .call(Request::BranchPage {
                    catalog: next,
                    first: total - 1
                })
                .unwrap(),
            Reply::Branches { entries, .. } if entries[0].leaf == selected
        ));
        fs::write(path, jsonl.replace("sibling", "changed")).unwrap();
        assert!(matches!(
            client
                .call(Request::OpenBranch {
                    catalog: next,
                    leaf: selected.into(),
                    digest
                })
                .unwrap(),
            Reply::Error(Fault::Changed)
        ));
        assert!(matches!(
            client.call(read()).unwrap(),
            Reply::Preview { text, .. } if text == "rootchosen"
        ));
    });
}

#[test]
fn viewports_are_maximal_lossless_and_scoped_to_overlapping_blocks() {
    const MIXED: &str = "가\r\ne\u{0301}🙂";
    const LONG: usize = 2048;
    const RUN: usize = 9;

    // Long messages at both ends make bytes the limiting factor; the dense middle
    // makes metadata the limit. Shift message 9 to split a scalar at both byte cuts.
    let count = 2 * RUN + 2 * BLOCK_PAGE + 1;
    let mut jsonl = String::from(HEADER);
    let mut source = String::new();
    let mut metadata = Vec::with_capacity(count);
    for index in 0..count {
        let id = format!("{index:08x}");
        let parent = index.checked_sub(1).map(|index| format!("{index:08x}"));
        let user = index % 2 == 0;
        let prefix = if index == RUN - 1 { "x" } else { "" };
        let mut content = format!("{prefix}{MIXED}{id}");
        if index < RUN || index >= count - RUN {
            content.extend(std::iter::repeat_n('x', LONG - content.len()));
        }
        let message = if user {
            serde_json::json!({"role": "user", "content": content})
        } else {
            serde_json::json!({
                "role": "assistant",
                "content": [{"type": "text", "text": content}]
            })
        };
        let entry = serde_json::json!({
            "type": "message", "id": id, "parentId": parent, "message": message
        });
        writeln!(jsonl, "{entry}").unwrap();
        let start = source.len() as u64;
        source.push_str(&content);
        metadata.push((id, user, start, source.len() as u64));
    }

    with_host(&jsonl, |client, path| {
        let Reply::Transcript {
            document,
            bytes,
            blocks,
            ..
        } = client
            .call(Request::OpenTranscript {
                path: path.into(),
                leaf: None,
            })
            .unwrap()
        else {
            panic!("expected the transcript");
        };
        assert_eq!((bytes, blocks), (source.len() as u64, count as u32));

        let overlapping = |start: usize, end: usize| {
            metadata
                .iter()
                .enumerate()
                .filter(move |(_, (_, _, lo, hi))| *lo < end as u64 && (start as u64) < *hi)
        };
        let mut request_id = document;
        let mut viewport = |backwards: bool, position: usize, anchor: usize| {
            let query = if backwards {
                TextQuery::PreviousViewport {
                    before: position as u64,
                }
            } else {
                TextQuery::Viewport {
                    at: position as u64,
                }
            };
            request_id += 1;
            let Reply::Viewport {
                document: handle,
                cursor,
                offset,
                total,
                first,
                blocks,
                text: page,
            } = client.call(text(document, query)).unwrap()
            else {
                panic!("expected a viewport at {position} (backwards: {backwards})");
            };
            assert_eq!((handle, cursor, total), (document, request_id, bytes));
            assert!((1..=TURN_PAGE).contains(&page.len()));
            assert!((1..=BLOCK_PAGE).contains(&blocks.len()));
            let start = usize::try_from(offset).unwrap();
            let end = start.checked_add(page.len()).unwrap();
            assert_eq!(if backwards { end } else { start }, anchor);
            assert_eq!(source.get(start..end), Some(page.as_str()));

            let mut expected = overlapping(start, end).peekable();
            assert_eq!(first as usize, expected.peek().unwrap().0);
            assert!(
                blocks
                    .iter()
                    .map(|block| (block.id.as_str(), block.user, block.start, block.end))
                    .eq(expected.map(|(_, (id, user, lo, hi))| (id.as_str(), *user, *lo, *hi))),
                "incorrect metadata for {start}..{end}: {blocks:?}"
            );

            // At a fixed anchor, extending across one scalar is possible iff the
            // current range is not maximal under the byte and metadata limits.
            let extended = if backwards {
                source[..start]
                    .chars()
                    .next_back()
                    .map(|c| (start - c.len_utf8(), end))
            } else {
                source[end..]
                    .chars()
                    .next()
                    .map(|c| (start, end + c.len_utf8()))
            };
            if let Some((lo, hi)) = extended {
                assert!(
                    hi - lo > TURN_PAGE || overlapping(lo, hi).count() > BLOCK_PAGE,
                    "viewport stopped early at {start}..{end}"
                );
            }
            (start, end)
        };

        // Eight full messages in one call. Then force each direction to leave
        // three bytes unused rather than split a four-byte scalar.
        assert_eq!(viewport(false, 0, 0), (0, TURN_PAGE));
        assert_eq!(viewport(false, 12, 12), (12, TURN_PAGE + 9));
        assert_eq!(
            viewport(true, TURN_PAGE + 9, TURN_PAGE + 9),
            (12, TURN_PAGE + 9)
        );
        for (at, anchor) in [(1, 0), (2, 0), (4, 4), (7, 6), (9, 8), (10, 8), (11, 8)] {
            viewport(false, at, anchor);
        }
        // Scalar boundaries inside CRLF and the decomposed grapheme are valid.
        for before in [4, 6] {
            viewport(true, before, before);
        }

        let dense_start = RUN * LONG;
        let dense_end = metadata[RUN + BLOCK_PAGE - 1].3 as usize;
        assert_eq!(
            viewport(false, dense_start, dense_start),
            (dense_start, dense_end)
        );
        assert_eq!(
            viewport(true, dense_end, dense_end),
            (dense_start, dense_end)
        );

        let mut at = 0;
        while at < source.len() {
            (_, at) = viewport(false, at, at);
        }
        assert_eq!(at, source.len());
        let mut before = source.len();
        while before > 0 {
            (before, _) = viewport(true, before, before);
        }
        assert_eq!(before, 0);
    });
}

#[test]
fn ten_thousand_messages_page_by_byte_and_by_block_without_losing_the_tail() {
    let mut jsonl = String::from(HEADER);
    jsonl.push_str(
        r#"{"type":"message","id":"00000000","parentId":null,"message":{"role":"user","content":"가"}}
"#,
    );
    for id in 1..10_000 {
        let content = if id == 9_999 { "끝" } else { "가" };
        writeln!(
            jsonl,
            r#"{{"type":"message","id":"{id:08}","parentId":"{:08}","message":{{"role":"user","content":"{content}"}}}}"#,
            id - 1
        )
        .unwrap();
    }
    with_host(&jsonl, |client, path| {
        let Reply::Transcript {
            document,
            leaf,
            bytes,
            blocks,
            ..
        } = client
            .call(Request::OpenTranscript {
                path: path.into(),
                leaf: None,
            })
            .unwrap()
        else {
            panic!("expected the unambiguous transcript");
        };
        assert_eq!((bytes, blocks), (30_000, 10_000));
        assert_eq!(leaf, "00009999");
        let mut query = |q| client.call(text(document, q)).unwrap();
        let first = blocks - BLOCK_PAGE as u32 + 1;
        let Reply::Blocks { entries } = query(TextQuery::Blocks { first }) else {
            panic!("expected the last page of metadata");
        };
        assert_eq!(entries[0].start, u64::from(first) * 3);
        let last = entries.last().unwrap();
        assert_eq!(last.id, leaf);
        assert_eq!((last.start, last.end), (29_997, bytes));
        let mut from = 0;
        while from < bytes {
            let Reply::Preview {
                offset,
                total,
                text,
                ..
            } = query(TextQuery::Page { from })
            else {
                panic!("expected text at byte {from}");
            };
            assert_eq!((offset, total), (from, bytes));
            assert!(!text.is_empty() && text.len() <= TURN_PAGE);
            from += text.len() as u64;
            let body = if from == bytes {
                text.strip_suffix('끝').unwrap()
            } else {
                &text
            };
            assert!(body.chars().all(|c| c == '가'));
        }
        assert_eq!(from, bytes);
        assert!(matches!(
            query(TextQuery::Locate { at: bytes - 3 }),
            Reply::Located { index: 9_999, block } if block.id == leaf
        ));
        assert!(matches!(
            query(TextQuery::FindPrevious {
                before: bytes - 6,
                query: "가가".into()
            }),
            Reply::TextMatch {
                range: Some((29_988, 29_994))
            }
        ));
        let mut before = bytes;
        while before > 0 {
            let Reply::Preview {
                offset,
                total,
                text,
                ..
            } = query(TextQuery::PreviousPage { before })
            else {
                panic!("expected text ending at {before}");
            };
            assert_eq!(total, bytes);
            assert_eq!(offset + text.len() as u64, before);
            assert_eq!(text.len(), (before as usize).min(TURN_PAGE / 3 * 3));
            let body = if before == bytes {
                text.strip_suffix('끝').unwrap()
            } else {
                &text
            };
            assert!(body.chars().all(|c| c == '가'));
            before = offset;
        }
    });
}
