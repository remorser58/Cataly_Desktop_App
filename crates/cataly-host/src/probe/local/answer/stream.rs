use std::fmt;

use cataly_protocol::MAX_BLOCKS;
use serde::Deserialize;
use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde_json::value::RawValue;

use super::Failure::{self, Cancellation, Exit, Oversize, Protocol};
use super::{Role, obj, validate_hidden_text};

const MAX_ID_BYTES: usize = 256;

#[derive(Default)]
pub(super) struct Stream {
    id: Option<String>,
    // A closed block still reserves its index. No transcript or index set is needed.
    last: Option<u32>,
    open: Option<Kind>,
    done: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Update<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    message_id: &'a str,
    #[serde(borrow)]
    message: &'a RawValue,
    #[serde(borrow, rename = "assistantMessageEvent")]
    event: &'a RawValue,
}

// Optional wire fields may be absent, but an explicit null is not an omission.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(de: D) -> Result<Option<T>, D::Error> {
    T::deserialize(de).map(Some)
}

// An internally tagged serde enum would buffer the event, including private text.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Event<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(default, deserialize_with = "present")]
    content_index: Option<u32>,
    #[serde(default, borrow, deserialize_with = "present")]
    block: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "present")]
    delta: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "present")]
    content: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "present")]
    message: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "present")]
    error: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "present")]
    reason: Option<&'a str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Thinking,
}

#[derive(Deserialize)]
struct Block<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(default, borrow, deserialize_with = "present")]
    text: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "present")]
    thinking: Option<&'a RawValue>,
}

impl<'a> Block<'a> {
    fn parse(raw: &'a RawValue) -> Result<(Kind, Option<&'a RawValue>), Failure> {
        let block: Self = obj(raw.get().as_bytes())?;
        match (block.kind, block.text, block.thinking) {
            ("text", text, None) => Ok((Kind::Text, text)),
            ("thinking", None, thinking) => Ok((Kind::Thinking, thinking)),
            _ => Err(Protocol),
        }
    }
}

impl Stream {
    pub(super) fn update(
        &mut self,
        line: &[u8],
        allow_thinking: bool,
    ) -> Result<Option<String>, Failure> {
        let update: Update = obj(line)?;
        if self.done
            || update.kind != "message_update"
            || obj::<Role>(update.message.get().as_bytes())?.role != "assistant"
        {
            return Err(Protocol);
        }
        self.finish(update.message_id)?;
        let e: Event = obj(update.event.get().as_bytes())?;
        let delta = if let Some(index) = e.content_index {
            self.block(index, e, allow_thinking)?
        } else {
            if e.block.is_some() || e.delta.is_some() || e.content.is_some() {
                return Err(Protocol);
            }
            match (e.kind, e.reason, e.message, e.error) {
                ("start", None, Some(message), None) if self.id.is_none() => {
                    snapshot(message, None, allow_thinking)?;
                }
                ("done", Some("stop"), Some(message), None) if self.open.is_none() => {
                    snapshot(message, e.reason, allow_thinking)?;
                    self.done = true;
                }
                ("error", Some(reason @ ("aborted" | "error")), None, Some(error)) => {
                    snapshot(error, e.reason, allow_thinking)?;
                    return Err(if reason == "aborted" {
                        Cancellation
                    } else {
                        Exit
                    });
                }
                _ => return Err(Protocol),
            }
            None
        };
        if self.id.is_none() {
            self.id = Some(update.message_id.to_owned());
        }
        Ok(delta)
    }

