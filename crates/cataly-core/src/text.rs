use std::ops::Range;

/// Immutable text with no inserted separators. Offsets always refer to the
/// original UTF-8, never layout coordinates or normalized display text.
pub struct Document<B> {
    blocks: Blocks<B>,
    len: u64,
}

// Live and excerpt queries borrow one buffer. They need no heap index.
enum Blocks<B> {
    One((u64, B)),
    Many(Vec<(u64, B)>),
}

impl<B> std::ops::Deref for Blocks<B> {
    type Target = [(u64, B)];
    fn deref(&self) -> &Self::Target {
        match self {
            Self::One(block) => std::slice::from_ref(block),
            Self::Many(blocks) => blocks,
        }
    }
}

impl<'a> Document<&'a str> {
    pub fn new(blocks: &[&'a str]) -> Option<Self> {
        if let &[text] = blocks {
            let blocks = if text.is_empty() {
                Blocks::Many(Vec::new())
            } else {
                Blocks::One((0, text))
            };
            return Some(Self {
                blocks,
                len: text.len() as u64,
            });
        }
        Self::from_blocks(blocks.iter().copied())
    }
}
impl<B: AsRef<str>> Document<B> {
    pub fn from_blocks(blocks: impl ExactSizeIterator<Item = B>) -> Option<Self> {
        let mut index = Vec::with_capacity(blocks.len());
        let mut len = 0u64;
        for block in blocks {
            if !block.as_ref().is_empty() {
                let end = len.checked_add(u64::try_from(block.as_ref().len()).ok()?)?;
                index.push((len, block));
                len = end;
            }
        }
        Some(Self {
            blocks: Blocks::Many(index),
            len,
        })
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn position(&self, offset: u64) -> Option<(usize, usize)> {
        if offset > self.len {
            return None;
        }
        if offset == self.len {
            return Some((self.blocks.len(), 0));
        }
        let index = self.blocks.partition_point(|(start, _)| *start <= offset) - 1;
        let (start, block) = &self.blocks[index];
        let local = (offset - start) as usize;
        block
            .as_ref()
            .is_char_boundary(local)
            .then_some((index, local))
    }

    pub fn is_boundary(&self, offset: u64) -> bool {
        self.position(offset).is_some()
    }

    /// Index of the nonempty block containing a byte boundary (not EOF).
    pub fn block_index(&self, at: u64) -> Option<usize> {
        let (index, _) = self.position(at)?;
        (index < self.blocks.len()).then_some(index)
    }

    /// Convert page-local UTF-16 endpoints to original UTF-8 byte offsets.
    /// Never join blocks or allocate a UTF-16 buffer. Reject either half of
    /// a split surrogate instead of widening the user's selection.
    pub fn utf16_range(&self, page: Range<u64>, units: Range<u32>) -> Option<Range<u64>> {
        if units.start > units.end
            || u64::from(units.end) > page.end.checked_sub(page.start)?
            || !self.is_boundary(page.end)
        {
            return None;
        }
        let (first, mut local) = self.position(page.start)?;
        let mut byte = page.start;
        if units.end == 0 {
            return Some(byte..byte);
        }
        let mut count = 0u32;
        let mut start = (units.start == 0).then_some(byte);
        for (_, block) in &self.blocks[first..] {
            for c in block.as_ref()[local..].chars() {
                if byte == page.end {
                    return None;
                }
                byte += c.len_utf8() as u64;
                count = count.checked_add(c.len_utf16() as u32)?;
                if count == units.start {
                    start = Some(byte);
                }
                if count >= units.end {
                    return (count == units.end).then_some(start?..byte);
                }
            }
            local = 0;
        }
        None
    }

    pub fn find(&self, query: &str, from: u64) -> Option<Range<u64>> {
        if query.is_empty() || query.len() as u64 > self.len.checked_sub(from)? {
            return None;
        }
        let (bi, off) = self.position(from)?;
        let blocks = &self.blocks[bi..];
        let first = &blocks[0].1.as_ref()[off..];
        let rest = blocks[1..].iter().map(|(start, b)| (*start, b.as_ref()));
        Self::search::<false>(query, from, first, rest)
    }

    pub fn find_previous(&self, query: &str, before: u64) -> Option<Range<u64>> {
        if query.is_empty() || query.len() as u64 > before {
            return None;
        }
        let (mut bi, mut off) = self.position(before)?;
        if off == 0 {
            bi = bi.checked_sub(1)?;
            off = self.blocks[bi].1.as_ref().len();
        }
        let (start, block) = &self.blocks[bi];
        let rest = self.blocks[..bi]
            .iter()
            .rev()
            .map(|(start, b)| (*start, b.as_ref()));
        Self::search::<true>(query, *start, &block.as_ref()[..off], rest)
    }

    fn search<'a, const REV: bool>(
        query: &str,
        start: u64,
        first: &'a str,
        rest: impl ExactSizeIterator<Item = (u64, &'a str)>,
    ) -> Option<Range<u64>> {
        let m = query.len();
        let span = |at: u64| at..at + m as u64;
        // Keep single buffers (live responses and individual pieces) allocation-free.
        let hit = if REV {
            first.rfind(query)
        } else {
            first.find(query)
        };
        if hit.is_some() || rest.len() == 0 {
            return hit.map(|p| span(start + p as u64));
        }

        // Stream only possible boundary matches through KMP. The state is the
        // longest prefix in traversal order; it can span arbitrarily many blocks.
        let byte = |s: &[u8], i: usize| s[if REV { s.len() - 1 - i } else { i }];
        let needle = |i| byte(query.as_bytes(), i);
        // A miss without a partial boundary match needs no failure table.
        let fail = std::cell::LazyCell::new(|| {
            let mut table = vec![0usize; m];
            let mut k = 0;
            for i in 1..m {
                while k > 0 && needle(i) != needle(k) {
                    k = table[k - 1];
                }
                if needle(i) == needle(k) {
                    k += 1;
                }
                table[i] = k;
            }
            table
        });
        let mut k = 0;
        for (base, block) in std::iter::once((start, first)).chain(rest) {
            let bytes = block.as_bytes();
            let mut i = 0;
            let mut scanned = false;
            while i < bytes.len() {
                // A candidate entering this block must end in its first m-1
                // traversal bytes. Short blocks just carry the state onward.
                if !scanned && bytes.len() >= m && (k == 0 || i == m - 1) {
                    if base != start && block.contains(query) {
                        // Only the winning block needs an overlap-aware reverse scan.
                        let p = if REV {
                            block.rfind(query)?
                        } else {
                            block.find(query)?
                        };
                        return Some(span(base + p as u64));
                    }
                    scanned = true;
                    k = 0;
                    // A match leaving the block must include its final byte.
                    if m == 1 || !query.as_bytes().contains(&byte(bytes, bytes.len() - 1)) {
                        break;
                    }
                    i = bytes.len() - (m - 1);
                }
                let b = byte(bytes, i);
                while k > 0 && b != needle(k) {
                    k = fail[k - 1];
                }
                if b == needle(k) {
                    k += 1;
                }
                i += 1;
                if k == m {
                    let at = if REV {
                        base + (bytes.len() - i) as u64
                    } else {
                        base + i as u64 - m as u64
                    };
                    return Some(span(at));
                }
            }
        }
        None
    }

    /// Longest UTF-8 suffix of [0, before) within the byte budget.
    pub fn previous_page(&self, before: u64, max: usize) -> Option<String> {
        if max == 0 || !self.is_boundary(before) {
            return None;
        }
        let mut start = before.saturating_sub(max as u64);
        while start < before && !self.is_boundary(start) {
            start += 1;
        }
        if start == before && before != 0 {
            return None;
        }
        self.copy(start..before, max)
    }

    pub fn copy(&self, range: Range<u64>, limit: usize) -> Option<String> {
        let size = usize::try_from(range.end.checked_sub(range.start)?).ok()?;
        if size > limit {
            return None;
        }
        let (first, start) = self.position(range.start)?;
        let (last, end) = self.position(range.end)?;
        let mut result = String::new();
        if size == 0 {
            return Some(result);
        }
        result.try_reserve_exact(size).ok()?;
        if first == last {
            result.push_str(&self.blocks[first].1.as_ref()[start..end]);
        } else {
            result.push_str(&self.blocks[first].1.as_ref()[start..]);
            for (_, block) in &self.blocks[first + 1..last] {
                result.push_str(block.as_ref());
            }
            if end != 0 {
                result.push_str(&self.blocks[last].1.as_ref()[..end]);
            }
        }
        Some(result)
    }

    pub fn page(&self, from: u64, max: usize) -> Option<String> {
        if max == 0 || from > self.len {
            return None;
        }
        let budget = u64::try_from(max).unwrap_or(u64::MAX);
        let mut end = from.saturating_add(budget).min(self.len);
        while end > from && self.position(end).is_none() {
            end -= 1;
        }
        if end == from && from != self.len {
            return None;
        }
        self.copy(from..end, max)
    }
}

#[cfg(test)]
mod navigation_tests;

#[cfg(test)]
mod tests {
    use super::Document;

