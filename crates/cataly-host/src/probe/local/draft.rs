//! One assistant proposal, never a tool-using conversation. Concurrent writes
//! have independent evidence, but only one decision may be outstanding.
use super::{Failure, Pipes, answer::obj, dialogue::Input, supervise, usage};
use crate::{probe::receipt::storage, project::unchanged};
use cataly_protocol as wire;
use rustix::fs::{AtFlags, Stat, fstat, statat};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::value::RawValue;
use std::{borrow::Cow, io, os::fd::OwnedFd, path::Path, sync::atomic::AtomicBool};

async fn next(pipes: &mut Pipes) -> Result<&[u8], Failure> {
    pipes.line.clear();
    if !supervise::read_frame(&mut pipes.reader, &mut pipes.line).await? {
        return Err(Failure::Exit);
    }
    Ok(&pipes.line)
}

fn ack(line: &[u8], id: &str) -> Result<(), Failure> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Ack<'a> {
        r#type: &'a str,
        command: &'a str,
        id: &'a str,
        success: bool,
    }
    let a: Ack = obj(line)?;
    if a.r#type != "response" || a.command != "prompt" || a.id != id || !a.success {
        return Err(Failure::Protocol);
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MessageEnd<'a> {
    r#type: &'a str,
    message_id: &'a str,
    #[serde(borrow)]
    message: &'a RawValue,
}

// A frame containing thousands of tiny values must not allocate a pointer
// for each of them before we reject the proposal.
fn parts<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<&'de RawValue>, D::Error> {
    struct Parts;
    impl<'de> serde::de::Visitor<'de> for Parts {
        type Value = Vec<&'de RawValue>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("bounded draft parts")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut parts = Vec::new();
            while let Some(part) = seq.next_element()? {
                if parts.len() == wire::MAX_DRAFT_FILES as usize {
                    return Err(serde::de::Error::custom("too many draft parts"));
                }
                parts.push(part);
            }
            Ok(parts)
        }
    }
    d.deserialize_seq(Parts)
}

impl<'a> MessageEnd<'a> {
    fn parts(&self, role: &str, stop: Option<&str>) -> Result<Vec<&'a RawValue>, Failure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Message<'a> {
            role: &'a str,
            stop_reason: Option<&'a str>,
            #[serde(borrow, deserialize_with = "parts")]
            content: Vec<&'a RawValue>,
        }
        let m: Message = obj(self.message.get().as_bytes())?;
        if self.r#type != "message_end"
            || !wire::valid_transcript_session(self.message_id)
            || m.role != role
            || m.stop_reason != stop
        {
            return Err(Failure::Protocol);
        }
        Ok(m.content)
    }
}

fn user(line: &[u8], prompt: &str) -> Result<String, Failure> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Text<'a> {
        r#type: &'a str,
        #[serde(borrow)]
        text: Cow<'a, str>,
    }
    let end: MessageEnd = obj(line)?;
    let parts = end.parts("user", None)?;
    let [raw] = parts.as_slice() else {
        return Err(Failure::Protocol);
    };
    let part: Text = obj(raw.get().as_bytes())?;
    if part.r#type != "text" || part.text != prompt {
        return Err(Failure::Protocol);
    }
    Ok(end.message_id.to_owned())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args<'a> {
    path: &'a str,
    #[serde(borrow)]
    content: Cow<'a, str>,
}

#[derive(PartialEq, Eq)]
enum Phase {
    Proposed,
    Started,
    Deciding,
    Approved,
}

struct Write {
    call: String,
    index: u32,
    name: &'static str,
    text: String,
    phase: Phase,
    version: Option<Stat>,
    reported: bool,
}

struct Draft {
    writes: Vec<Write>,
    // Message and UI request IDs must not alias each other or a tool call.
    ids: Vec<String>,
    encoded: Option<String>,
    tokens: Option<wire::TokenUsage>,
}

