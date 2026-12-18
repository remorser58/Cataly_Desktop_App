//! Native resumption is narrower than read-only transcript import. Admit only
//! the linear, tool-free local format; never synthesize or prune OMP state.
use super::super::journal;
use super::{MAX_LINE, MAX_TOTAL, MAX_TURNS, reminder_workspace};
#[cfg(target_os = "linux")]
use super::{bad, retain, storage};
#[cfg(target_os = "linux")]
use cataly_protocol::valid_provider_endpoint;
use cataly_protocol::{Fault, MAX_TEXT, review_digest, valid_entry_id};
use serde::de::{self, Deserialize, MapAccess, Visitor};
use serde_json::value::RawValue;
use std::fmt;
#[cfg(target_os = "linux")]
use std::{fs, io, os::unix::fs::PermissionsExt, path::Path};

#[cfg(target_os = "linux")]
pub(in crate::probe::local) struct Continuation {
    pub id: String,
    pub messages: Vec<String>,
    pub reminders: Vec<String>,
    conversation: String,
    pub(in crate::probe::local) target: [u8; 32],
    pub(in crate::probe::local) source: journal::Source,
    model: String,
    ids: Vec<[u8; 8]>,
}

#[cfg(target_os = "linux")]
impl Continuation {
    #[cfg(test)]
    pub fn for_test() -> Self {
        Self {
            id: String::new(),
            reminders: Vec::new(),
            conversation: String::new(),
            messages: Vec::new(),
            model: String::new(),
            ids: Vec::new(),
            target: [0; 32],
            source: journal::Source {
                session: String::new(),
                receipt: [0; 32],
            },
        }
    }

    pub fn load(records: &Path, session: &str, port: u16, model: &str) -> Result<Self, Fault> {
        let proof = journal::proof(records, session)?;
        if !valid_provider_endpoint(port, model)
            || proof.target != journal::target_digest(port, model)
        {
            return Err(Fault::Denied);
        }
        if proof.turns.len() >= MAX_TURNS {
            return Err(Fault::TooLarge);
        }
        let bytes = read(records, &proof)?;
        let mut messages = Vec::with_capacity(2 * proof.turns.len());
        let mut reminders = Vec::with_capacity(proof.turns.len());
        let (conversation, ids) = parse(&bytes, &proof, Some(model), |pair, reminder| {
            messages.extend(pair);
            reminders.push(reminder);
        })?;
        Ok(Self {
            id: proof.id,
            messages,
            reminders,
            conversation: conversation.to_owned(),
            target: proof.target,
            source: proof.source,
            model: model.to_owned(),
            ids,
        })
    }

    pub fn preview(&self, message: &str) -> Result<String, Fault> {
        check_text(message)?;
        let mut json =
            format!(r#"{{"session":"{}","messages":["#, self.source.session).into_bytes();
        for (i, text) in self
            .messages
            .iter()
            .map(String::as_str)
            .chain([message])
            .enumerate()
        {
            if json.len() + text.len() > MAX_TEXT {
                return Err(Fault::TooLarge);
            }
            if i > 0 {
                json.push(b',');
            }
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            #[derive(serde::Serialize)]
            struct Message<'a> {
                role: &'a str,
                content: &'a str,
            }
            serde_json::to_writer(
                &mut json,
                &Message {
                    role,
                    content: text,
                },
            )
            .map_err(|_| Fault::Protocol)?;
        }
        json.extend_from_slice(b"]}");
        if json.len() > MAX_TEXT {
            return Err(Fault::TooLarge);
        }
        String::from_utf8(json).map_err(|_| Fault::Protocol)
    }

    fn current(&self, records: &Path) -> Result<Vec<u8>, Fault> {
        let proof = journal::proof(records, &self.source.session)?;
        if proof.source != self.source {
            return Err(Fault::Changed);
        }
        read(records, &proof)
    }

    pub fn verify(&self, records: &Path) -> Result<(), Fault> {
        self.current(records).map(drop)
    }

    fn name(&self) -> String {
        format!("cataly_{}.jsonl", self.id)
    }

    pub fn stage(&self, records: &Path, home: &Path) -> Result<(), Fault> {
        let bytes = self.current(records)?;
        let dir = home.join("history");
        let handle = crate::project::open_local_dir(dir.to_str().ok_or(Fault::InvalidPath)?)
            .map_err(|_| Fault::Storage)?;
        let pinned = crate::project::proc_path(&handle);
        let copy = || -> io::Result<()> {
            if fs::read_dir(&pinned)?.next().is_some() {
                return Err(bad());
            }
            fs::set_permissions(&pinned, fs::Permissions::from_mode(0o700))?;
            let name = self.name();
            let file = storage::create(&dir.join(&name), &bytes)?;
            let mut entries = fs::read_dir(&pinned)?;
            if entries.next().ok_or_else(bad)??.file_name() != name.as_str()
                || entries.next().is_some()
            {
                return Err(bad());
            }
            file.check()
        };
        copy().map_err(|_| Fault::Storage)
    }

