//! Project only the control fields needed by the single-command diagnostic.
//! The SDK's RpcResponse owns a Value tree, including the entire tool output.
use std::borrow::Cow;

use cataly_core::Outcome;
use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;

#[cfg(any(target_os = "linux", all(target_os = "macos", feature = "macos-probe")))]
pub(crate) const GET_STATE: &[u8] = b"{\"type\":\"get_state\",\"id\":\"probe\"}\n";
// Only the diagnostic can dispatch this fixed pair. No user text enters RPC.
#[cfg(target_os = "linux")]
pub(crate) const CANCEL_PAIR: &[u8] = b"{\"type\":\"bash\",\"id\":\"job\",\"command\":\"sleep 2\"}\n{\"type\":\"abort_bash\",\"id\":\"cancel\"}\n";
#[cfg(any(target_os = "linux", all(target_os = "macos", feature = "macos-probe")))]
pub(crate) const MODEL: &str = "cataly-local/offline";

#[cfg(any(target_os = "linux", all(target_os = "macos", feature = "macos-probe")))]
#[derive(Clone, Copy)]
pub(crate) struct LocalRoute<'a> {
    pub model: &'a str,
    pub base_url: &'a str,
    pub history: Option<&'a std::path::Path>,
    pub prior_messages: usize,
    pub draft: bool,
}

pub(crate) enum Expected<'a> {
    Replay(&'a str),
    #[cfg(any(target_os = "linux", all(target_os = "macos", feature = "macos-probe")))]
    Probe(&'a str),
    #[cfg(target_os = "linux")]
    LocalModel(LocalRoute<'a>),
    #[cfg(target_os = "linux")]
    Cancellation,
}

pub(crate) enum Signal {
    Ready,
    Session,
    #[cfg(target_os = "linux")]
    AbortReply(bool),
    Finished(Outcome),
    Unresolved,
    StorageFailed,
    Ignore,
}

#[derive(Deserialize)]
struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Frame<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(default, borrow, deserialize_with = "present")]
    id: Option<Text<'a>>,
    #[serde(default, borrow, deserialize_with = "present")]
    command: Option<Text<'a>>,
    #[serde(default, deserialize_with = "present")]
    success: Option<bool>,
    #[serde(borrow)]
    data: Option<&'a RawValue>,
    #[serde(default, deserialize_with = "present")]
    protocol_version: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    max_frame_bytes: Option<u64>,
    #[serde(default, borrow, deserialize_with = "present")]
    source: Option<Text<'a>>,
    #[serde(default, borrow, deserialize_with = "present")]
    level: Option<Text<'a>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StateData<'a> {
    #[serde(borrow)]
    session_id: Cow<'a, str>,
}

#[cfg(any(target_os = "linux", all(target_os = "macos", feature = "macos-probe")))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProbeData<'a> {
    #[serde(borrow)]
    session_id: Cow<'a, str>,
    is_settled: bool,
    is_compacting: bool,
    is_streaming: bool,
    has_pending_async_work: bool,
    queued_message_count: u64,
    message_count: usize,
    #[serde(default, borrow, deserialize_with = "present")]
    dump_tools: Option<&'a RawValue>,
    #[serde(default, borrow, deserialize_with = "present")]
    session_file: Option<Text<'a>>,
    #[serde(borrow)]
    model: &'a RawValue,
}

#[cfg(any(target_os = "linux", all(target_os = "macos", feature = "macos-probe")))]
#[derive(Deserialize)]
struct ModelData<'a> {
    #[serde(borrow)]
    provider: Cow<'a, str>,
    #[serde(borrow)]
    id: Cow<'a, str>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BashData<'a> {
    cancelled: bool,
    truncated: bool,
    #[serde(default)]
    timed_out: bool,
    #[serde(default)]
    output_incomplete: bool,
    #[serde(default, deserialize_with = "present")]
    exit_code: Option<i64>,
    #[serde(default)]
    background_jobs: Vec<IgnoredAny>, // zero-sized entries, no job payload allocation
    #[serde(borrow)]
    output: &'a RawValue,
}

pub(crate) fn decode(line: &[u8], session: &str, expected: Expected<'_>) -> Result<Signal, ()> {
    let line = std::str::from_utf8(line).map_err(|_| ())?;
    let frame: Frame<'_> = decode_object(line.trim_start_matches([' ', '\t', '\r']))?;
    match frame.kind.as_ref() {
        "ready"
            if frame.protocol_version == Some(1)
                && frame.max_frame_bytes == Some(super::MAX_FRAME_BYTES) =>
        {
            Ok(Signal::Ready)
        }
        "response" => decode_response(&frame, session, expected),
        "notice" => match (&frame.source, &frame.level) {
            (Some(source), Some(level))
                if source.0 == "session-persistence" && level.0 == "error" =>
            {
                Ok(Signal::StorageFailed)
            }
            _ => Err(()),
        },
        "available_commands_update" | "session_settled" => Ok(Signal::Ignore),
        _ => Err(()),
    }
}

