use serde::Deserialize;
use serde_json::value::RawValue;

use super::Failure::{self, Cancellation, Oversize, Protocol, Storage};
use super::history::answer::{Error, Source, read_text, validate_hidden_text};

mod stream;

pub(super) const REVIEW: &str = "review";

#[derive(Default)]
pub(super) struct Answer<'a> {
    chat_id: Option<&'a str>,
    acked: bool,
    stream: stream::Stream,
    text: Option<String>,
    result: bool,
    settled: bool,
    dead: bool,
    pub(super) delta: Option<String>,
    pub(super) tokens: Option<cataly_protocol::TokenUsage>,
}

#[derive(Deserialize)]
struct Head<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
}
#[derive(Deserialize)]
struct Response<'a> {
    command: &'a str,
    id: &'a str,
    success: bool,
    #[serde(default, borrow)]
    data: Option<&'a RawValue>,
}
#[derive(Deserialize)]
struct Data {
    #[serde(rename = "agentInvoked")]
    agent_invoked: Option<bool>,
}
#[derive(Deserialize)]
struct MessageEnd<'a> {
    #[serde(rename = "messageId")]
    message_id: &'a str,
    #[serde(borrow)]
    message: &'a RawValue,
}
#[derive(Deserialize)]
struct Role<'a> {
    role: &'a str,
}
#[derive(Deserialize)]
struct PromptResult<'a> {
    id: &'a str,
    status: &'a str,
    #[serde(rename = "agentInvoked")]
    agent_invoked: bool,
    #[serde(rename = "sessionSettled")]
    session_settled: bool,
}
#[derive(Deserialize)]
struct Notice<'a> {
    level: &'a str,
    source: &'a str,
}

pub(super) fn obj<'a, T: Deserialize<'a>>(raw: &'a [u8]) -> Result<T, Failure> {
    if raw.trim_ascii_start().first() != Some(&b'{') {
        return Err(Protocol);
    }
    serde_json::from_slice(raw).map_err(|_| Protocol)
}

pub(super) fn idle(line: &[u8]) -> Result<(), Failure> {
    match obj::<Head>(line)?.kind {
        "session_settled" | "available_commands_update" => Ok(()),
        _ => Err(Protocol),
    }
}

impl<'id> Answer<'id> {
    pub(super) fn new(chat_id: Option<&'id str>) -> Self {
        Self {
            chat_id,
            ..Self::default()
        }
    }

    fn done(&self) -> bool {
        self.acked && self.text.is_some() && self.result && self.settled
    }

    pub(super) fn accept(&mut self, line: &[u8]) -> Result<bool, Failure> {
        if self.dead {
            return Err(Protocol);
        }
        let step = self.step(line);
        self.dead = step.is_err();
        step
    }

    fn step(&mut self, line: &[u8]) -> Result<bool, Failure> {
        let head: Head = obj(line)?;
        let done = self.done();
        match head.kind {
            "available_commands_update" => {}
            "notice" => {
                let e: Notice = obj(line)?;
                return Err(if e.source == "session-persistence" && e.level == "error" {
                    Storage
                } else {
                    Protocol
                });
            }
            "session_settled" if done => {}
            // OMP can emit a redundant, untagged settle after a completed
            // prompt_result. It can cross the next write, but is not evidence
            // for the new request. Only its own correlated result can settle it.
            "session_settled" if self.chat_id.is_some() && !self.acked && self.text.is_none() => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct IdleNotice<'a> {
                    #[serde(rename = "type")]
                    _kind: &'a str,
                }
                obj::<IdleNotice>(line)?;
            }
            _ if done => return Err(Protocol),
            "response" => self.ack(obj(line)?)?,
            "message_update" if !self.result && self.text.is_none() => {
                self.delta = self.stream.update(line, self.chat_id.is_none())?;
            }
            "message_end" => self.message(obj(line)?)?,
            "prompt_result" => self.prompt_result(obj(line)?)?,
            "session_settled" if self.result => self.settled = true,
            _ => return Err(Protocol),
        }
        Ok(self.done())
    }

    fn ack(&mut self, r: Response) -> Result<(), Failure> {
        if self.acked
            || r.command != "prompt"
            || r.id != self.chat_id.unwrap_or(REVIEW)
            || !r.success
        {
            return Err(Protocol);
        }
        if let Some(raw) = r.data {
            let data: Data = obj(raw.get().as_bytes())?;
            if data.agent_invoked == Some(false) {
                return Err(Protocol);
            }
        }
        self.acked = true;
        Ok(())
    }

    fn message(&mut self, m: MessageEnd) -> Result<(), Failure> {
        if m.message_id.trim().is_empty() || self.result {
            return Err(Protocol);
        }
        let raw = m.message.get().as_bytes();
        match obj::<Role>(raw)?.role {
            "user" => return Ok(()),
            "assistant" if self.text.is_none() => {}
            _ => return Err(Protocol),
        }
        let source = Source::Rpc {
            chat: self.chat_id.is_some(),
        };
        self.tokens = super::usage::parse(m.message)?;
        self.stream.finish(m.message_id)?;
        self.text = Some(read_text(m.message, source)?);
        Ok(())
    }
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        match error {
            Error::Protocol => Protocol,
            Error::Oversize => Oversize,
            Error::Cancellation => Cancellation,
            Error::Exit => Failure::Exit,
        }
    }
}