// Bound the actual JSON representation, including escapes, before asking
// permission for even the first file. Retain those exact bytes for publication.
fn encode(writes: &[Write]) -> Result<String, Failure> {
    struct Bounded(Vec<u8>);
    impl io::Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > wire::MAX_TEXT - self.0.len() {
                return Err(io::ErrorKind::FileTooLarge.into());
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut output = Bounded(Vec::new());
    serde_json::Serializer::new(&mut output)
        .collect_seq(writes.iter().map(|w| &w.text))
        .map_err(|_| Failure::Oversize)?;
    String::from_utf8(output.0).map_err(|_| Failure::Protocol)
}

impl Draft {
    fn seen(&self, id: &str) -> bool {
        self.ids.iter().any(|seen| seen == id) || self.writes.iter().any(|w| w.call == id)
    }

    fn proposed(line: &[u8], user_id: String, count: u32) -> Result<Self, Failure> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Call<'a> {
            r#type: &'a str,
            id: &'a str,
            name: &'a str,
            #[serde(borrow)]
            arguments: &'a RawValue,
            // Streaming metadata is never the source of the approved bytes.
            #[serde(rename = "partialArgs", borrow)]
            _partial: Option<&'a RawValue>,
            #[serde(rename = "streamIndex")]
            _index: Option<u32>,
        }
        let end: MessageEnd = obj(line)?;
        let tokens = usage::parse(end.message)?;
        let parts = end.parts("assistant", Some("toolUse"))?;
        if end.message_id == user_id || parts.is_empty() || parts.len() != count as usize {
            return Err(Failure::Protocol);
        }
        let mut draft = Self {
            writes: Vec::with_capacity(parts.len()),
            ids: vec![user_id, end.message_id.to_owned()],
            encoded: None,
            tokens,
        };
        let mut remaining = wire::MAX_TEXT;
        for part in parts {
            let call: Call = obj(part.get().as_bytes())?;
            if call.r#type != "toolCall"
                || call.name != "write"
                || !wire::valid_tool_call(call.id)
                || draft.seen(call.id)
            {
                return Err(Failure::Protocol);
            }
            let args: Args = obj(call.arguments.get().as_bytes())?;
            let (index, name) = (0..count)
                .filter_map(|i| wire::draft_name(count, i).map(|name| (i, name)))
                .find(|&(_, name)| name == args.path)
                .ok_or(Failure::Protocol)?;
            if draft.writes.iter().any(|w| w.index == index)
                || args.content.trim().is_empty()
                || args.content.contains('\0')
            {
                return Err(Failure::Protocol);
            }
            remaining = remaining
                .checked_sub(args.content.len())
                .ok_or(Failure::Oversize)?;
            draft.writes.push(Write {
                call: call.id.to_owned(),
                index,
                name,
                text: args.content.into_owned(),
                phase: Phase::Proposed,
                version: None,
                reported: false,
            });
        }
        if count > 1 {
            draft.writes.sort_unstable_by_key(|w| w.index);
            draft.encoded = Some(encode(&draft.writes)?);
        }
        Ok(draft)
    }

    fn write(&mut self, call: &str, phase: Phase) -> Result<&mut Write, Failure> {
        self.writes
            .iter_mut()
            .find(|w| w.call == call && w.phase == phase)
            .ok_or(Failure::Protocol)
    }

    fn started(&mut self, line: &[u8]) -> Result<(), Failure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Start<'a> {
            r#type: &'a str,
            tool_call_id: &'a str,
            tool_name: &'a str,
            #[serde(borrow)]
            args: &'a RawValue,
        }
        let s: Start = obj(line)?;
        let write = self.write(s.tool_call_id, Phase::Proposed)?;
        let args: Args = obj(s.args.get().as_bytes())?;
        if s.r#type != "tool_execution_start"
            || s.tool_name != "write"
            || args.path != write.name
            || args.content != write.text
        {
            return Err(Failure::Protocol);
        }
        write.phase = Phase::Started;
        Ok(())
    }

    fn approval<'a>(&mut self, line: &'a [u8]) -> Result<(&mut Write, &'a str), Failure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Select<'a> {
            r#type: &'a str,
            id: &'a str,
            method: &'a str,
            approval: bool,
            tool_call_id: &'a str,
            options: [&'a str; 2],
            #[serde(borrow)]
            title: &'a RawValue,
        }
        let s: Select = obj(line)?;
        if s.r#type != "extension_ui_request"
            || !wire::valid_tool_call(s.id)
            || s.method != "select"
            || !s.approval
            || self.seen(s.id)
            || s.options != ["Approve", "Deny"]
            || !s.title.get().starts_with('"')
        {
            return Err(Failure::Protocol);
        }
        // Do not render or interpret the engine's free-form title as consent.
        self.ids.push(s.id.to_owned());
        let write = self.write(s.tool_call_id, Phase::Started)?;
        write.phase = Phase::Deciding;
        Ok((write, s.id))
    }

    fn finished(&mut self, line: &[u8], scratch: &Scratch<'_>) -> Result<(), Failure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct End<'a> {
            r#type: &'a str,
            tool_call_id: &'a str,
            tool_name: &'a str,
            is_error: bool,
            #[serde(borrow)]
            result: &'a RawValue,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Output<'a> {
            #[serde(default)]
            is_error: bool,
            #[serde(rename = "content")]
            _content: serde::de::IgnoredAny,
            #[serde(borrow)]
            details: &'a RawValue,
        }
        let end: End = obj(line)?;
        let write = self.write(end.tool_call_id, Phase::Approved)?;
        if end.r#type != "tool_execution_end"
            || end.tool_name != "write"
            || end.is_error
            || write.version.is_some()
        {
            return Err(Failure::Protocol);
        }
        let output: Output = obj(end.result.get().as_bytes())?;
        if output.is_error {
            return Err(Failure::Protocol);
        }
        scratch.check_path(output.details, write.name)?;
        let (bytes, version) = storage::read_at(&scratch.dir, write.name, write.text.len())
            .map_err(|_| Failure::Storage)?;
        if bytes != write.text.as_bytes() {
            return Err(Failure::Storage);
        }
        write.version = Some(version);
        Ok(())
    }

    fn reported(&mut self, line: &[u8], scratch: &Scratch<'_>) -> Result<(), Failure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct ResultMessage<'a> {
            role: &'a str,
            tool_call_id: &'a str,
            tool_name: &'a str,
            is_error: bool,
            #[serde(rename = "content")]
            _content: serde::de::IgnoredAny,
            #[serde(borrow)]
            details: &'a RawValue,
            #[serde(rename = "timestamp")]
            _timestamp: Option<u64>,
        }
        let end: MessageEnd = obj(line)?;
        let result: ResultMessage = obj(end.message.get().as_bytes())?;
        if self.writes.len() == 1
            || end.r#type != "message_end"
            || !wire::valid_transcript_session(end.message_id)
            || self.seen(end.message_id)
            || result.role != "toolResult"
            || result.tool_name != "write"
            || result.is_error
        {
            return Err(Failure::Protocol);
        }
        let write = self.write(result.tool_call_id, Phase::Approved)?;
        if write.reported {
            return Err(Failure::Protocol);
        }
        scratch.check_path(result.details, write.name)?;
        write.reported = true;
        self.ids.push(end.message_id.to_owned());
        Ok(())
    }

    fn event<'a>(
        &mut self,
        line: &'a [u8],
        scratch: &Scratch<'_>,
    ) -> Result<Option<(&mut Write, &'a str)>, Failure> {
        #[derive(Deserialize)]
        struct Head<'a> {
            r#type: &'a str,
        }
        match obj::<Head>(line)?.r#type {
            "tool_execution_start" => self.started(line)?,
            "extension_ui_request" => return self.approval(line).map(Some),
            "tool_execution_end" => self.finished(line, scratch)?,
            "message_end" => self.reported(line, scratch)?,
            _ => return Err(Failure::Protocol),
        }
        Ok(None)
    }

    fn complete(&self) -> bool {
        self.writes
            .iter()
            .all(|w| w.version.is_some() && (self.writes.len() == 1 || w.reported))
    }

    fn verified(mut self, scratch: &Scratch<'_>) -> Result<String, Failure> {
        // An earlier file can change while another write awaits consent.
        // Check the entire batch and the directory binding before publishing.
        let before = fstat(&scratch.dir).map_err(|_| Failure::Storage)?;
        for write in &self.writes {
            let version = write.version.as_ref().ok_or(Failure::Protocol)?;
            storage::check_at(&scratch.dir, write.name, version).map_err(|_| Failure::Storage)?;
        }
        let (_, after) = storage::pin_dir(scratch.path).map_err(|_| Failure::Storage)?;
        if !unchanged(&before, &after) {
            return Err(Failure::Storage);
        }
        match self.encoded {
            Some(text) => Ok(text),
            None => Ok(self.writes.pop().ok_or(Failure::Protocol)?.text),
        }
    }
}