    #[test]
    fn search_across_blocks() {
        let doc = Document::new(&[
            "",
            "가\r",
            "\n\u{1f642}",
            "",
            "나X",
            "x",
            "가\r\n\u{1f642}나",
        ])
        .unwrap();
        assert_eq!(doc.find("\r\n\u{1f642}나", 0), Some(3..12));
        assert_eq!(doc.find("가\r\n\u{1f642}나", 3), Some(14..26));
        assert_eq!(doc.find("나x", 0), None);
        assert_eq!(doc.find("가", 1), None);
        assert_eq!(doc.find("", 0), None);
        let overlap = Document::new(&["aaaa", "ab"]).unwrap();
        assert_eq!(overlap.find("aaab", 0), Some(2..6));
    }

    #[test]
    fn copy_exact_range() {
        let doc = Document::new(&["한\r", "\n", "\u{1f642}끝"]).unwrap();
        assert_eq!(doc.copy(3..9, 6).as_deref(), Some("\r\n\u{1f642}"));
        for (range, limit) in [(3..9, 5), (6..6, 0), (3..13, 20), (doc.len()..9, 20)] {
            assert!(doc.copy(range, limit).is_none());
        }
    }

    #[test]
    fn page_respects_boundaries_and_eof() {
        let doc = Document::new(&["한\r", "\n\u{1f642}", ""]).unwrap();
        assert_eq!(doc.page(3, 5).as_deref(), Some("\r\n"));
        assert_eq!(doc.page(5, 4).as_deref(), Some("\u{1f642}"));
        assert_eq!(doc.page(doc.len(), 1).as_deref(), Some(""));
        for (from, max) in [(0, 2), (1, 8), (5, 0), (10, 5)] {
            assert!(doc.page(from, max).is_none());
        }
        assert!(Document::new(&["", ""]).unwrap().is_empty());
    }
}