fn decode_response(frame: &Frame<'_>, session: &str, expected: Expected<'_>) -> Result<Signal, ()> {
    let id = frame.id.as_ref().ok_or(())?.0.as_ref();
    if id.is_empty() {
        return Err(());
    }

    let command = frame.command.as_ref().ok_or(())?.0.as_ref();
    let success = frame.success.ok_or(())?;
    #[cfg(not(any(target_os = "linux", all(target_os = "macos", feature = "macos-probe"))))]
    let Expected::Replay(request) = expected;
    #[cfg(any(target_os = "linux", all(target_os = "macos", feature = "macos-probe")))]
    let request = match expected {
        Expected::Replay(request) => request,
        Expected::Probe(pending) => {
            if command != "get_state" || !success || id != pending {
                return Err(());
            }
            return decode_probe(frame.data, session, None);
        }
        #[cfg(target_os = "linux")]
        Expected::LocalModel(route) => {
            if command != "get_state" || !success || id != "probe" {
                return Err(());
            }
            return decode_probe(frame.data, session, Some(route));
        }
        #[cfg(target_os = "linux")]
        Expected::Cancellation => {
            return match (command, id, success) {
                ("abort_bash", "cancel", _) => Ok(Signal::AbortReply(success)),
                ("bash", "job", true) => decode_bash(frame.data),
                ("bash", "job", false) => Ok(Signal::Unresolved),
                _ => Err(()),
            };
        }
    };

    match (command, id == request, success) {
        ("get_state", false, true) => {
            let state: StateData<'_> = decode_object(frame.data.ok_or(())?.get())?;
            if state.session_id.is_empty() || state.session_id != session {
                return Err(());
            }
            Ok(Signal::Session)
        }
        ("abort_bash", false, _) => Ok(Signal::Ignore),
        ("bash", true, false) => Ok(Signal::Unresolved),
        ("bash", true, true) => decode_bash(frame.data),
        _ => Err(()),
    }
}

#[cfg(any(target_os = "linux", all(target_os = "macos", feature = "macos-probe")))]
fn decode_probe(
    data: Option<&RawValue>,
    session: &str,
    route: Option<LocalRoute<'_>>,
) -> Result<Signal, ()> {
    let state: ProbeData<'_> = decode_object(data.ok_or(())?.get())?;
    let model: ModelData<'_> = decode_object(state.model.get())?;
    let (provider, id) = route.map_or(MODEL, |r| r.model).split_once('/').ok_or(())?;
    if let Some(route) = route {
        // Inspect the effective route, not just the selector. A local alias
        // may collide with a catalog model or pick up provider defaults.
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Effective<'a> {
            api: &'a str,
            base_url: &'a str,
            supports_tools: bool,
            #[serde(borrow)]
            cost: &'a RawValue,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Cost {
            input: f64,
            output: f64,
            cache_read: f64,
            cache_write: f64,
        }
        let active: Effective = decode_object(state.model.get())?;
        let cost: Cost = decode_object(active.cost.get())?;
        if active.api != "openai-completions"
            || active.base_url != route.base_url
            || active.supports_tools != route.draft
            || state.dump_tools.is_none()
            || [cost.input, cost.output, cost.cache_read, cost.cache_write]
                .into_iter()
                .any(|v| v != 0.0)
        {
            return Err(());
        }
    }
    if route.is_some_and(|r| r.draft) {
        #[derive(Deserialize)]
        struct Tool<'a> {
            name: &'a str,
        }
        let [raw]: [&RawValue; 1] =
            serde_json::from_str(state.dump_tools.ok_or(())?.get()).map_err(|_| ())?;
        if decode_object::<Tool>(raw.get())?.name != "write" {
            return Err(());
        }
    } else if state.dump_tools.is_some_and(|tools| tools.get() != "[]") {
        return Err(());
    }
    if state.session_id.is_empty()
        || state.session_id != session
        || !state.is_settled
        || state.is_compacting
        || state.is_streaming
        || state.has_pending_async_work
        || state.queued_message_count != 0
        || state.message_count != route.map_or(0, |r| r.prior_messages)
        || !session_location(state.session_file, route.and_then(|r| r.history), session)
        || model.provider != provider
        || model.id != id
    {
        return Err(());
    }
    Ok(Signal::Session)
}

#[cfg(any(target_os = "linux", all(target_os = "macos", feature = "macos-probe")))]
fn session_location(
    file: Option<Text<'_>>,
    directory: Option<&std::path::Path>,
    session: &str,
) -> bool {
    match (file, directory) {
        (None, None) => true,
        (Some(file), Some(dir)) => {
            let path = std::path::Path::new(file.0.as_ref());
            path.parent() == Some(dir)
                && path.extension().and_then(|s| s.to_str()) == Some("jsonl")
                && path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.rsplit_once('_'))
                    .is_some_and(|(stamp, id)| !stamp.is_empty() && id == session)
        }
        _ => false,
    }
}

fn decode_bash(data: Option<&RawValue>) -> Result<Signal, ()> {
    let bash: BashData<'_> = decode_object(data.ok_or(())?.get())?;
    if !bash.output.get().starts_with('"') {
        return Err(());
    }

    if !bash.background_jobs.is_empty() {
        return Ok(Signal::Unresolved);
    }

    let outcome = match bash.exit_code {
        _ if bash.cancelled => Outcome::Cancelled,
        _ if bash.timed_out => Outcome::Failed,
        Some(0) if bash.truncated || bash.output_incomplete => Outcome::Unknown,
        Some(0) => Outcome::Succeeded,
        Some(_) => Outcome::Failed,
        None => return Ok(Signal::Unresolved),
    };
    Ok(Signal::Finished(outcome))
}

fn decode_object<'de, T: Deserialize<'de>>(json: &'de str) -> Result<T, ()> {
    // Serde also accepts positional arrays for structs. RPC requires objects.
    if !json.starts_with('{') {
        return Err(());
    }
    serde_json::from_str(json).map_err(|_| ())
}

// Missing fields use the default. Present fields must have their declared type.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}
