use std::fmt::{self, Write};
use std::time::Duration;

use cataly_protocol::{Fault, MAX_TEXT};
use similar::TextDiff;

const MAX_LINES: usize = 8192;

// Bound tokenization before similar allocates line slices. Count line starts
// so CRLF counts once and an unterminated last line still counts.
fn check_input(text: &str) -> Result<(), Fault> {
    if text.len() > MAX_TEXT {
        return Err(Fault::TooLarge);
    }
    let mut lines = 0;
    let mut previous = b'\n';
    for byte in text.bytes() {
        if previous == b'\n' || (previous == b'\r' && byte != b'\n') {
            lines += 1;
            if lines > MAX_LINES {
                return Err(Fault::TooLarge);
            }
        }
        previous = byte;
    }
    Ok(())
}

struct BoundedDiff(String);

impl Write for BoundedDiff {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if text.len() > MAX_TEXT - self.0.len() {
            return Err(fmt::Error);
        }
        self.0.push_str(text);
        Ok(())
    }
}

pub(super) fn render(before: &str, after: &str) -> Result<String, Fault> {
    check_input(before)?;
    check_input(after)?;
    if before == after {
        return Ok(String::new());
    }
    let diff = TextDiff::configure()
        .timeout(Duration::from_millis(100))
        .diff_lines(before, after);
    let mut unified = diff.unified_diff();
    unified.context_radius(3).header("before", "after");
    let mut output = BoundedDiff(String::new());
    write!(output, "{unified}").map_err(|_| Fault::TooLarge)?;
    Ok(output.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn final_newline_only_change_preserves_hangul() {
        assert_eq!(
            render("한글", "한글\n").unwrap(),
            "--- before\n+++ after\n@@ -1 +1 @@\n-한글\n\\ No newline at end of file\n+한글\n"
        );
    }

    #[test]
    fn context_keeps_three_lines_and_original_endings() {
        let before = "0\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n8\r\n";
        let after = before.replace('4', "넷");
        assert_eq!(
            render(before, &after).unwrap(),
            concat!(
                "--- before\n+++ after\n@@ -2,7 +2,7 @@\n",
                " 1\r\n 2\r\n 3\r\n-4\r\n+넷\r\n 5\r\n 6\r\n 7\r\n"
            )
        );
    }

    #[test]
    fn line_limit_counts_lone_cr_and_unterminated_tail() {
        let crlf = "\r\n".repeat(MAX_LINES);
        let removed = render(&crlf, "").unwrap();
        assert_eq!(removed.matches("-\r\n").count(), MAX_LINES);
        let excess = "\r".repeat(MAX_LINES) + "끝";
        assert_eq!(render(&excess, ""), Err(Fault::TooLarge));
        assert_eq!(render("", &excess), Err(Fault::TooLarge));
    }

    #[test]
    fn byte_limit_includes_headers_and_rejects_instead_of_truncating() {
        let prefix = "--- before\n+++ after\n@@ -0,0 +1 @@\n+";
        let mut added = "a".repeat(MAX_TEXT - prefix.len() - "끝\n".len()) + "끝\n";
        let output = render("", &added).unwrap();
        assert_eq!(output.strip_prefix(prefix), Some(added.as_str()));
        added.insert(0, 'a');
        assert_eq!(render("", &added), Err(Fault::TooLarge));
    }
}
