use std::{borrow::Cow, path::Path};

use serde::Deserialize;
use serde_json::value::RawValue;

use super::history::{Continuation, MAX_TURNS, reminder_workspace};
use super::{Failure, Operation};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload<'a> {
    #[serde(borrow)]
    model: Cow<'a, str>,
    #[serde(borrow, deserialize_with = "messages")]
    messages: Vec<&'a RawValue>,
    stream: bool,
    #[serde(borrow)]
    stream_options: &'a RawValue,
    store: bool,
    #[serde(default, rename = "tools", deserialize_with = "tools")]
    write_description: Option<[u8; 32]>,
    max_completion_tokens: u32,
}

// Only a missing field means no tools. In particular null and [] are not
// alternate encodings of a tool-free request.
fn tools<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<[u8; 32]>, D::Error> {
    let [raw] = <[&RawValue; 1]>::deserialize(d)?;
    write_description(raw)
        .map(Some)
        .map_err(|_| serde::de::Error::custom("invalid write tool"))
}

// Pin the OMP 19.8.1–19.8.2 description as well as the schema: the description is
// model-visible instruction text, not an arbitrary annotation.
const WRITE_DESCRIPTION: [u8; 32] = [
    0x1c, 0xb9, 0x5c, 0x67, 0xe8, 0x6d, 0x7f, 0xe1, 0x3e, 0x32, 0x15, 0x66, 0xef, 0x26, 0x54, 0x99,
    0xc6, 0xf5, 0x3a, 0x44, 0xf9, 0x19, 0xc9, 0x2f, 0x2f, 0xb1, 0x69, 0xbd, 0x16, 0x71, 0x96, 0x49,
];

fn write_description(raw: &RawValue) -> Result<[u8; 32], Failure> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Tool<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
        #[serde(borrow)]
        function: &'a RawValue,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Function<'a> {
        name: &'a str,
        #[serde(borrow)]
        description: Cow<'a, str>,
        #[serde(borrow)]
        parameters: &'a RawValue,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Parameters<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
        #[serde(borrow)]
        properties: &'a RawValue,
        #[serde(borrow)]
        required: [&'a str; 2],
        #[serde(rename = "additionalProperties")]
        additional: bool,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Properties<'a> {
        #[serde(borrow)]
        path: &'a RawValue,
        #[serde(borrow)]
        content: &'a RawValue,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Property<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
    }

    let tool: Tool<'_> = object(raw)?;
    let function: Function<'_> = object(tool.function)?;
    let parameters: Parameters<'_> = object(function.parameters)?;
    let properties: Properties<'_> = object(parameters.properties)?;
    if tool.kind != "function"
        || function.name != "write"
        || parameters.kind != "object"
        || parameters.required != ["path", "content"]
        || parameters.additional
        || object::<Property<'_>>(properties.path)?.kind != "string"
        || object::<Property<'_>>(properties.content)?.kind != "string"
    {
        return Err(Failure::Denied);
    }
    Ok(cataly_protocol::review_digest(
        function.description.as_bytes(),
    ))
}

// Bound pointer allocation even for a body made of many tiny JSON values.
fn messages<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<&'de RawValue>, D::Error> {
    struct Messages;
    impl<'de> serde::de::Visitor<'de> for Messages {
        type Value = Vec<&'de RawValue>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("bounded local messages")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut messages = Vec::new();
            while let Some(raw) = seq.next_element()? {
                if messages.len() == 2 * MAX_TURNS {
                    return Err(serde::de::Error::custom("too many messages"));
                }
                messages.push(raw);
            }
            Ok(messages)
        }
    }
    d.deserialize_seq(Messages)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message<'a> {
    #[serde(borrow)]
    role: Cow<'a, str>,
    #[serde(borrow)]
    content: &'a RawValue,
}