impl Answer<'_> {
    fn prompt_result(&mut self, r: PromptResult) -> Result<(), Failure> {
        if self.result || !self.acked || r.id != self.chat_id.unwrap_or(REVIEW) {
            return Err(Protocol);
        }
        match r.status {
            "completed" => {}
            "aborted" => return Err(Cancellation),
            "error" => return Err(Failure::Exit),
            _ => return Err(Protocol),
        }
        if !r.agent_invoked || self.text.is_none() {
            return Err(Protocol);
        }
        self.result = true;
        self.settled = r.session_settled;
        Ok(())
    }

    pub(super) fn finish(self) -> Result<String, Failure> {
        if self.dead || !self.done() {
            return Err(Protocol);
        }
        self.text.ok_or(Protocol)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cataly_protocol::{MAX_BLOCKS, MAX_TEXT};

    const ACK: &[u8] = br#"{"type":"response","command":"prompt","id":"review","success":true}"#;
    const MSG: &[u8] = br#"{"type":"message_end","messageId":"m1","message":{"role":"assistant","stopReason":"stop","content":[{"type":"thinking","thinking":"x"},{"type":"text","text":"ok"}]}}"#;
    const DONE: &[u8] = br#"{"type":"prompt_result","id":"review","status":"completed","agentInvoked":true,"sessionSettled":true}"#;
    const PENDING: &[u8] = br#"{"type":"prompt_result","id":"review","status":"completed","agentInvoked":true,"sessionSettled":false}"#;
    const FAILED: &[u8] = br#"{"type":"prompt_result","id":"review","status":"error","agentInvoked":true,"sessionSettled":true}"#;
    const SETTLED: &[u8] = br#"{"type":"session_settled"}"#;

    fn run(lines: &[&[u8]]) -> Result<String, Failure> {
        let mut a = Answer::default();
        for line in lines {
            a.accept(line)?;
        }
        a.finish()
    }

    #[test]
    fn a_final_correction_cannot_cross_message_ids() {
        let start = br#"{"type":"message_update","messageId":"m1","message":{"role":"assistant"},"assistantMessageEvent":{"type":"start","message":{"role":"assistant","content":[]}}}"#;
        let open = br#"{"type":"message_update","messageId":"m1","message":{"role":"assistant"},"assistantMessageEvent":{"type":"text_start","contentIndex":0,"block":{"type":"text","text":""}}}"#;
        let delta = br#"{"type":"message_update","messageId":"m1","message":{"role":"assistant"},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"draft"}}"#;
        let foreign = br#"{"type":"message_end","messageId":"m2","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"other"}]}}"#;
        assert_eq!(
            run(&[ACK, start, open, delta, MSG, DONE]).as_deref(),
            Ok("ok")
        );
        assert_eq!(
            run(&[ACK, start, open, delta, foreign, DONE]),
            Err(Protocol)
        );
    }

    #[test]
    fn accepts_early_message_and_late_settle() {
        assert!(matches!(run(&[ACK, MSG, DONE]).as_deref(), Ok("ok")));
        assert!(matches!(
            run(&[MSG, ACK, PENDING, SETTLED, SETTLED]).as_deref(),
            Ok("ok")
        ));
    }

    fn review(message: &str) -> Result<String, Failure> {
        let line = format!(r#"{{"type":"message_end","messageId":"m","message":{message}}}"#);
        run(&[ACK, line.as_bytes(), DONE])
    }

    fn message(parts: &str) -> String {
        format!(r#"{{"role":"assistant","stopReason":"stop","content":[{parts}]}}"#)
    }

    #[test]
    fn rpc_counts_empty_and_hidden_parts_but_archive_keeps_legacy_answers() {
        let mut parts = r#"{"type":"text","text":"x"},{"type":"thinking"}"#.to_owned();
        parts.push_str(&r#",{"type":"text","text":""}"#.repeat(MAX_BLOCKS as usize - 2));
        assert_eq!(review(&message(&parts)).as_deref(), Ok("x"));
        parts.push_str(r#",{"type":"text","text":""}"#);
        let over = message(&parts);
        assert_eq!(review(&over), Err(Oversize));
        let archived = serde_json::from_str(&over).unwrap();
        assert_eq!(read_text(archived, Source::Archive).as_deref(), Ok("x"));
    }

    #[test]
    fn aggregate_limit_counts_decoded_utf8_bytes() {
        let prefix = "x".repeat(MAX_TEXT - 3);
        let mut parts =
            format!(r#"{{"type":"text","text":"{prefix}"}},{{"type":"text","text":"\uac00"}}"#);
        assert_eq!(review(&message(&parts)).unwrap(), format!("{prefix}가"));
        parts.push_str(r#",{"type":"text","text":"!"},{"type":"text","text":""}"#);
        assert_eq!(review(&message(&parts)), Err(Oversize));
    }

    #[test]
    fn private_text_is_not_an_answer_or_part_of_its_byte_budget() {
        let private = r#"\u0043ANARY"#.repeat(MAX_TEXT / 6 + 1);
        let parts = format!(
            r#"{{"text":"{private}\ud834\udd1e\\uD800","type":"thinking","thinking":"CANARY"}},
               {{"type":"text","text":"  \uac00\r","signature":"CANARY"}},
               {{"type":"text","text":"\n\n[Session persistence truncated large content]"}}"#
        );
        let json = message(&parts);
        let expected = "  가\r\n\n[Session persistence truncated large content]";
        assert_eq!(review(&json).as_deref(), Ok(expected));
        let archived = serde_json::from_str(&json).unwrap();
        assert_eq!(
            read_text(archived, Source::Archive).as_deref(),
            Ok(expected)
        );
        assert_eq!(
            review(&message(r#"{"type":"thinking","text":"CANARY"}"#)),
            Err(Protocol)
        );
    }

    #[test]
    fn invalid_parts_never_yield_a_partial_answer() {
        for part in [
            r#"["text","positional"]"#,
            "null",
            r#"{"type":"text"}"#,
            r#"{"type":"text","text":null}"#,
            r#"{"type":"text","text":[{"type":"text","text":"nested"}]}"#,
            r#"{"type":"text","text":"\ud800"}"#,
            r#"{"type":"text","text":"\u0000"}"#,
            r#"{"type":"text","text":"a","text":"b"}"#,
            r#"{"type":"thinking","type":"text","text":"CANARY"}"#,
            r#"{"type":"thinking","text":42}"#,
            r#"{"type":"thinking","text":"\ud800x\udc00"}"#,
            r#"{"type":"thinking","text":"\udfff"}"#,
            r#"{"type":"thinking","text":"\ud800"}"#,
            r#"{"type":"redacted_thinking"}"#,
            r#"{"type":"toolCall"}"#,
        ] {
            let json = message(&format!(r#"{{"type":"text","text":"partial"}},{part}"#));
            assert_eq!(review(&json), Err(Protocol), "{part}");
            let archived = serde_json::from_str(&json).unwrap();
            assert_eq!(
                read_text(archived, Source::Archive),
                Err(Error::Protocol),
                "{part}"
            );
        }
    }

    #[test]
    fn unexpected_charge_blocks_even_an_incomplete_answer() {
        for reason in ["stop", "length", "error"] {
            let frame = format!(
                r#"{{"role":"assistant","stopReason":"{reason}","usage":{{"cost":{{"total":0.01}}}},"content":[{{"type":"text","text":"ok"}}]}}"#
            );
            assert_eq!(
                review(&frame),
                Err(Failure::ProviderHold(
                    cataly_protocol::ProviderHold::Payment
                ))
            );
        }
    }

    #[test]
    fn final_requires_an_assistant_array_and_a_successful_stop() {
        for json in [
            r#"{"role":"assistant","stopReason":"stop","content":"not an array"}"#,
            r#"{"role":"assistant","stopReason":"stop","content":[]}"#,
            r#"{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":" \n"}]}"#,
            r#"{"role":"system","stopReason":"stop","content":[{"type":"text","text":"x"}]}"#,
        ] {
            assert_eq!(review(json), Err(Protocol), "{json}");
        }
        let partial =
            r#"{"role":"assistant","stopReason":"length","content":[{"type":"text","text":"x"}]}"#;
        assert_eq!(review(partial), Err(Oversize));
        assert_eq!(
            read_text(serde_json::from_str(partial).unwrap(), Source::Archive),
            Err(Error::Protocol)
        );
        assert_eq!(
            review(r#"{"role":"assistant","stopReason":"aborted","content":[]}"#),
            Err(Cancellation)
        );
        assert_eq!(
            review(r#"{"role":"assistant","stopReason":"error","content":[]}"#),
            Err(Failure::Exit)
        );
    }

    #[test]
    fn rejects_mismatched_id() {
        let ack = br#"{"type":"response","command":"prompt","id":"other","success":true}"#;
        assert!(matches!(run(&[ack, MSG, DONE]), Err(Protocol)));
    }

    #[test]
    fn chat_requires_this_turn_and_text_only() {
        let ack = br#"{"type":"response","command":"prompt","id":"second","success":true}"#;
        let msg = br#"{"type":"message_end","messageId":"m2","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"ok"}]}}"#;
        let mut answer = Answer::new(Some("second"));
        assert_eq!(answer.accept(ACK), Err(Protocol));
        let mut answer = Answer::new(Some("second"));
        assert_eq!(answer.accept(MSG), Err(Protocol));
        let mut answer = Answer::new(Some("second"));
        answer.accept(ack).unwrap();
        answer.accept(msg).unwrap();
        assert_eq!(answer.accept(DONE), Err(Protocol));
        assert_eq!(idle(DONE), Err(Protocol));
    }

    #[test]
    fn prior_idle_notification_crossing_next_write_cannot_settle_the_new_turn() {
        let mut answer = Answer::new(Some("second"));
        let ack = br#"{"id":"second","type":"response","command":"prompt","success":true}"#;
        let msg=br#"{"type":"message_end","messageId":"m2","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"second answer"}]}}"#;
        let result=br#"{"type":"prompt_result","id":"second","status":"completed","agentInvoked":true,"sessionSettled":false}"#;
        for line in [SETTLED, ack, msg, result] {
            assert_eq!(answer.accept(line), Ok(false));
        }
        assert_eq!(answer.accept(SETTLED), Ok(true));
        assert_eq!(answer.finish().as_deref(), Ok("second answer"));
    }

    #[test]
    fn rejects_ack_only_failed_and_duplicates() {
        assert!(matches!(run(&[ACK]), Err(Protocol)));
        assert!(matches!(run(&[ACK, MSG, FAILED]), Err(Failure::Exit)));
        assert!(matches!(run(&[ACK, MSG, MSG, DONE]), Err(Protocol)));
        assert!(matches!(run(&[ACK, MSG, DONE, DONE]), Err(Protocol)));
    }

    #[test]
    fn rejects_truncated_and_misordered_settle() {
        assert!(matches!(
            run(&[ACK, MSG, br#"{"type":"prompt_res"#]),
            Err(Protocol)
        ));
        assert!(matches!(run(&[ACK, MSG, PENDING]), Err(Protocol)));
        assert!(matches!(run(&[ACK, MSG, SETTLED, PENDING]), Err(Protocol)));
    }
}