    fn block(
        &mut self,
        index: u32,
        e: Event,
        allow_thinking: bool,
    ) -> Result<Option<String>, Failure> {
        if e.message.is_some() || e.error.is_some() || e.reason.is_some() {
            return Err(Protocol);
        }
        if index >= MAX_BLOCKS {
            return Err(Oversize);
        }
        let kind = match e.kind {
            "text_start" | "text_delta" | "text_end" => Kind::Text,
            "thinking_start" | "thinking_delta" | "thinking_end" if allow_thinking => {
                Kind::Thinking
            }
            _ => return Err(Protocol),
        };
        let opening = matches!(e.kind, "text_start" | "thinking_start");
        if let Some(raw) = e.block {
            // OMP opens an empty shell; *_end carries only metadata in block.
            let (block_kind, value) = Block::parse(raw)?;
            let expected = opening.then_some("\"\"");
            if block_kind != kind || value.map(RawValue::get) != expected {
                return Err(Protocol);
            }
        }
        if opening {
            if self.open.is_some()
                || self.last.is_some_and(|last| index <= last)
                || e.delta.is_some()
                || e.content.is_some()
            {
                return Err(Protocol);
            }
            self.last = Some(index);
            self.open = Some(kind);
            return Ok(None);
        }
        if self.open != Some(kind) || self.last != Some(index) {
            return Err(Protocol);
        }
        match (e.kind, e.delta, e.content) {
            ("text_end" | "thinking_end", None, Some(content)) => {
                validate_hidden_text(content)?;
                self.open = None;
            }
            ("thinking_delta", Some(delta), None) if e.block.is_none() => {
                validate_hidden_text(delta)?
            }
            ("text_delta", Some(delta), None) if e.block.is_none() => {
                let text: String = serde_json::from_str(delta.get()).map_err(|_| Protocol)?;
                if text.contains('\0') {
                    return Err(Protocol);
                }
                return Ok((!text.is_empty()).then_some(text));
            }
            _ => return Err(Protocol),
        }
        Ok(None)
    }

    // The final assistant message is authoritative even without updates, or
    // when it replaces an unfinished preview. Only its identity must agree.
    pub(super) fn finish(&self, id: &str) -> Result<(), Failure> {
        if id.len() > MAX_ID_BYTES
            || id.trim().is_empty()
            || self.id.as_deref().is_some_and(|seen| seen != id)
        {
            return Err(Protocol);
        }
        Ok(())
    }
}

