use super::Document;

const EDGE_TEXT: &str = "가\r\n나e\u{301}aaaaa가\r\n나e\u{301}";

fn for_each_edge_split(mut check: impl FnMut(&[&str])) {
    let cuts = EDGE_TEXT
        .char_indices()
        .map(|(i, _)| i)
        .chain([EDGE_TEXT.len()]);
    for first in cuts.clone() {
        for second in cuts.clone().filter(|&i| i >= first) {
            let left = &EDGE_TEXT[..first];
            let middle = &EDGE_TEXT[first..second];
            let right = &EDGE_TEXT[second..];
            check(&[left, middle, right]);
            check(&["", left, "", middle, "", right, ""]);
        }
    }
}

fn assert_search_matches_str(
    blocks: &[&str],
    text: &str,
    queries: &[&str],
    offsets: impl IntoIterator<Item = usize>,
) {
    let doc = Document::new(blocks).unwrap();
    for offset in offsets {
        for &query in queries {
            let range = |start: usize| start as u64..(start + query.len()) as u64;
            let forward = text
                .get(offset..)
                .filter(|_| !query.is_empty())
                .and_then(|tail| tail.find(query))
                .map(|start| range(offset + start));
            let backward = text
                .get(..offset)
                .filter(|_| !query.is_empty())
                .and_then(|head| head.rfind(query))
                .map(range);
            assert_eq!(
                doc.find(query, offset as u64),
                forward,
                "blocks={blocks:?}, query={query:?}, from={offset}"
            );
            assert_eq!(
                doc.find_previous(query, offset as u64),
                backward,
                "blocks={blocks:?}, query={query:?}, before={offset}"
            );
        }
    }
}

#[test]
fn search_matches_str_at_every_byte_offset() {
    let queries = [
        "",
        "가",
        "\r",
        "\n",
        "\r\n",
        "가\r\n나",
        "나e\u{301}",
        "e",
        "e\u{301}",
        "\u{301}",
        "\u{301}aa",
        "é",
        "a",
        "aa",
        "aaa",
        "aaaa",
        "aaaaa",
        "aaaaaa",
        "a가",
        EDGE_TEXT,
    ];
    for_each_edge_split(|blocks| {
        assert_search_matches_str(blocks, EDGE_TEXT, &queries, 0..=EDGE_TEXT.len() + 1);
    });
}

#[test]
fn search_matches_str_across_uneven_blocks() {
    let tiny = ["가", "\r", "\n", "나"].repeat(32);
    let run = "가\r\n나".repeat(32);
    let big = run.repeat(8);
    let mut blocks = Vec::new();
    for _ in 0..3 {
        blocks.extend_from_slice(&tiny);
        blocks.extend(["다", big.as_str()]);
    }
    blocks.extend_from_slice(&tiny);
    let text = blocks.concat();

    // Each hit spans the tiny blocks, the marker and part of the next big block.
    let crossing = format!("{run}다{run}");
    let missing = format!("{run}라{run}");
    let marker = text.match_indices('다').nth(1).unwrap().0;
    let start = marker - run.len();
    let end = start + crossing.len();
    let offsets = [
        0,
        start - "나".len(),
        start,
        start + "가\r".len(),
        marker,
        end - "나".len(),
        end,
        text.len(),
    ];
    assert_search_matches_str(
        &blocks,
        &text,
        &["\r\n나가", &run, &crossing, &missing],
        offsets,
    );
}

#[test]
fn previous_page_returns_longest_utf8_suffix() {
    for_each_edge_split(|blocks| {
        let doc = Document::new(blocks).unwrap();
        for before in 0..=EDGE_TEXT.len() + 1 {
            for max in (0..=EDGE_TEXT.len() + 1).chain([usize::MAX]) {
                let expected = if before == 0 && max > 0 {
                    Some("")
                } else {
                    (before.saturating_sub(max)..before)
                        .find_map(|start| EDGE_TEXT.get(start..before))
                };
                assert_eq!(
                    doc.previous_page(before as u64, max).as_deref(),
                    expected,
                    "blocks={blocks:?}, before={before}, max={max}"
                );
            }
        }
    });
}
