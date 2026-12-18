//! Final answers use the same text grammar in a live RPC and a saved review.
use std::fmt;

use cataly_protocol::{MAX_BLOCKS, MAX_TEXT};
use serde::Deserialize;
use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde_json::value::RawValue;

use self::Error::{Cancellation, Exit, Oversize, Protocol};

#[derive(Debug, PartialEq, Eq)]
pub(in crate::probe::local) enum Error {
    Protocol,
    Oversize,
    Cancellation,
    Exit,
}

pub(in crate::probe::local) enum Source {
    Archive,
    #[cfg(target_os = "linux")]
    Rpc {
        chat: bool,
    },
}

#[derive(Deserialize)]
struct Assistant<'a> {
    #[serde(rename = "stopReason")]
    stop_reason: &'a str,
    #[serde(borrow)]
    content: &'a RawValue,
}
#[derive(Deserialize)]
struct Part<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(borrow)]
    text: Option<&'a RawValue>,
}

pub(in crate::probe::local) fn read_text(
    message: &RawValue,
    source: Source,
) -> Result<String, Error> {
    let a: Assistant = super::object(message.get()).map_err(|_| Protocol)?;
    if !a.content.get().starts_with('[') {
        return Err(Protocol);
    }
    let (rpc, chat) = match source {
        Source::Archive => (false, false),
        #[cfg(target_os = "linux")]
        Source::Rpc { chat } => (true, chat),
    };
    match a.stop_reason {
        "stop" => {}
        "length" if rpc => return Err(Oversize),
        "aborted" => return Err(Cancellation),
        "error" => return Err(Exit),
        _ => return Err(Protocol),
    }
    let mut parts = Parts {
        rpc,
        chat,
        text: String::new(),
        failure: Protocol,
    };
    serde_json::Deserializer::from_str(a.content.get())
        .deserialize_seq(&mut parts)
        .map_err(|_| parts.failure)?;
    if parts.text.trim().is_empty() || parts.text.contains('\0') {
        return Err(Protocol);
    }
    Ok(parts.text)
}

// Unlike transcript excerpts, final answers must preserve every text byte
// (including persistence notices) and reject unknown or redacted part types.
struct Parts {
    rpc: bool,
    chat: bool,
    text: String,
    // Keep limit failures distinct across serde's error boundary.
    failure: Error,
}

impl<'de> Visitor<'de> for &mut Parts {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("assistant content array or text string")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        // The RPC count limit must not invalidate previously saved reviews.
        let mut count = 0;
        while let Some(raw) = seq.next_element::<&RawValue>()? {
            if count == MAX_BLOCKS && self.rpc {
                self.failure = Oversize;
                return Err(de::Error::custom("too many content parts"));
            }
            count += 1;
            let part = super::object::<Part>(raw.get())
                .map_err(|_| de::Error::custom("invalid content part"))?;
            match part.kind {
                "text" => {
                    let raw = part.text.ok_or_else(|| de::Error::missing_field("text"))?;
                    serde_json::Deserializer::from_str(raw.get())
                        .deserialize_str(&mut *self)
                        .map_err(|_| de::Error::custom("invalid answer text"))?;
                }
                "thinking" if !self.chat => {
                    if let Some(raw) = part.text {
                        validate_hidden_text(raw)
                            .map_err(|_| de::Error::custom("invalid thinking text"))?;
                    }
                }
                _ => return Err(de::Error::custom("unexpected content part")),
            }
        }
        Ok(())
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<(), E> {
        if value.len() > MAX_TEXT - self.text.len() {
            self.failure = Oversize;
            return Err(E::custom("answer too large"));
        }
        self.text.push_str(value);
        Ok(())
    }
}

// Keep the old Option<String> validation without decoding private text into
// a scratch buffer. RawValue checks escape syntax, but not surrogate pairing.
pub(in crate::probe::local) fn validate_hidden_text(raw: &RawValue) -> Result<(), Error> {
    let mut rest = raw.get().strip_prefix('"').ok_or(Protocol)?;
    let mut high = false;
    while let Some((literal, escape)) = rest.split_once('\\') {
        let unit = if let Some(hex) = escape.strip_prefix('u') {
            rest = &hex[4..];
            u16::from_str_radix(&hex[..4], 16).map_err(|_| Protocol)?
        } else {
            rest = &escape[1..];
            0
        };
        if high != (0xdc00..=0xdfff).contains(&unit) || high && !literal.is_empty() {
            return Err(Protocol);
        }
        high = (0xd800..=0xdbff).contains(&unit);
    }
    if high { Err(Protocol) } else { Ok(()) }
}
