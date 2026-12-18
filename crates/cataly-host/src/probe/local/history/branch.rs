use std::collections::HashMap;

use cataly_protocol::{
    BLOCK_PAGE, BranchTip, Coverage, Fault, MAX_BRANCH_NODES, PieceKind, Reply, valid_entry_id,
    valid_transcript_session,
};
use serde_json::value::RawValue;

use super::{
    Block, Entry, Excerpts, Identity, MAX_SOURCE, Piece, Source, Transcript, content, entries,
};

const MAX_BYTES: usize = cataly_protocol::MAX_DOCUMENT as usize;
const MAX_BLOCKS: usize = cataly_protocol::MAX_BLOCKS as usize;

struct Tip {
    leaf: [u8; 8],
    depth: u32,
    messages: u32,
}

pub(crate) struct Catalog {
    pub session: String,
    pub digest: [u8; 32],
    tips: Box<[Tip]>,
}

impl Catalog {
    pub fn contains(&self, leaf: &str) -> bool {
        self.tips.iter().any(|tip| tip.leaf == leaf.as_bytes())
    }

    pub fn page(&self, catalog: u64, first: u32) -> Result<Reply, Fault> {
        let page = self.tips.get(first as usize..).ok_or(Fault::InvalidPath)?;
        Ok(Reply::Branches {
            catalog,
            session: self.session.clone(),
            digest: self.digest,
            first,
            total: self.tips.len() as u32,
            entries: page
                .iter()
                .take(BLOCK_PAGE)
                .map(|tip| BranchTip {
                    leaf: String::from_utf8(tip.leaf.to_vec()).expect("validated ASCII id"),
                    depth: tip.depth,
                    messages: tip.messages,
                })
                .collect(),
        })
    }
}

// JSONL is append ordered. Each parent must already exist, ruling out cycles
// and dangling links even on siblings. Index only what the caller needs.
fn topology<'a, T>(
    bytes: &'a [u8],
    mut visit: impl FnMut(Entry<'a>, Option<&T>) -> T,
) -> Result<(&'a str, HashMap<&'a str, T>), Fault> {
    let (session, records) = entries(bytes, MAX_SOURCE).map_err(|_| Fault::Protocol)?;
    if !valid_transcript_session(session) {
        return Err(Fault::Protocol);
    }

    let mut nodes = HashMap::new();
    for record in records {
        if nodes.len() == MAX_BRANCH_NODES {
            return Err(Fault::TooLarge);
        }
        let entry = record.map_err(|_| Fault::Protocol)?;
        let id = entry.id;
        if !valid_entry_id(id) {
            return Err(Fault::Protocol);
        }
        let parent = match entry.parent {
            Some(parent) => Some(nodes.get(parent).ok_or(Fault::Protocol)?),
            None => None,
        };
        let node = visit(entry, parent);
        if nodes.insert(id, node).is_some() {
            return Err(Fault::Protocol);
        }
    }
    if nodes.is_empty() {
        return Err(Fault::Missing);
    }
    Ok((session, nodes))
}

pub(super) fn catalog(source: Source<'_>) -> Result<Catalog, Fault> {
    // Preserve file order and share prefix counts across forks. A parent
    // stops being a tip but later children can still inherit its counts.
    let mut paths = Vec::<(Tip, bool)>::new();
    let (session, _) = topology(&source.bytes, |entry, parent: Option<&usize>| {
        let mut tip = Tip {
            leaf: entry.id.as_bytes().try_into().expect("validated id length"),
            depth: 1,
            messages: u32::from(entry.kind == "message"),
        };
        if let Some(&index) = parent {
            let (base, is_tip) = &mut paths[index];
            *is_tip = false;
            tip.depth += base.depth;
            tip.messages += base.messages;
        }
        let index = paths.len();
        paths.push((tip, true));
        index
    })?;
    Ok(Catalog {
        session: session.to_owned(),
        digest: source.digest,
        tips: paths
            .into_iter()
            .filter_map(|(tip, is_tip)| is_tip.then_some(tip))
            .collect(),
    })
}