    pub fn save(
        &self,
        home: &Path,
        records: &Path,
        session: &str,
        bundle: [u8; 32],
        answer: &str,
    ) -> io::Result<[u8; 32]> {
        if !cataly_core::valid_session(session)
            || session == self.id
            || session == self.source.session
        {
            return Err(bad());
        }
        retain(home, records, session, Some(&self.name()), |bytes| {
            let original = self.current(records).map_err(|_| bad())?;
            let suffix = bytes.strip_prefix(original.as_slice()).ok_or_else(bad)?;
            // Require one new activation, matching pair and normal exit.
            // Reuse the ID index of the byte-identical, already validated prefix.
            let mut cursor = Cursor {
                rest: std::str::from_utf8(suffix).map_err(|_| bad())?,
                previous: &self.ids,
                runtime: None,
                ids: Vec::with_capacity(5),
            };
            let ([_, text], reminder, _) = cursor
                .pair(Some(&self.conversation), &self.model, bundle)
                .map_err(|_| bad())?;
            if text != answer
                || !cursor.rest.is_empty()
                || reminder_workspace(&reminder) != home.join("workspace").to_str()
            {
                return Err(bad());
            }
            Ok(())
        })
    }
}

#[cfg(target_os = "linux")]
fn read(records: &Path, proof: &journal::Proof) -> Result<Vec<u8>, Fault> {
    let name = format!("{}.jsonl", proof.source.session);
    let bytes = storage::read(&records.join(name), MAX_TOTAL).map_err(|_| Fault::Storage)?;
    if review_digest(&bytes) != proof.turns.last().ok_or(Fault::Protocol)?.digest {
        return Err(Fault::Changed);
    }
    Ok(bytes)
}

pub(in crate::probe::local) fn continued_answer(
    bytes: &[u8],
    proof: &journal::Proof,
) -> Result<String, Fault> {
    if review_digest(bytes) != proof.turns.last().ok_or(Fault::Protocol)?.digest {
        return Err(Fault::Changed);
    }
    // Recovery certifies every pair but needs only the final visible answer.
    let mut last = None;
    parse(bytes, proof, None, |[_, answer], _| last = Some(answer))?;
    last.ok_or(Fault::Protocol)
}

// Consume an exact object schema, including nested custom data and telemetry.
// Raw values keep large escaped strings opaque until their field is allowed.
// Unlike Value, reject duplicates; unlike derived structs, reject arrays.
type Property<'a> = (&'a str, &'a RawValue);
struct Fields<'a>([Option<Property<'a>>; 16]);

impl<'a> Deserialize<'a> for Fields<'a> {
    fn deserialize<D: de::Deserializer<'a>>(d: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'a> Visitor<'a> for Object {
            type Value = Fields<'a>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("bounded OMP object")
            }
            fn visit_map<M: MapAccess<'a>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut fields = [None; 16];
                let mut slots = fields.iter_mut();
                while let Some(field) = map.next_entry::<&str, &RawValue>()? {
                    let slot = slots
                        .next()
                        .ok_or_else(|| de::Error::custom("too many OMP fields"))?;
                    *slot = Some(field);
                }
                Ok(Fields(fields))
            }
        }
        d.deserialize_map(Object)
    }
}

impl<'a> Fields<'a> {
    fn remove(&mut self, key: &str) -> Option<&'a RawValue> {
        self.0
            .iter_mut()
            .find(|slot| slot.is_some_and(|(name, _)| name == key))?
            .take()
            .map(|(_, value)| value)
    }

    fn take<T: Deserialize<'a>>(&mut self, key: &str) -> Result<T, Fault> {
        let raw = self.remove(key).ok_or(Fault::Protocol)?;
        serde_json::from_str(raw.get()).map_err(|_| Fault::Protocol)
    }

    fn expect(&mut self, key: &str, value: &str) -> Result<(), Fault> {
        require(self.take::<&str>(key)? == value)
    }

    fn finish(self) -> Result<(), Fault> {
        // Each allowed key is consumed once; duplicates also leave extras.
        require(self.0.iter().all(Option::is_none))
    }
}

fn require(valid: bool) -> Result<(), Fault> {
    valid.then_some(()).ok_or(Fault::Protocol)
}

fn check_text(text: &str) -> Result<(), Fault> {
    if text.len() > MAX_TEXT {
        return Err(Fault::TooLarge);
    }
    require(!text.trim().is_empty() && !text.contains('\0'))
}

struct Cursor<'a> {
    rest: &'a str,
    previous: &'a [[u8; 8]],
    runtime: Option<&'a str>,
    ids: Vec<[u8; 8]>,
}

