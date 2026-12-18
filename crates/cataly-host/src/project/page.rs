//! Stateless, bounded pagination of UTF-8 text files on whole-line boundaries.

use std::fs::File;
use std::os::unix::fs::FileExt;

use cataly_protocol::{Fault, MAX_TEXT};

const MAX: u64 = MAX_TEXT as u64;
const LINE: usize = 4096;
const STRIDE: u64 = MAX - LINE as u64 - 2;

/// `p` is a boundary if it follows LF, or follows a CR that is not part of CRLF.
fn is_boundary(b: &[u8], p: usize) -> bool {
    b[p - 1] == b'\n' || (b[p - 1] == b'\r' && b[p] != b'\n')
}

/// Validates whole lines; returns page end (relative), stopping at the first
/// boundary `>= stop` when given, otherwise consuming through EOF.
pub(super) fn scan(b: &[u8], stop: Option<usize>) -> Result<usize, Fault> {
    let (mut i, mut line) = (0, 0);
    while i < b.len() {
        match b[i] {
            0 => return Err(Fault::NotText),
            c @ (b'\r' | b'\n') => {
                if i - line > LINE {
                    return Err(Fault::TooLarge);
                }
                i += 1;
                if c == b'\r' {
                    match b.get(i) {
                        Some(b'\n') => i += 1,
                        None if stop.is_some() => return Err(Fault::TooLarge),
                        _ => {}
                    }
                }
                line = i;
                if stop.is_some_and(|s| i >= s) {
                    return Ok(i);
                }
            }
            _ => i += 1,
        }
    }
    if stop.is_some() || b.len() - line > LINE {
        return Err(Fault::TooLarge);
    }
    Ok(b.len())
}

/// Returns `(absolute offset, text)` of page `index`.
pub(super) fn read(file: &File, total: u64, index: u64) -> Result<(u64, String), Fault> {
    let last = total.saturating_sub(MAX).div_ceil(STRIDE);
    if index > last {
        return Err(Fault::InvalidPath);
    }
    let nominal = index * STRIDE;
    let start = if index == 0 {
        0
    } else {
        // Page index-1 was not last, so total - nominal > LINE + 2: the head
        // peek [nominal-1, nominal+LINE+2] lies entirely inside the file.
        let mut head = [0; LINE + 3];
        file.read_exact_at(&mut head, nominal - 1)
            .map_err(|_| Fault::Changed)?;
        let p = (1..head.len())
            .find(|&p| is_boundary(&head, p))
            .ok_or(Fault::TooLarge)?;
        nominal - 1 + p as u64
    };
    let is_last = index == last;
    let cap = if is_last {
        total
    } else {
        (nominal + STRIDE + LINE as u64 + 2).min(total)
    };
    let mut buf = vec![0; (cap - start) as usize]; // <= MAX_TEXT bytes
    file.read_exact_at(&mut buf, start)
        .map_err(|_| Fault::Changed)?;
    let end = scan(
        &buf,
        (!is_last).then(|| (nominal + STRIDE - start) as usize),
    )?;
    buf.truncate(end);
    String::from_utf8(buf)
        .map(|s| (start, s))
        .map_err(|_| Fault::NotText)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn file(bytes: &[u8]) -> File {
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(bytes).unwrap();
        f
    }

    fn pages(b: &[u8]) -> Result<Vec<(u64, String)>, Fault> {
        let f = file(b);
        let mut out = Vec::new();
        for i in 0u64.. {
            match read(&f, b.len() as u64, i) {
                Ok(p) => out.push(p),
                Err(Fault::InvalidPath) if i > 0 => return Ok(out),
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }

    #[test]
    fn empty_and_single_page() {
        assert_eq!(pages(b"").unwrap(), [(0, String::new())]);
        assert!(matches!(read(&file(b"x"), 1, 1), Err(Fault::InvalidPath)));
        let s = "a\r\nb\rc\n\té  \r";
        assert_eq!(pages(s.as_bytes()).unwrap(), [(0, s.to_owned())]);
    }

    #[test]
    fn rejects_and_limits() {
        assert!(matches!(pages(b"a\0b"), Err(Fault::NotText)));
        assert!(matches!(pages(b"a\xffb\n"), Err(Fault::NotText)));
        let ok = "€".repeat(1365) + "a\r\n"; // exactly 4096 bytes + CRLF
        assert_eq!(pages(ok.as_bytes()).unwrap()[0].1, ok);
        assert!(matches!(pages(&[b'x'; LINE + 1]), Err(Fault::TooLarge)));
    }

    #[test]
    fn multipage_never_splits_crlf() {
        let mut b = Vec::new();
        while b.len() < STRIDE as usize - 3000 {
            b.extend("é".repeat(500).as_bytes());
            b.extend(b"\r\n");
        }
        b.resize(STRIDE as usize - 1, b'a');
        b.extend(b"\r\n"); // CR at nominal-1, LF at nominal of page 1
        while b.len() < 3 * MAX_TEXT {
            b.extend(b"\tz \r");
            b.extend("é".repeat(700).as_bytes());
            b.push(b'\n');
        }
        let ps = pages(&b).unwrap();
        assert_eq!(ps.len(), 4);
        assert_eq!(ps[1].0, STRIDE + 1);
        let mut off = 0;
        for (o, t) in &ps {
            assert_eq!(*o, off);
            assert!(t.len() <= MAX_TEXT);
            off += t.len() as u64;
        }
        let joined: String = ps.iter().map(|p| p.1.as_str()).collect();
        assert_eq!(joined.as_bytes(), &b[..]);
    }
}