impl<'a> Message<'a> {
    fn single_text(&self) -> Result<Cow<'a, str>, Failure> {
        let content = self.content.get();
        if content.starts_with('"') {
            #[derive(Deserialize)]
            struct Text<'s>(#[serde(borrow)] Cow<'s, str>);
            return serde_json::from_str::<Text<'_>>(content)
                .map(|text| text.0)
                .map_err(|_| Failure::Protocol);
        }
        let [raw]: [&RawValue; 1] = serde_json::from_str(content).map_err(|_| Failure::Protocol)?;
        let part: TextPart<'_> = object(raw)?;
        if part.kind != "text" {
            return Err(Failure::Denied);
        }
        Ok(part.text)
    }

    fn user_text(
        &self,
        required: bool,
        matches: impl FnOnce(&str) -> bool,
    ) -> Result<Cow<'a, str>, Failure> {
        if self.role != "user" {
            return Err(Failure::Denied);
        }
        let Ok([reminder, approved]) = serde_json::from_str::<[&RawValue; 2]>(self.content.get())
        else {
            // Later turns need not repeat the initial workspace reminder.
            return if required {
                Err(Failure::Protocol)
            } else {
                self.single_text()
            };
        };
        let reminder: TextPart<'_> = object(reminder)?;
        let approved: TextPart<'_> = object(approved)?;
        if reminder.kind != "text" || approved.kind != "text" || !matches(&reminder.text) {
            return Err(Failure::Denied);
        }
        Ok(approved.text)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TextPart<'a> {
    #[serde(borrow, rename = "type")]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    text: Cow<'a, str>,
}

fn object<'a, T: Deserialize<'a>>(raw: &'a RawValue) -> Result<T, Failure> {
    // Derived structs also accept positional arrays.
    if !raw.get().starts_with('{') {
        return Err(Failure::Protocol);
    }
    serde_json::from_str(raw.get()).map_err(|_| Failure::Protocol)
}

#[derive(PartialEq)]
struct Stamp {
    bytes: usize,
    digest: [u8; 32],
}

impl Stamp {
    fn new(text: &str) -> Self {
        Self {
            bytes: text.len(),
            digest: cataly_protocol::review_digest(text.as_bytes()),
        }
    }
}

// OMP holds the only working transcript. Pin the exact serialized system and
// user messages (including trusted reminders), and only the visible assistant
// text accepted by RPC, never provider-specific reasoning or tool metadata.
#[derive(Default)]
pub(super) struct History {
    stamps: Vec<Stamp>,
}

impl History {
    pub(super) fn answered(&mut self, text: &str) {
        self.stamps.push(Stamp::new(text));
    }

    fn check(&self, messages: &[&RawValue]) -> Result<(), Failure> {
        for (index, (message, expected)) in messages.iter().zip(&self.stamps).enumerate() {
            let actual = if index == 0 || index % 2 == 1 {
                Stamp::new(message.get())
            } else {
                let assistant: Message<'_> = object(message)?;
                if assistant.role != "assistant" {
                    return Err(Failure::Denied);
                }
                Stamp::new(&assistant.single_text()?)
            };
            if &actual != expected {
                return Err(Failure::Denied);
            }
        }
        Ok(())
    }
}

// Each new sandbox produces a new OMP reminder. Bind the historical ones
// byte-for-byte to the archive and the new one to this worker's workspace.
fn resume(
    messages: &[&RawValue],
    source: &Continuation,
    text: &str,
    workspace: &Path,
) -> Result<(), Failure> {
    if source.messages.is_empty()
        || source.messages.len() != source.reminders.len() * 2
        || messages.len() != source.messages.len() + 1
    {
        return Err(Failure::Protocol);
    }
    let expected = source.messages.iter().map(String::as_str).chain([text]);
    for (index, (raw, expected)) in messages.iter().zip(expected).enumerate() {
        let message: Message<'_> = object(raw)?;
        let actual = if index == source.messages.len() {
            message.user_text(true, |r| {
                reminder_workspace(r).is_some_and(|s| workspace.as_os_str() == s)
            })?
        } else if index % 2 == 0 {
            message.user_text(true, |r| r == source.reminders[index / 2])?
        } else {
            if message.role != "assistant" {
                return Err(Failure::Denied);
            }
            message.single_text()?
        };
        if actual != expected {
            return Err(Failure::Denied);
        }
    }
    Ok(())
}