impl<'a> Cursor<'a> {
    fn line(&mut self, kind: &str) -> Result<Fields<'a>, Fault> {
        let (line, rest) = self.rest.split_once('\n').ok_or(Fault::Protocol)?;
        self.rest = rest;
        require(line.len() <= MAX_LINE && line.ends_with('}'))?;
        let mut entry: Fields = super::object(line).map_err(|_| Fault::Protocol)?;
        entry.expect("type", kind)?;
        Ok(entry)
    }

    fn entry(&mut self, kind: &str) -> Result<Fields<'a>, Fault> {
        let mut entry = self.line(kind)?;
        let id: &str = entry.take("id")?;
        let parent: Option<&str> = entry.take("parentId")?;
        let last = self.ids.last().or_else(|| self.previous.last());
        require(valid_entry_id(id) && parent.map(str::as_bytes) == last.map(|id| id.as_slice()))?;
        let id = id.as_bytes().try_into().map_err(|_| Fault::Protocol)?;
        require(!self.previous.contains(&id) && !self.ids.contains(&id))?;
        self.ids.push(id);
        entry.take::<&str>("timestamp")?;
        let mut runtime: Fields = entry.take("runtime")?;
        let version: &str = runtime.take("version")?;
        require(
            matches!(version, "19.8.1" | "19.8.2")
                && *self.runtime.get_or_insert(version) == version,
        )?;
        runtime.finish()?;
        Ok(entry)
    }

    fn custom(&mut self, kind: &str) -> Result<Fields<'a>, Fault> {
        let mut entry = self.entry("custom")?;
        entry.expect("customType", kind)?;
        let data = entry.take("data")?;
        entry.finish()?;
        Ok(data)
    }

    fn setup(&mut self, id: &str) -> Result<(&'a str, &'a str), Fault> {
        let mut title = self.line("title")?;
        require(title.take::<u64>("v")? == 1)?;
        title.expect("title", "")?;
        title.take::<&str>("updatedAt")?;
        require(title.take::<&str>("pad")?.bytes().all(|b| b == b' '))?;
        title.finish()?;
        let mut session = self.line("session")?;
        require(session.take::<u64>("version")? == 3)?;
        session.expect("id", id)?;
        session.take::<&str>("timestamp")?;
        let cwd: &str = session.take("cwd")?;
        session.finish()?;
        let mut change = self.entry("model_change")?;
        let model = change
            .take::<&str>("model")?
            .strip_prefix("cataly-local/")
            .ok_or(Fault::Denied)?;
        require(!change.take::<bool>("resolvedModelIsFallback")?)?;
        change.finish()?;
        let mut thinking = self.entry("thinking_level_change")?;
        thinking.take::<()>("thinkingLevel")?;
        thinking.take::<()>("configured")?;
        thinking.finish()?;
        Ok((cwd, model))
    }

    fn head(&mut self, model: &str) -> Result<(), Fault> {
        let mut head = self.custom("committed-head")?;
        head.expect("version", self.runtime.ok_or(Fault::Protocol)?)?;
        let key = format!("cataly-local\0{model}\0");
        require(head.take::<String>("modelKey")? == key)?;
        let [system, context]: [String; 2] = head.take("systemPrompt")?;
        check_text(&system)?;
        check_text(&context)?;
        require(
            system.starts_with("You are omp's trusted coding assistant.")
                && context.starts_with("<project-context>"),
        )?;
        head.take::<Fields>("parameterHashes")?.finish()?;
        let mut wire: Fields = head.take("wire")?;
        head.finish()?;
        require(wire.take::<String>("modelKey")? == key)?;
        wire.take::<[(); 0]>("tools")?;
        wire.take::<[(); 0]>("standby")?;
        wire.expect("dialect", "glm")?;
        require(!wire.take::<bool>("intentTracing")? && !wire.take::<bool>("pruned")?)?;
        wire.finish()
    }

    fn message(&mut self, role: &str) -> Result<(Fields<'a>, String, u64), Fault> {
        let mut entry = self.entry("message")?;
        let mut message: Fields = entry.take("message")?;
        entry.finish()?;
        message.expect("role", role)?;
        let timestamp = message.take("timestamp")?;
        let [mut part]: [Fields; 1] = message.take("content")?;
        part.expect("type", "text")?;
        let text: String = part.take("text")?;
        check_text(&text)?;
        part.finish()?;
        Ok((message, text, timestamp))
    }

    fn pair(
        &mut self,
        conversation: Option<&str>,
        model: &str,
        bundle: [u8; 32],
    ) -> Result<([String; 2], String, &'a str), Fault> {
        // A verified archive can outlive an OMP upgrade. Only a new
        // activation after a complete exit may select a different runtime.
        if conversation.is_some() {
            self.runtime = None;
        }
        let mut activation = self.entry("custom")?;
        activation.expect("customType", "session_activation")?;
        activation.finish()?;
        let mut data = self.custom("date-cwd-reminder")?;
        let turn: &str = data.take("turn")?;
        data.expect("conversation", conversation.unwrap_or(turn))?;
        data.expect("placement", "prefix")?;
        if conversation.is_none() {
            let first: &str = data.take("firstTurn")?;
            require(first.len() == 16 && first.bytes().all(|b| b.is_ascii_hexdigit()))?;
            self.head(model)?;
        }
        let reminder: String = data.take("reminder")?;
        data.finish()?;
        let cwd = reminder_workspace(&reminder).ok_or(Fault::Protocol)?;
        require(
            crate::project::valid_abs(cwd)
                && cwd.starts_with("/tmp/")
                && cwd.ends_with("/workspace")
                && cwd
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b)),
        )?;
        let (mut user, question, timestamp) = self.message("user")?;
        require(turn == format!("user:{timestamp}:user"))?;
        user.expect("attribution", "user")?;
        user.finish()?;
        require(review_digest(question.as_bytes()) == bundle)?;
        let (mut assistant, answer, _) = self.message("assistant")?;
        assistant.expect("api", "openai-completions")?;
        assistant.expect("provider", "cataly-local")?;
        assistant.expect("model", model)?;
        assistant.expect("stopReason", "stop")?;
        telemetry(assistant)?;
        let mut exit = self.custom("session_exit")?;
        exit.expect("reason", "dispose")?;
        exit.expect("kind", "normal")?;
        exit.take::<&str>("recordedAt")?;
        exit.finish()?;
        Ok(([question, answer], reminder, turn))
    }
}

