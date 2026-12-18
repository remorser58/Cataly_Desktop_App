//! Fingerprint of a complete receipt set. Only fixed-size hashes stay in
//! memory; order and directory metadata have no bearing on the fingerprint.
use cataly_protocol::review_digest;
use std::collections::{BTreeMap, btree_map::Entry};
use std::io::{ErrorKind, Result};

const TAG_ENTRY: &[u8; 16] = b"cataly/mf/v1/ent";
const TAG_FINAL: &[u8; 16] = b"cataly/mf/v1/fin";

#[derive(Default)]
pub(super) struct Manifest {
    entries: BTreeMap<[u8; 32], [u8; 32]>,
}

impl Manifest {
    pub(super) fn add(&mut self, name: &str, data: &[u8]) -> Result<()> {
        if matches!(name, "" | "." | "..") || name.contains(['/', '\0']) || data.is_empty() {
            return Err(ErrorKind::InvalidData.into());
        }
        let len = data.len() as u64;
        let name_hash = review_digest(name.as_bytes());
        let Entry::Vacant(entry) = self.entries.entry(name_hash) else {
            return Err(ErrorKind::InvalidData.into());
        };
        let content_hash = review_digest(data);
        let mut ebuf = [0u8; 16 + 32 + 8 + 32];
        ebuf[..16].copy_from_slice(TAG_ENTRY);
        ebuf[16..48].copy_from_slice(&name_hash);
        ebuf[48..56].copy_from_slice(&len.to_le_bytes());
        ebuf[56..].copy_from_slice(&content_hash);
        entry.insert(review_digest(&ebuf));
        Ok(())
    }
    pub(super) fn finish(self) -> Result<[u8; 32]> {
        if self.entries.is_empty() {
            return Err(ErrorKind::InvalidData.into());
        }
        let mut buf = Vec::with_capacity(16 + 8 + 32 * self.entries.len());
        buf.extend_from_slice(TAG_FINAL);
        buf.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());
        for entry in self.entries.values() {
            buf.extend_from_slice(entry); // sorted by name hash
        }
        Ok(review_digest(&buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(items: &[(&str, &[u8])]) -> Result<[u8; 32]> {
        let mut m = Manifest::default();
        for (n, d) in items {
            m.add(n, d)?;
        }
        m.finish()
    }

    #[test]
    fn order_independent() {
        let a = digest(&[("a.rcpt", b"one"), ("b.rcpt", b"two")]).unwrap();
        let b = digest(&[("b.rcpt", b"two"), ("a.rcpt", b"one")]).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn swapping_names_changes_digest() {
        let a = digest(&[("a.rcpt", b"one"), ("b.rcpt", b"two")]).unwrap();
        let b = digest(&[("a.rcpt", b"two"), ("b.rcpt", b"one")]).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn duplicates_refused() {
        let mut m = Manifest::default();
        m.add("a.rcpt", b"one").unwrap();
        assert!(m.add("a.rcpt", b"other").is_err());
    }

    #[test]
    fn empty_and_invalid_refused() {
        assert!(Manifest::default().finish().is_err());
        assert!(digest(&[("a.rcpt", b"")]).is_err());
        for bad in ["", ".", "..", "a/b", "a\0b"] {
            assert!(digest(&[(bad, b"x")]).is_err());
        }
    }
}
