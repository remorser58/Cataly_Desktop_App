use std::cell::Cell;
use std::io::{self, Write};

use cataly_protocol::MAX_TEXT;
use serde::Serialize;
use serde::ser::{Error as _, SerializeSeq, Serializer};

use super::Fault;

const MAX_INSTRUCTION: usize = 4096;

// Bounded sink: rejects any write that would push the encoded total past MAX_TEXT.
struct Bounded {
    buf: Vec<u8>,
}

impl Write for Bounded {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if b.len() > MAX_TEXT - self.buf.len() {
            return Err(io::Error::other("review bundle exceeds MAX_TEXT"));
        }
        self.buf.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Serialize)]
struct Doc<'d, T> {
    version: u8,
    revision: u64,
    instruction: &'d str,
    untrusted: T,
}

#[derive(Serialize)]
struct Entry<'e> {
    index: u32,
    path: &'e str,
    bytes: usize,
    patch: &'e str,
}

// Streams entries: each diff is fetched, serialized, and dropped before the next fetch.
struct Items<'i, F> {
    indices: &'i [u32],
    get: F,
    fault: Cell<Option<Fault>>,
}

impl<'a, F> Serialize for Items<'_, F>
where
    F: Fn(u32) -> Result<(&'a str, String), Fault>,
{
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut seq = s.serialize_seq(Some(self.indices.len()))?;
        for &index in self.indices {
            let (path, patch) = (self.get)(index).map_err(|f| {
                self.fault.set(Some(f));
                S::Error::custom("source fault")
            })?;
            seq.serialize_element(&Entry {
                index,
                path,
                bytes: patch.len(),
                patch: &patch,
            })?;
        }
        seq.end()
    }
}

pub(super) fn encode<'a>(
    revision: u64,
    instruction: &str,
    indices: &[u32],
    get: impl Fn(u32) -> Result<(&'a str, String), Fault>,
) -> Result<String, Fault> {
    validate(instruction)?;
    let items = Items {
        indices,
        get,
        fault: Cell::new(None),
    };
    let doc = Doc {
        version: 1,
        revision,
        instruction,
        untrusted: &items,
    };
    serialize(&doc).map_err(|fault| items.fault.take().unwrap_or(fault))
}

pub(super) fn validate(instruction: &str) -> Result<(), Fault> {
    if instruction.len() > MAX_INSTRUCTION {
        return Err(Fault::TooLarge);
    }
    if instruction.trim().is_empty() || instruction.contains('\0') {
        return Err(Fault::InvalidPath);
    }
    Ok(())
}

pub(super) fn serialize(doc: &impl Serialize) -> Result<String, Fault> {
    let mut sink = Bounded { buf: Vec::new() };
    serde_json::to_writer(&mut sink, doc).map_err(|_| Fault::TooLarge)?;
    Ok(String::from_utf8(sink.buf).expect("serde_json emits UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injected_delimiters_stay_inside_strings() {
        let instr = " \t\"},\"untrusted\":[],\"x\":{\"\\\n ";
        let patch = "--- a\n+\"}]}{\"index\":9,\"path\":\"/etc\"}\u{1}\n".to_owned();
        let out = encode(7, instr, &[3, 5], |_| Ok(("src/a.rs", patch.clone()))).unwrap();
        assert!(!out.contains('\n'));
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v.as_object().unwrap().len(), 4);
        assert_eq!(
            (v["version"].as_u64(), v["revision"].as_u64()),
            (Some(1), Some(7))
        );
        assert_eq!(v["instruction"], instr);
        let list = v["untrusted"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(
            (list[1]["index"].as_u64(), list[1]["path"].as_str()),
            (Some(5), Some("src/a.rs"))
        );
        assert_eq!(list[0]["patch"], patch.as_str());
        assert_eq!(list[0]["bytes"].as_u64(), Some(patch.len() as u64));
        assert_eq!(list[0]["index"], 3);
    }

    #[test]
    fn escaped_size_overflow_is_rejected() {
        let patch = "\u{1}".repeat(MAX_TEXT / 4);
        let r = encode(1, "review", &[0], |_| Ok(("p", patch.clone())));
        assert!(matches!(r, Err(Fault::TooLarge)));
    }

    #[test]
    fn instruction_and_source_faults() {
        let ok = |_| Ok(("p", String::new()));
        assert!(matches!(
            encode(1, " \n\t", &[], ok),
            Err(Fault::InvalidPath)
        ));
        assert!(matches!(
            encode(1, "a\0b", &[], ok),
            Err(Fault::InvalidPath)
        ));
        assert!(matches!(
            encode(1, &"x".repeat(4097), &[], ok),
            Err(Fault::TooLarge)
        ));
        assert!(encode(1, &"x".repeat(4096), &[], ok).is_ok());
        assert!(matches!(
            encode(1, "go", &[0], |_| Err(Fault::InvalidPath)),
            Err(Fault::InvalidPath)
        ));
    }
}