fn telemetry(mut message: Fields<'_>) -> Result<(), Fault> {
    if let Some(raw) = message.remove("responseId") {
        let id: &str = serde_json::from_str(raw.get()).map_err(|_| Fault::Protocol)?;
        require(id.len() <= 256 && !id.chars().any(char::is_control))?;
    }
    message.take::<f64>("duration")?;
    message.take::<f64>("ttft")?;
    message.take::<u64>("completedAt")?;
    let mut usage: Fields = message.take("usage")?;
    let mut cost: Fields = usage.take("cost")?;
    for key in ["input", "output", "cacheRead", "cacheWrite"] {
        usage.take::<u64>(key)?;
        require(cost.take::<f64>(key)? == 0.0)?;
    }
    usage.take::<u64>("totalTokens")?;
    usage.finish()?;
    require(cost.take::<f64>("total")? == 0.0)?;
    cost.finish()?;
    let mut context: Fields = message.take("contextSnapshot")?;
    context.take::<u64>("promptTokens")?;
    context.take::<u64>("nonMessageTokens")?;
    require(
        context.take::<u64>("toolSchemaTokens")? == 0
            && context.take::<u64>("compactionEpoch")? == 0,
    )?;
    context.finish()?;
    message.finish()
}

fn parse<'a>(
    bytes: &'a [u8],
    proof: &journal::Proof,
    expected_model: Option<&str>,
    mut retain_pair: impl FnMut([String; 2], String),
) -> Result<(&'a str, Vec<[u8; 8]>), Fault> {
    let count = proof.turns.len();
    if count > MAX_TURNS || bytes.len() > MAX_TOTAL {
        return Err(Fault::TooLarge);
    }
    let mut cursor = Cursor {
        rest: std::str::from_utf8(bytes).map_err(|_| Fault::Protocol)?,
        previous: &[],
        runtime: None,
        ids: Vec::with_capacity(3 + 5 * count),
    };
    let (workspace, model) = cursor.setup(&proof.id)?;
    if expected_model.is_some_and(|expected| expected != model) {
        return Err(Fault::Denied);
    }
    let mut conversation = None;
    let mut prefix = cataly_protocol::ReviewDigest::default();
    let mut offset = 0;
    for (index, turn) in proof.turns.iter().enumerate() {
        let (pair, reminder, id) = cursor.pair(conversation, model, turn.bundle)?;
        if index == 0 {
            require(reminder_workspace(&reminder) == Some(workspace))?;
            conversation = Some(id);
        }
        retain_pair(pair, reminder);
        // The active file's hash was checked before parsing it. Every earlier
        // receipt must certify the exact prefix ending at its own normal exit.
        if index + 1 < count {
            let end = bytes.len() - cursor.rest.len();
            if prefix.extend(&bytes[offset..end]) != turn.digest {
                return Err(Fault::Changed);
            }
            offset = end;
        }
    }
    require(cursor.rest.is_empty())?;
    Ok((conversation.ok_or(Fault::Protocol)?, cursor.ids))
}