// Only selected messages reach the decoder. None denotes an unrecognized
// entry kind; even a message-shaped payload on such an entry stays opaque.
fn selected<T>(
    source: Source<'_>,
    mut append: impl FnMut(&str, Option<&RawValue>, &mut Vec<T>) -> Result<(), Fault>,
) -> Result<(Identity, Vec<T>), Fault> {
    let mut last = None;
    let mut linear = true;
    let (session, nodes) = topology(&source.bytes, |entry, _| {
        // A second root or a fork creates another tip. With one parent per
        // record, tips can never merge back into a single chain.
        linear &= entry.parent == last;
        last = Some(entry.id);
        entry
    })?;
    // An explicit cursor may select an interior node, even on a linear chain.
    let leaf = source
        .leaf
        .or(last.filter(|_| linear))
        .ok_or(Fault::Protocol)?;
    let mut cursor = Some(leaf);
    let mut items = Vec::new();
    while let Some(id) = cursor {
        let entry = nodes.get(id).ok_or(Fault::Missing)?;
        cursor = entry.parent;
        let message = match entry.kind {
            "model_change" | "thinking_level_change" | "custom" | "session_info" | "label" => {
                if entry.message.is_some() {
                    return Err(Fault::Unsupported);
                }
                continue;
            }
            "message" => Some(entry.message.ok_or(Fault::Unsupported)?),
            _ => None,
        };
        // Walk leaf to root without collecting a second path. Reverse each
        // message's output now so the final reversal preserves part order.
        let start = items.len();
        append(id, message, &mut items)?;
        items[start..].reverse();
    }
    if items.is_empty() {
        return Err(Fault::NotText);
    }
    items.reverse();
    let identity = Identity {
        session: session.to_owned(),
        leaf: leaf.to_owned(),
        digest: source.digest,
        unique_tip: linear && Some(leaf) == last,
    };
    Ok((identity, items))
}

pub(super) fn transcript(source: Source<'_>) -> Result<Transcript, Fault> {
    let mut remaining = MAX_BYTES;
    let (identity, blocks) = selected(source, |id, message, blocks| {
        let raw = message.ok_or(Fault::Unsupported)?;
        if blocks.len() == MAX_BLOCKS {
            return Err(Fault::TooLarge);
        }
        let block = block(id, raw, remaining)?;
        remaining -= block.text.len();
        blocks.push(block);
        Ok(())
    })?;
    Ok(Transcript { identity, blocks })
}

fn block(id: &str, raw: &RawValue, remaining: usize) -> Result<Block, Fault> {
    let mut user = false;
    let mut text = String::new();
    content::decode(raw, |kind, part| {
        if !kind.visible() {
            return Err(Fault::Unsupported);
        }
        if part.len() > remaining - text.len() {
            return Err(Fault::TooLarge);
        }
        if text.is_empty() {
            user = kind == PieceKind::User;
            text = part;
        } else {
            text.push_str(&part);
        }
        Ok(())
    })?;
    Ok(Block {
        id: id.to_owned(),
        user,
        text,
    })
}

