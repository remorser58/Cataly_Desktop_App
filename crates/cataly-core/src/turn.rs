//! One review generation. A stop request is not evidence of cancellation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Starting,
    Sending,
    Responding,
    Stopping,
    Finished,
}

pub struct Turn {
    limit: usize,
    phase: Phase,
    started: bool,
    version: u64,
    text: String,
    success: bool,
}

impl Turn {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            phase: Phase::Starting,
            started: false,
            version: 1,
            text: String::new(),
            success: false,
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn started(&self) -> bool {
        self.started
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn begin(&mut self) -> bool {
        if self.phase != Phase::Starting {
            return false;
        }

        self.phase = Phase::Sending;
        self.started = true;
        self.version += 1;
        true
    }

    pub fn append(&mut self, delta: &str) -> bool {
        if !matches!(self.phase, Phase::Sending | Phase::Responding)
            || delta.is_empty()
            || delta.len() > self.limit - self.text.len()
            || delta.contains('\0')
        {
            return false;
        }

        // Keep geometric growth without letting String round past the turn's limit.
        let needed = self.text.len() + delta.len();
        let capacity = self.text.capacity();
        if needed > capacity {
            let target = capacity.saturating_mul(2).max(needed).min(self.limit);
            self.text.reserve_exact(target - self.text.len());
        }
        self.text.push_str(delta);
        self.phase = Phase::Responding;
        self.version += 1;
        true
    }

    pub fn stop(&mut self) -> bool {
        if matches!(self.phase, Phase::Stopping | Phase::Finished) {
            return false;
        }

        self.phase = Phase::Stopping;
        self.version += 1;
        true
    }

    pub fn finish(&mut self, confirmed: Option<String>) -> bool {
        if self.phase == Phase::Finished {
            return false;
        }

        if let Some(text) = confirmed {
            if !self.started
                || text.len() > self.limit
                || text.contains('\0')
                || text.trim().is_empty()
            {
                return false;
            }

            self.text = if text.capacity() > self.limit {
                text.into_boxed_str().into_string()
            } else {
                text
            };
            self.success = true;
        }

        self.phase = Phase::Finished;
        self.version += 1;
        true
    }

    pub fn success(&self) -> bool {
        self.success
    }

    /// Resolve a trusted pin captured with the exact version and byte length.
    /// Earlier lengths aren't recorded: only append-only history is safe to reuse.
    pub fn prefix(&self, version: u64, bytes: usize) -> Option<&str> {
        if version == self.version {
            return (bytes == self.text.len()).then_some(self.text.as_str());
        }
        if version == 0 || version > self.version || self.phase == Phase::Finished {
            return None;
        }

        self.text.get(..bytes)
    }

    pub fn read(&self, version: u64, offset: usize, max_bytes: usize) -> Option<&str> {
        if version != self.version || max_bytes == 0 || !self.text.is_char_boundary(offset) {
            return None;
        }

        let len = self.text.len();
        let mut end = offset + max_bytes.min(len - offset);
        while !self.text.is_char_boundary(end) {
            end -= 1;
        }

        if end == offset && offset != len {
            return None;
        }

        Some(&self.text[offset..end])
    }
}

#[cfg(test)]
mod tests {
    use super::{Phase, Turn};

    #[test]
    fn stop_before_begin_blocks_sending_and_confirmation() {
        let mut turn = Turn::new(8);
        assert_eq!(turn.phase(), Phase::Starting);
        assert_eq!(turn.version(), 1);
        assert!(!turn.append("draft"));
        assert_eq!(turn.version(), 1);

        assert!(turn.stop());
        assert_eq!(turn.phase(), Phase::Stopping);
        assert!(!turn.stop());
        assert!(!turn.begin());
        assert!(!turn.append("draft"));
        assert!(!turn.finish(Some("result".into())));
        assert!(!turn.started());
        assert_eq!(turn.phase(), Phase::Stopping);
        assert_eq!(turn.version(), 2);

        assert!(turn.finish(None));
        assert_eq!(turn.phase(), Phase::Finished);
        assert!(!turn.success());
        assert!(!turn.stop());
        assert!(!turn.finish(None));
        assert_eq!(turn.version(), 3);
    }

    #[test]
    fn retained_capacity_is_bounded_for_uneven_appends_and_oversized_buffers() {
        let mut turn = Turn::new(17);
        assert!(turn.begin());
        assert_eq!(turn.text.capacity(), 0);
        for delta in ["123456789", "é", "abc", "def"] {
            assert!(turn.append(delta));
            assert!(turn.text.capacity() <= 17);
        }
        assert_eq!(turn.text(), "123456789éabcdef");

        let mut answer = String::with_capacity(1024);
        answer.push_str("정답");
        assert!(turn.finish(Some(answer)));
        assert_eq!(turn.text(), "정답");
        assert_eq!(turn.text.capacity(), turn.text.len());

        let mut tiny = Turn::new(1);
        assert!(tiny.begin());
        assert!(tiny.append("a"));
        assert_eq!(tiny.text.capacity(), 1);
    }