// A start snapshot may already contain later blocks. Validate the policy but
// never open blocks from it, decode their payloads or emit a second preview.
fn snapshot(raw: &RawValue, reason: Option<&str>, allow_thinking: bool) -> Result<(), Failure> {
    #[derive(Deserialize)]
    struct Snapshot<'a> {
        role: &'a str,
        #[serde(rename = "stopReason", default, borrow, deserialize_with = "present")]
        stop: Option<&'a str>,
        #[serde(borrow)]
        content: &'a RawValue,
    }
    let message: Snapshot = obj(raw.get().as_bytes())?;
    let valid_stop = match reason {
        Some(reason) => message.stop == Some(reason),
        None => matches!(message.stop, None | Some("stop")),
    };
    if message.role != "assistant" || !valid_stop {
        return Err(Protocol);
    }
    struct Blocks(bool);
    impl<'de> Visitor<'de> for Blocks {
        type Value = ();

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("assistant snapshot blocks")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            let mut count = 0;
            while let Some(raw) = seq.next_element::<&RawValue>()? {
                let invalid = || de::Error::custom("invalid snapshot block");
                if count == MAX_BLOCKS {
                    return Err(invalid());
                }
                count += 1;
                let (kind, value) = Block::parse(raw).map_err(|_| invalid())?;
                if kind == Kind::Thinking && !self.0 {
                    return Err(invalid());
                }
                validate_hidden_text(value.ok_or_else(invalid)?).map_err(|_| invalid())?;
            }
            Ok(())
        }
    }
    serde_json::Deserializer::from_str(message.content.get())
        .deserialize_seq(Blocks(allow_thinking))
        .map_err(|_| Protocol)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "α/reply:42";
    const OPEN: &str = r#"{"type":"text_start","contentIndex":2}"#;
    const DELTA: &str = r#"{"type":"text_delta","contentIndex":2,"delta":" \npreview"}"#;
    const END: &str = r#"{"type":"text_end","contentIndex":2,"content":"corrected","block":{"type":"text","textSignature":"private"}}"#;
    const DONE: &str = r#"{"type":"done","reason":"stop","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"revised"}]}}"#;

    fn frame(id: &str, role: &str, event: &str) -> String {
        format!(
            r#"{{"type":"message_update","messageId":"{id}","message":{{"role":"{role}"}},"assistantMessageEvent":{event}}}"#
        )
    }

    fn step(stream: &mut Stream, event: &str, review: bool) -> Result<Option<String>, Failure> {
        stream.update(frame(ID, "assistant", event).as_bytes(), review)
    }

    #[test]
    fn only_the_increment_is_visible_and_the_final_may_correct_it() {
        let mut s = Stream::default();
        let start = r#"{"type":"start","message":{"role":"assistant","content":[{"type":"text","text":"ahead"}]}}"#;
        let open = r#"{"type":"text_start","contentIndex":2,"block":{"type":"text","text":""}}"#;
        let empty = r#"{"type":"text_delta","contentIndex":2,"delta":""}"#;
        for event in [start, open, empty] {
            assert_eq!(step(&mut s, event, false), Ok(None));
        }
        assert_eq!(step(&mut s, DELTA, false), Ok(Some(" \npreview".into())));
        assert_eq!(s.finish(ID), Ok(()));
        for event in [END, DONE] {
            assert_eq!(step(&mut s, event, false), Ok(None));
        }
        assert_eq!(s.finish(ID), Ok(()));
        assert_eq!(step(&mut s, OPEN, false), Err(Protocol));
        assert_eq!(step(&mut s, DONE, false), Err(Protocol));
    }

    #[test]
    fn updates_and_final_share_one_bounded_identity() {
        let mut s = Stream::default();
        assert_eq!(s.finish(ID), Ok(()));
        assert_eq!(s.finish(&"a".repeat(MAX_ID_BYTES)), Ok(()));
        for id in ["", "  ", &"a".repeat(MAX_ID_BYTES + 1)] {
            assert_eq!(s.finish(id), Err(Protocol));
            assert_eq!(
                s.update(frame(id, "assistant", OPEN).as_bytes(), false),
                Err(Protocol)
            );
        }
        assert_eq!(step(&mut s, OPEN, false), Ok(None));
        assert_eq!(s.finish("other"), Err(Protocol));
        for line in [
            frame("other", "assistant", DELTA),
            frame(ID, "user", DELTA),
            frame(ID, "toolResult", DELTA),
            frame(ID, "assistant", DELTA).replace(r#""messageId""#, r#""id""#),
            frame(ID, "assistant", DELTA).replace(r#"{"role":"assistant"}"#, r#"["assistant"]"#),
        ] {
            assert_eq!(s.update(line.as_bytes(), false), Err(Protocol));
        }
    }

    #[test]
    fn indices_cannot_be_reused_or_crossed() {
        let mut s = Stream::default();
        let later = r#"{"type":"text_start","contentIndex":4}"#;
        assert_eq!(step(&mut s, DELTA, true), Err(Protocol));
        assert_eq!(step(&mut s, END, true), Err(Protocol));
        assert_eq!(step(&mut s, OPEN, true), Ok(None));
        for event in [
            OPEN,
            later,
            DONE,
            r#"{"type":"start","message":{"role":"assistant","content":[]}}"#,
            r#"{"type":"thinking_start","contentIndex":3}"#,
            r#"{"type":"thinking_delta","contentIndex":2,"delta":"private"}"#,
            r#"{"type":"text_delta","contentIndex":3,"delta":"wrong"}"#,
            r#"{"type":"text_end","contentIndex":1,"content":"wrong"}"#,
        ] {
            assert_eq!(step(&mut s, event, true), Err(Protocol), "{event}");
        }
        assert_eq!(step(&mut s, END, true), Ok(None));
        for event in [
            OPEN,
            DELTA,
            END,
            r#"{"type":"text_start","contentIndex":1}"#,
        ] {
            assert_eq!(step(&mut s, event, true), Err(Protocol), "{event}");
        }
        assert_eq!(step(&mut s, later, true), Ok(None));
        assert_eq!(step(&mut s, DELTA, true), Err(Protocol));
        let open = |i| format!(r#"{{"type":"text_start","contentIndex":{i}}}"#);
        assert_eq!(
            step(&mut Stream::default(), &open(MAX_BLOCKS - 1), false),
            Ok(None)
        );
        assert_eq!(
            step(&mut Stream::default(), &open(MAX_BLOCKS), false),
            Err(Oversize)
        );
    }

    #[test]
    fn private_blocks_are_review_only_and_never_text_sources() {
        let mut s = Stream::default();
        let start = r#"{"type":"start","message":{"role":"assistant","content":[{"type":"thinking","thinking":"secret"}]}}"#;
        let open = r#"{"type":"thinking_start","contentIndex":2,"block":{"type":"thinking","thinking":""}}"#;
        let delta = r#"{"type":"thinking_delta","contentIndex":2,"delta":"private\n"}"#;
        let end = r#"{"type":"thinking_end","contentIndex":2,"content":"secret","block":{"type":"thinking","thinkingSignature":"hidden"}}"#;
        for event in [start, open] {
            assert_eq!(step(&mut Stream::default(), event, false), Err(Protocol));
            assert_eq!(step(&mut s, event, true), Ok(None));
        }
        assert_eq!(step(&mut s, DELTA, true), Err(Protocol));
        assert_eq!(step(&mut s, END, true), Err(Protocol));
        for event in [delta, end] {
            assert_eq!(step(&mut s, event, true), Ok(None));
        }
        assert_eq!(step(&mut s, OPEN, true), Err(Protocol));
        let next = r#"{"type":"text_start","contentIndex":3}"#;
        assert_eq!(step(&mut s, next, true), Ok(None));
        let visible = r#"{"type":"text_delta","contentIndex":3,"delta":"answer"}"#;
        assert_eq!(step(&mut s, visible, true), Ok(Some("answer".into())));
    }

    #[test]
    fn malformed_or_conflicting_updates_cannot_publish_text() {
        for event in [
            r#"{"type":"text_start","contentIndex":2,"block":{"type":"thinking","thinking":""}}"#,
            r#"{"type":"text_start","contentIndex":2,"block":{"type":"text","text":"secret"}}"#,
            r#"{"type":"text_start","contentIndex":2,"block":null}"#,
            r#"{"type":"toolcall_start","contentIndex":2}"#,
            r#"{"type":"start","message":{"role":"user","content":[]}}"#,
            r#"{"type":"done","reason":"stop","message":{"role":"assistant","stopReason":"error","content":[]}}"#,
        ] {
            assert_eq!(step(&mut Stream::default(), event, true), Err(Protocol));
        }
        for event in [
            r#"{"type":"text_delta","delta":"bad"}"#,
            r#"{"type":"text_delta","contentIndex":2,"delta":"x","delta":"y"}"#,
            r#"{"type":"text_delta","contentIndex":2,"contentIndex":3,"delta":"bad"}"#,
            r#"{"type":"text_delta","contentIndex":2,"delta":"bad","partial":{}}"#,
            r#"{"type":"text_delta","contentIndex":2,"delta":"bad","content":"other"}"#,
            r#"{"type":"text_delta","contentIndex":2,"delta":"bad","block":{"type":"text"}}"#,
            r#"{"type":"text_delta","contentIndex":2,"delta":"\u0000"}"#,
            r#"{"type":"text_delta","contentIndex":2,"delta":7}"#,
            r#"{"type":"text_end","contentIndex":2,"content":"\ud800"}"#,
        ] {
            let mut s = Stream::default();
            assert_eq!(step(&mut s, OPEN, true), Ok(None));
            assert_eq!(step(&mut s, event, true), Err(Protocol), "{event}");
        }
    }

    #[test]
    fn error_updates_terminate_even_during_an_open_block() {
        for (reason, failure) in [("aborted", Cancellation), ("error", Exit)] {
            let mut s = Stream::default();
            assert_eq!(step(&mut s, OPEN, false), Ok(None));
            let event = format!(
                r#"{{"type":"error","reason":"{reason}","error":{{"role":"assistant","stopReason":"{reason}","content":[],"errorMessage":"private"}}}}"#
            );
            assert_eq!(step(&mut s, &event, false), Err(failure));
        }
    }
}