pub(super) fn excerpts(source: Source<'_>) -> Result<Excerpts, Fault> {
    let mut bytes = 0;
    let mut gaps = 0;
    let mut unknown = false;
    let (identity, pieces) = selected(source, |id, message, pieces| {
        let id = id.as_bytes().try_into().expect("validated id length");
        let mut emit = |kind: PieceKind, text: String| {
            if pieces.len() == MAX_BLOCKS || text.len() > MAX_BYTES - bytes {
                return Err(Fault::TooLarge);
            }
            bytes += text.len();
            gaps += u32::from(!kind.visible());
            unknown |= kind == PieceKind::Unknown;
            pieces.push(Piece { id, kind, text });
            Ok(())
        };
        match message {
            Some(raw) => content::decode(raw, emit),
            None => emit(PieceKind::Unknown, String::new()),
        }
    })?;
    let coverage = if unknown {
        Coverage::Unknown
    } else if gaps != 0 {
        Coverage::Partial
    } else {
        Coverage::TextOnly
    };
    Ok(Excerpts {
        identity,
        coverage,
        gaps,
        bytes: bytes as u64,
        pieces,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(records: &str) -> Source<'static> {
        let bytes = format!(
            "{{\"type\":\"title\",\"v\":1}}\n{{\"type\":\"session\",\"version\":3,\"id\":\"s-1\"}}\n{records}"
        )
        .into_bytes();
        Source {
            digest: cataly_protocol::review_digest(&bytes),
            bytes,
            leaf: None,
        }
    }

    #[test]
    fn tips_in_file_order_inherit_counts_without_decoding_siblings() {
        let records = r#"{"type":"message","id":"00000001","parentId":null,"message":{"role":"user","content":"one"}}
{"type":"message","id":"00000002","parentId":"00000001","message":false}
{"type":"custom","id":"ffffffff","parentId":"00000001"}
{"type":"unknown","id":"00000003","parentId":"00000002"}
{"type":"label","id":"00000004","parentId":null}
"#;
        let catalog = source(records).catalog().unwrap();
        assert!(!catalog.contains("00000001"));
        assert!(!catalog.contains("00000002"));
        assert!(catalog.contains("ffffffff"));
        assert!(!catalog.contains("FFFFFFFF"));
        let Reply::Branches { entries, total, .. } = catalog.page(7, 0).unwrap() else {
            panic!("expected tips");
        };
        assert_eq!(total, 3);
        let [a, b, c] = entries.as_slice() else {
            panic!("expected three tips");
        };
        assert_eq!((a.leaf.as_str(), a.depth, a.messages), ("ffffffff", 2, 1));
        assert_eq!((b.leaf.as_str(), b.depth, b.messages), ("00000003", 3, 2));
        assert_eq!((c.leaf.as_str(), c.depth, c.messages), ("00000004", 1, 0));
        assert!(
            matches!(catalog.page(7, total), Ok(Reply::Branches { entries, .. }) if entries.is_empty())
        );
        assert!(matches!(
            catalog.page(7, total + 1),
            Err(Fault::InvalidPath)
        ));

        let mut selected = source(records);
        selected.leaf = Some("ffffffff");
        assert_eq!(selected.parse().unwrap().blocks[0].text, "one");
        let mut unsupported = source(records);
        unsupported.leaf = Some("00000003");
        assert!(matches!(unsupported.parse(), Err(Fault::Unsupported)));
    }

    #[test]
    fn rejects_forward_links_duplicates_and_invalid_ids_even_off_path() {
        for records in [
            r#"{"type":"custom","id":"00000002","parentId":"00000003"}
{"type":"custom","id":"00000003","parentId":null}
"#,
            "{\"type\":\"custom\",\"id\":\"00000001\",\"parentId\":null}\n",
            "{\"type\":\"custom\",\"id\":\"0000000A\",\"parentId\":null}\n",
            "{\"type\":\"custom\",\"id\":\"0000000\",\"parentId\":null}\n",
        ] {
            let records = format!(
                "{{\"type\":\"message\",\"id\":\"00000001\",\"parentId\":null,\"message\":{{\"role\":\"user\",\"content\":\"ok\"}}}}\n{records}"
            );
            assert!(matches!(source(&records).catalog(), Err(Fault::Protocol)));
            let mut selected = source(&records);
            selected.leaf = Some("00000001");
            assert!(matches!(selected.parse(), Err(Fault::Protocol)));
            let mut excerpts = source(&records);
            excerpts.leaf = Some("00000001");
            assert!(matches!(excerpts.excerpts(), Err(Fault::Protocol)));
        }
    }

    #[test]
    fn full_depth_counts_do_not_wrap_and_extra_nodes_fail_closed() {
        use std::fmt::Write;

        let mut records =
            String::from("{\"type\":\"message\",\"id\":\"00000000\",\"parentId\":null}\n");
        for id in 1..MAX_BRANCH_NODES {
            writeln!(
                records,
                r#"{{"type":"message","id":"{id:08x}","parentId":"{:08x}"}}"#,
                id - 1
            )
            .unwrap();
        }
        let catalog = source(&records).catalog().unwrap();
        let Reply::Branches { entries, .. } = catalog.page(1, 0).unwrap() else {
            panic!("expected tips");
        };
        let [tip] = entries.as_slice() else {
            panic!("expected a single tip");
        };
        assert_eq!(tip.depth, MAX_BRANCH_NODES as u32);
        assert_eq!(tip.messages, tip.depth);

        records.push_str("{\"type\":\"custom\",\"id\":\"ffffffff\",\"parentId\":null}\n");
        assert!(matches!(source(&records).parse(), Err(Fault::TooLarge)));
    }

    #[test]
    fn excerpts_preserve_selected_part_order_and_keep_unknown_entries_opaque() {
        let records = r#"{"type":"message","id":"00000001","parentId":null,"message":{"role":"user","content":"한"}}
{"type":"message","id":"00000002","parentId":"00000001","message":{"role":"assistant","content":[{"type":"text","text":"a"},{"type":"thinking","thinking":"secret"},{"type":"text","text":"b"}]}}
{"type":"label","id":"00000003","parentId":"00000002"}
{"type":"future","id":"00000004","parentId":"00000003","message":{"role":"user","content":"secret"}}
{"type":"message","id":"00000005","parentId":"00000001"}
"#;
        assert!(matches!(source(records).excerpts(), Err(Fault::Protocol)));
        let select = |leaf: &'static str| {
            let mut input = source(records);
            input.leaf = Some(leaf);
            input
        };
        assert!(matches!(
            select("00000002").parse(),
            Err(Fault::Unsupported)
        ));
        assert!(matches!(
            select("00000005").excerpts(),
            Err(Fault::Unsupported)
        ));
        let partial = select("00000003").excerpts().unwrap();
        assert_eq!(partial.identity.leaf, "00000003");
        assert_eq!(partial.coverage, Coverage::Partial);
        assert_eq!(partial.gaps, 1);

        let input = select("00000004");
        let digest = input.digest();
        let view = input.excerpts().unwrap();
        assert_eq!(view.identity.digest, digest);
        assert_eq!(view.identity.leaf, "00000004");
        assert_eq!(view.coverage, Coverage::Unknown);
        assert_eq!(view.gaps, 2);
        assert_eq!(view.bytes, 5);
        let [user, a, gap, b, unknown] = view.pieces.as_slice() else {
            panic!("expected selected pieces only");
        };
        assert_eq!(user.id, *b"00000001");
        assert_eq!((user.kind, user.text.as_str()), (PieceKind::User, "한"));
        for part in [a, gap, b] {
            assert_eq!(part.id, *b"00000002");
        }
        assert_eq!((a.kind, a.text.as_str()), (PieceKind::Assistant, "a"));
        assert_eq!((gap.kind, gap.text.as_str()), (PieceKind::Thinking, ""));
        assert_eq!((b.kind, b.text.as_str()), (PieceKind::Assistant, "b"));
        assert_eq!(unknown.id, *b"00000004");
        assert_eq!(
            (unknown.kind, unknown.text.as_str()),
            (PieceKind::Unknown, "")
        );
    }

    #[test]
    fn excerpt_limit_counts_individual_parts_and_gaps() {
        let mut records = String::from(
            r#"{"type":"message","id":"00000001","parentId":null,"message":{"role":"assistant","content":["#,
        );
        for _ in 1..MAX_BLOCKS {
            records.push_str(r#"{"type":"text","text":"x"},"#);
        }
        records.push_str("{\"type\":\"text\",\"text\":\"y\"}]}}\n");
        let view = source(&records).excerpts().unwrap();
        assert_eq!(view.coverage, Coverage::TextOnly);
        assert_eq!(view.pieces.len(), MAX_BLOCKS);
        assert_eq!(view.bytes, MAX_BLOCKS as u64);

        records.push_str("{\"type\":\"future\",\"id\":\"00000002\",\"parentId\":\"00000001\"}\n");
        assert!(matches!(source(&records).excerpts(), Err(Fault::TooLarge)));
    }

    #[test]
    fn excerpt_byte_limit_is_shared_across_messages_after_unescaping() {
        let mut records = String::with_capacity(MAX_BYTES + 512);
        records.push_str(
            r#"{"type":"message","id":"00000001","parentId":null,"message":{"role":"user","content":"\ud55c"}}
{"type":"message","id":"00000002","parentId":"00000001","message":{"role":"user","content":""#,
        );
        records.extend(std::iter::repeat_n('x', MAX_BYTES - "한".len()));
        records.push_str("\"}}\n");
        assert_eq!(source(&records).excerpts().unwrap().bytes, MAX_BYTES as u64);

        records.push_str(
            r#"{"type":"message","id":"00000003","parentId":"00000002","message":{"role":"user","content":"!"}}
"#,
        );
        assert!(matches!(source(&records).excerpts(), Err(Fault::TooLarge)));
    }

    #[test]
    fn all_gap_excerpts_are_distinct_from_metadata_only() {
        let records = "{\"type\":\"future\",\"id\":\"00000001\",\"parentId\":null}\n";
        let view = source(records).excerpts().unwrap();
        assert_eq!(view.coverage, Coverage::Unknown);
        assert_eq!(view.gaps, 1);
        assert_eq!(view.bytes, 0);
        assert!(matches!(source(records).parse(), Err(Fault::Unsupported)));
        let metadata = "{\"type\":\"custom\",\"id\":\"00000001\",\"parentId\":null}\n";
        assert!(matches!(source(metadata).excerpts(), Err(Fault::NotText)));
    }

    #[test]
    fn charges_decoded_utf8_across_parts_and_plain_user_text() {
        for message in [
            r#"{"role":"user","content":"\ud55c\r\n"}"#,
            r#"{"role":"assistant","content":[{"type":"text","text":"한"},{"type":"text","text":"\r\n"}]}"#,
        ] {
            let raw: &RawValue = serde_json::from_str(message).unwrap();
            assert_eq!(block("00000001", raw, 5).unwrap().text, "한\r\n");
            assert!(matches!(block("00000001", raw, 4), Err(Fault::TooLarge)));
        }
    }
}