struct Scratch<'a> {
    path: &'a str,
    dir: OwnedFd,
}

impl<'a> Scratch<'a> {
    fn open(workspace: &'a Path) -> Result<Self, Failure> {
        let path = workspace.to_str().ok_or(Failure::Storage)?;
        let (dir, _) = storage::pin_dir(path).map_err(|_| Failure::Storage)?;
        Ok(Self { path, dir })
    }

    // Never authorize an overwrite, even of a dangling link in scratch.
    fn vacant(&self, name: &str) -> Result<(), Failure> {
        let (_, current) = storage::pin_dir(self.path).map_err(|_| Failure::Storage)?;
        let pinned = fstat(&self.dir).map_err(|_| Failure::Storage)?;
        if current.st_dev != pinned.st_dev || current.st_ino != pinned.st_ino {
            return Err(Failure::Storage);
        }
        match statat(&self.dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => Ok(()),
            _ => Err(Failure::Storage),
        }
    }

    fn check_path(&self, raw: &RawValue, name: &str) -> Result<(), Failure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Details<'a> {
            resolved_path: &'a str,
        }
        let details: Details = obj(raw.get().as_bytes())?;
        if details.resolved_path.rsplit_once('/') != Some((self.path, name)) {
            return Err(Failure::Protocol);
        }
        Ok(())
    }
}