pub(super) fn validate(
    body: &[u8],
    model: &str,
    text: &str,
    workspace: &Path,
    history: Option<&mut History>,
    mode: Operation<'_>,
) -> Result<(), Failure> {
    let raw: &RawValue = serde_json::from_slice(body).map_err(|_| Failure::Protocol)?;
    let payload: Payload<'_> = object(raw)?;
    let options: StreamOptions = object(payload.stream_options)?;
    let [first, messages @ ..] = payload.messages.as_slice() else {
        return Err(Failure::Protocol);
    };
    let system: Message<'_> = object(first)?;
    let tools = matches!(mode, Operation::Draft).then_some(WRITE_DESCRIPTION);
    if payload.write_description != tools {
        return Err(Failure::Protocol);
    }

    if payload.model != model
        || !payload.stream
        || !options.include_usage
        || payload.store
        || payload.max_completion_tokens != super::endpoint::MAX_TOKENS
        || system.role != "system"
        || !system.content.get().starts_with('"')
        || system.content.get().len() <= 2
    {
        return Err(Failure::Denied);
    }

    let prior = history.as_ref().map_or(0, |h| h.stamps.len());
    if prior != 0 && !matches!(mode, Operation::Normal) {
        return Err(Failure::Denied);
    }
    if let Operation::Resume(source) = mode {
        return resume(messages, source, text, workspace);
    }
    if messages.len() != prior.max(1) {
        return Err(Failure::Protocol);
    }
    let current = payload.messages[prior.max(1)];
    let user: Message<'_> = object(current)?;
    if user.user_text(prior == 0, |r| {
        reminder_workspace(r).is_some_and(|s| workspace.as_os_str() == s)
    })? != text
    {
        return Err(Failure::Denied);
    }

    if let Some(history) = history {
        history.check(&payload.messages)?;
        if prior == 0 {
            history.stamps.push(Stamp::new(first.get()));
        }
        history.stamps.push(Stamp::new(current.get()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Continuation, Failure, Operation, Path, Payload, validate};
    use serde_json::{Value, json};

    const MODEL: &str = "synthetic";
    const APPROVED: &str = "EXACT APPROVED STRING";
    const WORKSPACE: &str = "/tmp/cataly-probe-sample/workspace";
    const BODY: &str = r#"{
  "model":"synthetic",
  "messages":[
    {"role":"system","content":"trusted"},
    {"role":"user","content":[
      {"type":"text","text":"<system-reminder>\nToday: 2026-12-17; current working directory: \u0027/tmp/cataly-probe-sample/workspace\u0027. Do not repeat this information in your reply.\n</system-reminder>"},
      {"type":"text","text":"EXACT APPROVED STRING"}
    ]}
  ],
  "stream":true,
  "stream_options":{"include_usage":true},
  "store":false,
  "max_completion_tokens":4096
}"#;

    fn check(body: &str, model: &str) -> Result<(), Failure> {
        validate(
            body.as_bytes(),
            model,
            APPROVED,
            Path::new(WORKSPACE),
            None,
            Operation::Normal,
        )
    }

    #[test]
    fn draft_requires_one_exact_write_schema_and_pinned_description() {
        let tool = r#"{"type":"function","function":{
            "name":"write","description":"synthetic\ninstructions",
            "parameters":{"type":"object","properties":{
                "path":{"type":"string"},"content":{"type":"string"}
            },"required":["path","content"],"additionalProperties":false}
        }}"#;
        let with_tools = |tools: &str| {
            BODY.replace(
                r#""store":false"#,
                &format!(r#""store":false,"tools":{tools}"#),
            )
        };
        let draft = |body: &str| {
            validate(
                body.as_bytes(),
                MODEL,
                APPROVED,
                Path::new(WORKSPACE),
                None,
                Operation::Draft,
            )
        };
        let body = with_tools(&format!("[{tool}]"));
        let parsed: Payload<'_> = serde_json::from_str(&body).unwrap();
        assert_eq!(
            parsed.write_description,
            Some(cataly_protocol::review_digest(b"synthetic\ninstructions"))
        );
        assert!(draft(BODY).is_err());
        assert!(draft(&body).is_err());
        assert!(check(&body, MODEL).is_err());
        for invalid in [
            with_tools("null"),
            with_tools("[]"),
            with_tools(&format!("[{tool},{tool}]")),
            body.replace(r#""write""#, r#""edit""#),
            body.replace(r#""write""#, r#""edit","name":"write""#),
            body.replace(r#""object""#, r#""string""#),
            body.replace(r#""path","content""#, r#""path","path""#),
            body.replace(
                r#""additionalProperties":false"#,
                r#""additionalProperties":true"#,
            ),
            body.replace(r#"{"type":"string"}"#, r#"["string"]"#),
            body.replace(
                r#""content":{"type":"string"}"#,
                r#""content":{"type":"array"}"#,
            ),
            body.replace(
                r#""type":"string""#,
                r#""type":"string","default":"hidden""#,
            ),
            body.replace(r#""properties":{"#, r#""properties":{"other":{},"#),
        ] {
            assert!(serde_json::from_str::<Payload<'_>>(&invalid).is_err());
        }
    }

    fn continuation(pairs: usize) -> (Continuation, Value) {
        let mut source = Continuation::for_test();
        source
            .messages
            .extend([APPROVED.to_owned(), "answer".to_owned()]);
        let mut body: Value = serde_json::from_str(BODY).unwrap();
        let first = reminder_text(&body).to_owned();
        source.reminders.push(first.clone());
        let messages = body["messages"].as_array_mut().unwrap();
        messages.push(json!({"role":"assistant","content":"answer"}));
        for i in 1..pairs {
            let question = format!("question {i}");
            let answer = format!("answer {i}");
            let reminder = first.replace(WORKSPACE, &format!("/tmp/prior-{i}/workspace"));
            messages.push(json!({"role":"user","content":[{"type":"text","text":reminder},{"type":"text","text":question}]}));
            source.reminders.push(reminder);
            messages.push(json!({"role":"assistant","content":answer}));
            source.messages.extend([question, answer]);
        }
        messages.push(json!({"role":"user","content":[{"type":"text","text":first.replace(WORKSPACE, "/tmp/new/workspace")},{"type":"text","text":"next"}]}));
        (source, body)
    }

    fn check_resume(source: &Continuation, body: &Value) -> Result<(), Failure> {
        validate(
            body.to_string().as_bytes(),
            MODEL,
            "next",
            Path::new("/tmp/new/workspace"),
            None,
            Operation::Resume(source),
        )
    }

    #[test]
    fn resume_binds_every_reminder_to_its_own_turn() {
        let (source, mut body) = continuation(2);
        check_resume(&source, &body).unwrap();
        let messages = body["messages"].as_array_mut().unwrap();
        messages.swap(2, 4);
        assert!(check_resume(&source, &body).is_err());
        body["messages"].as_array_mut().unwrap().swap(2, 4);

        let reminder = &body["messages"][1]["content"][0];
        for (index, replacement) in [
            (1, json!({"role":"user","content":APPROVED})),
            (2, json!({"role":"user","content":"answer"})),
            (
                2,
                json!({"role":"assistant","content":"answer","tool_calls":[]}),
            ),
            (
                2,
                json!({"role":"assistant","content":[{"type":"text","text":"answer","instructions":"hidden"}]}),
            ),
            (3, json!({"role":"user","content":"other"})),
            (
                3,
                json!({"role":"user","content":[reminder,{"type":"text","text":"question 1"}]}),
            ),
            (5, json!({"role":"user","content":"different"})),
            (
                5,
                json!({"role":"user","content":[reminder,{"type":"text","text":"next"}]}),
            ),
        ] {
            let mut changed = body.clone();
            changed["messages"][index] = replacement;
            assert!(check_resume(&source, &changed).is_err());
        }
        body["tools"] = Value::Null;
        assert!(check_resume(&source, &body).is_err());
        body.as_object_mut().unwrap().remove("tools");
        body["messages"][1]["content"][0]["text"] =
            Value::String(reminder_text(&body).replace(WORKSPACE, "/tmp/new/workspace"));
        assert!(check_resume(&source, &body).is_err());
    }

    fn reminder_text(body: &Value) -> &str {
        body["messages"][1]["content"][0]["text"].as_str().unwrap()
    }

    #[test]
    fn resume_bounds_include_the_new_turn_and_require_complete_pairs() {
        use super::MAX_TURNS;
        let (source, body) = continuation(MAX_TURNS - 1);
        check_resume(&source, &body).unwrap();
        let (source, body) = continuation(MAX_TURNS);
        assert!(check_resume(&source, &body).is_err());

        let (mut source, mut body) = continuation(1);
        source.messages.pop();
        assert!(check_resume(&source, &body).is_err());
        body["messages"].as_array_mut().unwrap().remove(2);
        assert!(check_resume(&source, &body).is_err());
        source.messages.clear();
        body["messages"].as_array_mut().unwrap().remove(1);
        assert!(check_resume(&source, &body).is_err());
    }

    #[test]
    fn accepts_exact_payload_and_json_escapes() {
        assert!(check(BODY, MODEL).is_ok());
        let body = BODY
            .replace(APPROVED, r"\u0045XACT APPROVED STRING")
            .replace("2026-12-17", "2027-01-09");
        assert!(check(&body, MODEL).is_ok());
    }

    #[test]
    fn chat_requires_the_exact_prefix_and_only_the_visible_answer() {
        let mut history = super::History::default();
        let check = |body: &str, input: &str, history: &mut super::History| {
            validate(
                body.as_bytes(),
                MODEL,
                input,
                Path::new(WORKSPACE),
                Some(history),
                Operation::Normal,
            )
        };
        check(BODY, APPROVED, &mut history).unwrap();
        history.answered("ok");
        let next = BODY.split_once(r#"{"role":"user""#).unwrap().1;
        let next = next
            .split_once("\n  ],")
            .unwrap()
            .0
            .replace(APPROVED, "next");
        let second = BODY.replace(
            "\n  ],",
            &format!(",\n    {{\"role\":\"assistant\",\"content\":\"ok\"}},\n    {{\"role\":\"user\"{next}\n  ],"),
        );
        for tampered in [
            BODY.replace(APPROVED, "next"),
            second.replace("trusted", "other"),
            second.replace(APPROVED, "other"),
            second.replacen("2026-12-17", "2026-12-18", 1),
            second.replace("\"ok\"", "\"hidden\""),
            second.replace("\"ok\"", "\"ok\",\"tool_calls\":[]"),
            second.replace("\"ok\"", r#"[{"type":"text","text":"ok","hidden":1}]"#),
            second.replace("\"assistant\"", "\"system\""),
            second.replace("\"next\"", "\"other\""),
        ] {
            assert!(check(&tampered, "next", &mut history).is_err());
        }
        check(&second, "next", &mut history).unwrap();
    }

    #[test]
    fn denies_tampering_and_wrong_model() {
        for (original, tampered) in [
            (APPROVED, "EXACT APPROVED STRING "),
            (WORKSPACE, "/tmp/other/workspace"),
            ("2026-12-17", "2026-2-17"),
            ("2026-12-17", "2026-１２-17"),
            ("Do not repeat", "Repeat"),
            (r#""trusted""#, r#""""#),
            (r#""role":"user""#, r#""role":"assistant""#),
            (r#""stream":true"#, r#""stream":false"#),
            (r#""include_usage":true"#, r#""include_usage":false"#),
            (r#""store":false"#, r#""store":true"#),
            ("4096", "4097"),
        ] {
            assert!(
                matches!(
                    check(&BODY.replace(original, tampered), MODEL),
                    Err(Failure::Denied)
                ),
                "{original}"
            );
        }
        assert!(matches!(check(BODY, "other"), Err(Failure::Denied)));
    }

    #[test]
    fn rejects_duplicate_and_extra_fields() {
        for (original, tampered) in [
            (
                r#""model":"synthetic""#,
                r#""model":"synthetic","mo\u0064el":"synthetic""#,
            ),
            (
                r#""include_usage":true"#,
                r#""include_usage":true,"include_usage":true"#,
            ),
            (r#""stream":true"#, r#""tools":[],"stream":true"#),
            (r#""stream":true"#, r#""tools":null,"stream":true"#),
        ] {
            assert!(
                matches!(
                    check(&BODY.replace(original, tampered), MODEL),
                    Err(Failure::Protocol)
                ),
                "{tampered}"
            );
        }
    }

    #[test]
    fn rejects_extra_message_and_positional_objects() {
        for (original, tampered) in [
            (
                "    ]}\n  ],",
                "    ]},\n    {\"role\":\"system\",\"content\":\"extra\"}\n  ],",
            ),
            (
                r#"{"role":"system","content":"trusted"}"#,
                r#"["system","trusted"]"#,
            ),
            (r#"{"include_usage":true}"#, "[true]"),
            (
                r#"{"type":"text","text":"EXACT APPROVED STRING"}"#,
                r#"["text","EXACT APPROVED STRING"]"#,
            ),
        ] {
            assert!(
                matches!(
                    check(&BODY.replace(original, tampered), MODEL),
                    Err(Failure::Protocol)
                ),
                "{tampered}"
            );
        }
    }
}