    #[test]
    fn pins_preserve_utf8_prefixes_through_append_and_stop_but_not_finish() {
        let mut turn = Turn::new(7);
        assert_eq!(turn.prefix(1, 0), Some(""));
        assert!(turn.begin());
        assert!(turn.append("aé"));
        let first = turn.version();
        assert_eq!(turn.prefix(first, 1), None);
        assert_eq!(turn.prefix(first, 3), Some("aé"));
        assert!(turn.append("\u{20000}"));
        let last = turn.version();
        assert_eq!(turn.prefix(0, 0), None);
        assert_eq!(turn.prefix(1, 0), Some(""));
        assert_eq!(turn.prefix(first, 2), None);
        assert_eq!(turn.prefix(first, 3), Some("aé"));
        assert_eq!(turn.prefix(first, 8), None);
        assert_eq!(turn.prefix(last + 1, 7), None);
        assert_eq!(turn.prefix(last, 3), None);
        assert_eq!(turn.prefix(last, 7), Some("aé\u{20000}"));

        assert!(turn.stop());
        let stopped = turn.version();
        assert_eq!(turn.prefix(first, 3), Some("aé"));
        assert_eq!(turn.prefix(last, 7), Some("aé\u{20000}"));
        assert!(turn.finish(Some("aé\u{20000}".into())));
        assert_eq!(turn.prefix(first, 3), None);
        assert_eq!(turn.prefix(last, 7), None);
        assert_eq!(turn.prefix(stopped, 7), None);
        assert_eq!(turn.prefix(turn.version(), 7), Some("aé\u{20000}"));
    }

    #[test]
    fn reads_bind_to_version_and_fit_whole_utf8_characters() {
        let mut turn = Turn::new(7);
        assert!(turn.begin());
        assert_eq!(turn.phase(), Phase::Sending);
        assert!(!turn.begin());
        assert!(turn.append("aé"));
        let previous = turn.version();
        assert!(turn.append("\u{20000}"));
        assert_eq!(turn.phase(), Phase::Responding);
        let version = turn.version();
        assert_eq!(version, previous + 1);

        assert!(!turn.append(""));
        assert!(!turn.append("b"));
        assert_eq!(turn.version(), version);
        assert_eq!(turn.read(previous, 0, 7), None);
        assert_eq!(turn.read(version, 0, 2), Some("a"));
        assert_eq!(turn.read(version, 1, 1), None);
        assert_eq!(turn.read(version, 1, 5), Some("é"));
        assert_eq!(turn.read(version, 2, 7), None);
        assert_eq!(turn.read(version, 3, usize::MAX), Some("\u{20000}"));
        assert_eq!(turn.read(version, 7, 1), Some(""));
        assert_eq!(turn.read(version, 7, 0), None);
        assert_eq!(turn.read(version, 8, 1), None);
    }

    #[test]
    fn confirmed_result_overwrites_draft_after_stop() {
        let mut turn = Turn::new(8);
        assert!(turn.begin());
        assert!(!turn.append("a\0b"));
        assert_eq!(turn.phase(), Phase::Sending);
        assert!(turn.append("draft"));
        let draft_version = turn.version();
        assert!(turn.stop());
        let stopped_version = turn.version();
        assert_eq!(stopped_version, draft_version + 1);
        assert_eq!(turn.read(draft_version, 0, 8), None);
        assert!(!turn.append("!"));

        for invalid in ["", " \u{2003}", "a\0b", "too long!"] {
            assert!(!turn.finish(Some(invalid.into())));
        }
        assert_eq!(turn.phase(), Phase::Stopping);
        assert_eq!(turn.version(), stopped_version);
        assert_eq!(turn.text(), "draft");
        assert!(!turn.success());

        assert!(turn.finish(Some("정답".into())));
        assert_eq!(turn.phase(), Phase::Finished);
        assert!(turn.started());
        assert!(turn.success());
        assert_eq!(turn.text(), "정답");
        assert_eq!(turn.version(), stopped_version + 1);
        assert_eq!(turn.read(stopped_version, 0, 8), None);
        assert_eq!(turn.prefix(draft_version, 5), None);
        assert_eq!(turn.prefix(stopped_version, 5), None);
        assert_eq!(turn.prefix(turn.version(), 6), Some("정답"));
        assert!(!turn.finish(Some("other".into())));
        assert_eq!(turn.text(), "정답");
    }

    #[test]
    fn error_finish_keeps_partial_text() {
        let mut turn = Turn::new(8);
        assert!(turn.begin());
        assert!(turn.append("partial"));
        let version = turn.version();

        assert!(turn.finish(None));
        assert_eq!(turn.phase(), Phase::Finished);
        assert!(turn.started());
        assert!(!turn.success());
        assert_eq!(turn.text(), "partial");
        assert_eq!(turn.version(), version + 1);
        assert_eq!(turn.read(version, 0, 8), None);
        assert_eq!(turn.read(turn.version(), 0, 8), Some("partial"));
        assert_eq!(turn.prefix(version, 7), None);
        assert_eq!(turn.prefix(turn.version(), 7), Some("partial"));
    }
}