pub(super) async fn run(
    pipes: &mut Pipes,
    input: &Input,
    worker: &super::Worker<'_>,
    started: &AtomicBool,
) -> Result<String, Failure> {
    let count = input.job.draft;
    if wire::draft_name(count, 0).is_none() {
        return Err(Failure::Protocol);
    }
    let scratch = Scratch::open(worker.workspace)?;
    #[derive(Serialize)]
    struct Response<'a> {
        r#type: &'static str,
        id: &'a str,
        value: &'static str,
    }
    pipes
        .send_prompt(&input.id, &input.text, started, Some(&input.job), || {
            input.verify()
        })
        .await?;
    ack(next(pipes).await?, &input.id)?;
    let user_id = user(next(pipes).await?, &input.text)?;
    let mut draft = Draft::proposed(next(pipes).await?, user_id, count)?;
    while !draft.complete() {
        let Some((write, id)) = draft.event(next(pipes).await?, &scratch)? else {
            continue;
        };
        input.verify_live()?;
        scratch.vacant(write.name)?;
        let allow = input
            .job
            .ask_draft(&write.call, &write.text, write.index)
            .await?;
        let mut response = serde_json::to_vec(&Response {
            r#type: "extension_ui_response",
            id,
            value: if allow { "Approve" } else { "Deny" },
        })
        .map_err(|_| Failure::Protocol)?;
        response.push(b'\n');
        // A single nonblocking pipe write transfers the whole decision or
        // fails closed. Never retry after EAGAIN or a lost permission.
        if response.len() > libc::PIPE_BUF {
            return Err(Failure::Oversize);
        }
        let stdin = pipes.stdin.as_ref().ok_or(Failure::Spawn)?;
        let send = || match rustix::io::write(stdin, &response) {
            Ok(n) if n == response.len() => Ok(()),
            _ => Err(Failure::Io),
        };
        if !allow {
            send()?;
            return Err(Failure::Denied);
        }
        scratch.vacant(write.name)?;
        input.verify_live()?;
        input.job.send_write_approval(&worker.endpoint.hold, send)?;
        write.phase = Phase::Approved;
    }
    let tokens = draft.tokens.take();
    let text = draft.verified(&scratch)?;
    if let Some(tokens) = tokens {
        input.job.report(tokens);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::fs;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};

    fn proposal(parts: Value, count: u32) -> Result<Draft, Failure> {
        let frame = json!({"type":"message_end","messageId":"a","message":{
            "role":"assistant","stopReason":"toolUse","content":parts
        }});
        Draft::proposed(frame.to_string().as_bytes(), "u".into(), count)
    }

    fn call(id: &str, path: &str, text: &str) -> Value {
        json!({"type":"toolCall","id":id,"name":"write","arguments":{"path":path,"content":text}})
    }

    fn proposed() -> Draft {
        proposal(json!([call("call_A", "draft.txt", "line\n")]), 1).unwrap()
    }

    fn start(call: &Value) -> Value {
        json!({"type":"tool_execution_start","toolCallId":call["id"],"toolName":"write",
            "args":call["arguments"]})
    }

    fn select(call: &str, id: &str) -> Value {
        json!({"type":"extension_ui_request","id":id,"method":"select",
            "toolCallId":call,"options":["Approve","Deny"],"approval":true,"title":"untrusted"})
    }

    fn private_dir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap()
    }

    fn put(path: &Path, text: &str) {
        use std::io::Write;
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    #[test]
    fn rejects_wrong_prompt_and_multiple_or_positional_calls() {
        let reply = br#"{"type":"response","command":"prompt","id":"other","success":true}"#;
        assert!(ack(reply, "active").is_err());
        let user_event = br#"{"type":"message_end","messageId":"u","message":{"role":"user","content":[{"type":"text","text":"injected"}]}}"#;
        assert!(user(user_event, "requested").is_err());
        let call = json!({"type":"toolCall","id":"call_A","name":"write","arguments":{"path":"draft.txt","content":"ok"}});
        let mut positional = call.clone();
        positional["arguments"] = json!(["draft.txt", "ok"]);
        for parts in [json!([call, call]), json!([positional]), json!([[call]])] {
            assert!(proposal(parts, 1).is_err());
        }
    }

    #[test]
    fn refuses_retargeting_or_changing_the_approved_bytes() {
        let mut start = start(&call("call_A", "draft.txt", "line\n"));
        proposed().started(start.to_string().as_bytes()).unwrap();
        for args in [
            json!({"path":"../draft.txt","content":"line\n"}),
            json!({"path":"draft.txt","content":"line"}),
            json!({"path":"draft.txt","content":"line\n","append":true}),
        ] {
            start["args"] = args;
            assert!(proposed().started(start.to_string().as_bytes()).is_err());
        }
    }

    #[test]
    fn only_a_direct_correlated_binary_approval_is_actionable() {
        let started = || {
            let mut draft = proposed();
            let frame = start(&call("call_A", "draft.txt", "line\n"));
            draft.started(frame.to_string().as_bytes()).unwrap();
            draft
        };
        let select = select("call_A", "request_B");
        assert_eq!(
            started().approval(select.to_string().as_bytes()).unwrap().1,
            "request_B"
        );
        let nested = json!({"type":"extension_ui_request","request":select});
        assert!(started().approval(nested.to_string().as_bytes()).is_err());
        for (field, value) in [
            ("toolCallId", json!("call_B")),
            ("method", json!("confirm")),
            ("approval", json!(false)),
            ("options", json!(["Approve", "Deny", "Always"])),
            ("request", select.clone()),
        ] {
            let mut altered = select.clone();
            altered[field] = value;
            assert!(started().approval(altered.to_string().as_bytes()).is_err());
        }
    }

    #[test]
    fn success_requires_the_exact_regular_scratch_file_and_result() {
        let dir = private_dir();
        let scratch = Scratch::open(dir.path()).unwrap();
        let path = dir.path().join("draft.txt");
        let mut draft = proposed();
        draft.writes[0].phase = Phase::Approved;
        let mut end = json!({"type":"tool_execution_end","toolCallId":"call_A","toolName":"write",
            "isError":false,"result":{"content":[],"details":{"resolvedPath":path}}});
        let frame = end.to_string();
        let other = dir.path().join("other");
        put(&other, "line\n");
        symlink(&other, &path).unwrap();
        assert!(scratch.vacant("draft.txt").is_err());
        assert!(draft.finished(frame.as_bytes(), &scratch).is_err());
        fs::rename(&other, &path).unwrap();
        end["result"]["details"] = json!([path]);
        assert!(
            draft
                .finished(end.to_string().as_bytes(), &scratch)
                .is_err()
        );
        end["result"]["details"] = json!({"resolvedPath":other});
        assert!(
            draft
                .finished(end.to_string().as_bytes(), &scratch)
                .is_err()
        );
        fs::write(&path, b"fake\n").unwrap();
        assert!(draft.finished(frame.as_bytes(), &scratch).is_err());
        fs::write(&path, b"line\n").unwrap();
        draft.finished(frame.as_bytes(), &scratch).unwrap();
        assert!(draft.complete());
        assert_eq!(draft.verified(&scratch).unwrap(), "line\n");
    }

    #[test]
    fn a_set_is_a_bijection_of_native_calls_and_exact_names() {
        let first = call("one", "draft-1.txt", "first");
        let second = call("two", "draft-2.txt", "second");
        for parts in [
            json!([first]),
            json!([first, second, second]),
            json!([first, call("two", "draft-1.txt", "duplicate path")]),
            json!([first, call("one", "draft-2.txt", "duplicate id")]),
            json!([first, call("a", "draft-2.txt", "message id")]),
            json!([first, call("two", "draft.txt", "single")]),
            json!([first, call("two", "draft-3.txt", "outside")]),
            json!([first, call("two", "./draft-2.txt", "alias")]),
            json!([first, call("two", "draft-2.txt", "\0")]),
            json!([first, {"type":"text","text":"other"}]),
        ] {
            assert!(proposal(parts, 2).is_err());
        }
        let mut other = second;
        other["name"] = json!("bash");
        assert!(proposal(json!([first, other]), 2).is_err());
    }

    #[test]
    fn rejects_oversized_escaped_result_before_any_decision() {
        // Two quoted strings, brackets, comma, a one-byte second file.
        let quoted = "\"".repeat((wire::MAX_TEXT - 8) / 2);
        let parts = |s: &str| {
            json!([
                call("one", "draft-1.txt", s),
                call("two", "draft-2.txt", "x")
            ])
        };
        assert_eq!(
            proposal(parts(&quoted), 2).unwrap().encoded.unwrap().len(),
            wire::MAX_TEXT
        );
        assert!(matches!(
            proposal(parts(&(quoted + "x")), 2),
            Err(Failure::Oversize)
        ));
    }

    fn end(call: &Value, dir: &Path) -> Value {
        let path = dir.join(call["arguments"]["path"].as_str().unwrap());
        json!({"type":"tool_execution_end","toolCallId":call["id"],"toolName":"write",
            "isError":false,"result":{"content":[],"details":{"resolvedPath":path}}})
    }

    fn report(call: &Value, dir: &Path, id: &str) -> Value {
        json!({"type":"message_end","messageId":id,"message":{
            "role":"toolResult","toolCallId":call["id"],"toolName":"write",
            "isError":false,"content":[],"details":end(call, dir)["result"]["details"]
        }})
    }

    #[test]
    fn correlates_interleaved_evidence_and_publishes_only_in_file_order() {
        let dir = private_dir();
        let scratch = Scratch::open(dir.path()).unwrap();
        let first = call("one", "draft-1.txt", "a\"\n");
        let second = call("two", "draft-2.txt", "둘");
        let mut draft = proposal(json!([second, first]), 2).unwrap();
        for call in [&first, &second] {
            draft
                .event(start(call).to_string().as_bytes(), &scratch)
                .unwrap();
        }
        for (id, call, index, text) in [("req2", "two", 1, "둘"), ("req1", "one", 0, "a\"\n")] {
            let frame = select(call, id).to_string();
            let (write, request) = draft.event(frame.as_bytes(), &scratch).unwrap().unwrap();
            assert_eq!(
                (request, write.call.as_str(), write.index),
                (id, call, index)
            );
            assert_eq!(write.text, text);
            put(&dir.path().join(write.name), text);
            write.phase = Phase::Approved;
        }
        for frame in [
            end(&first, dir.path()),
            report(&second, dir.path(), "r2"),
            report(&first, dir.path(), "r1"),
            end(&second, dir.path()),
        ] {
            assert!(!draft.complete());
            draft.event(frame.to_string().as_bytes(), &scratch).unwrap();
        }
        assert!(draft.complete());
        assert_eq!(draft.verified(&scratch).unwrap(), r#"["a\"\n","둘"]"#);
    }

    #[test]
    fn refuses_crossed_arguments_replayed_ids_and_unapproved_results() {
        let dir = private_dir();
        let scratch = Scratch::open(dir.path()).unwrap();
        let first = call("one", "draft-1.txt", "A");
        let second = call("two", "draft-2.txt", "B");
        let mut draft = proposal(json!([first, second]), 2).unwrap();
        let mut crossed = start(&second);
        crossed["toolCallId"] = json!("one");
        assert!(draft.started(crossed.to_string().as_bytes()).is_err());
        assert!(
            draft
                .approval(select("one", "early").to_string().as_bytes())
                .is_err()
        );
        for call in [&first, &second] {
            let frame = start(call).to_string();
            draft.started(frame.as_bytes()).unwrap();
            assert!(draft.started(frame.as_bytes()).is_err());
        }
        let approve = select("one", "grant").to_string();
        let (write, _) = draft.approval(approve.as_bytes()).unwrap();
        write.phase = Phase::Approved;
        for (call, id) in [
            ("two", "grant"),
            ("two", "one"),
            ("two", "u"),
            ("one", "again"),
        ] {
            assert!(
                draft
                    .approval(select(call, id).to_string().as_bytes())
                    .is_err()
            );
        }
        put(&dir.path().join("draft-1.txt"), "A");
        put(&dir.path().join("draft-2.txt"), "B");
        let mut bad = end(&first, dir.path());
        bad["isError"] = json!(true);
        for frame in [
            bad,
            end(&second, dir.path()),
            report(&second, dir.path(), "r2"),
        ] {
            assert!(draft.event(frame.to_string().as_bytes(), &scratch).is_err());
        }
        let done = end(&first, dir.path()).to_string();
        draft.finished(done.as_bytes(), &scratch).unwrap();
        assert!(draft.finished(done.as_bytes(), &scratch).is_err());
        for id in ["grant", "u", "a", "two"] {
            let frame = report(&first, dir.path(), id).to_string();
            assert!(draft.reported(frame.as_bytes(), &scratch).is_err());
        }
        let first_report = report(&first, dir.path(), "r1").to_string();
        draft.reported(first_report.as_bytes(), &scratch).unwrap();
        let repeat = report(&first, dir.path(), "again1").to_string();
        assert!(draft.reported(repeat.as_bytes(), &scratch).is_err());
        draft.writes[1].phase = Phase::Approved;
        let second_end = end(&second, dir.path()).to_string();
        draft.finished(second_end.as_bytes(), &scratch).unwrap();
        let replay = report(&second, dir.path(), "r1").to_string();
        assert!(draft.reported(replay.as_bytes(), &scratch).is_err());
        assert!(!draft.complete());
        let last = report(&second, dir.path(), "r2").to_string();
        draft.reported(last.as_bytes(), &scratch).unwrap();
        assert!(draft.complete());
        fs::write(dir.path().join("draft-1.txt"), "X").unwrap();
        assert!(matches!(draft.verified(&scratch), Err(Failure::Storage)));
    }
}
