use std::borrow::Cow;

use tokio::io::AsyncWriteExt;

use super::{Failure, Hold, TcpStream, event, idle};

// At most one unfinished event plus a socket read, within MAX_STREAM.
// Keep the original bytes, but never expose even a prefix of a bad event.
#[derive(Default)]
pub(super) struct Events {
    bytes: Vec<u8>,
    ready: usize,
    line: usize,
    cr: bool,
    started: bool,
    done: bool,
}

impl Events {
    pub(super) fn push(&mut self, bytes: &[u8], hold: &Hold) -> Result<(), Failure> {
        let start = self.bytes.len();
        self.bytes.extend_from_slice(bytes);
        for (offset, &byte) in bytes.iter().enumerate() {
            let pos = start + offset;
            // A CR terminates a line immediately. Swallow the optional LF
            // even if a socket or HTTP chunk boundary split the pair.
            if std::mem::replace(&mut self.cr, byte == b'\r') && byte == b'\n' {
                if self.ready == pos {
                    self.ready += 1;
                }
                self.line += 1;
                continue;
            }
            if !matches!(byte, b'\n' | b'\r') {
                continue;
            }
            if self.line == pos {
                let raw = &self.bytes[self.ready..pos];
                let raw = if self.started {
                    raw
                } else {
                    raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw)
                };
                if let Some(done) = frame(raw, hold)? {
                    if self.done {
                        return Err(Failure::Protocol);
                    }
                    self.done = done;
                }
                self.started = true;
                self.ready = pos + 1;
            }
            self.line = pos + 1;
        }
        Ok(())
    }

    pub(super) async fn flush(&mut self, client: &mut TcpStream) -> Result<(), Failure> {
        if self.ready != 0 {
            idle(client.write_all(&self.bytes[..self.ready])).await?;
            self.bytes.drain(..self.ready);
            self.line -= self.ready;
            self.ready = 0;
        }
        Ok(())
    }

    pub(super) fn complete(&self) -> bool {
        self.done && self.ready == self.bytes.len()
    }
}

// No data for comments/metadata; otherwise report whether this is [DONE].
fn frame(raw: &[u8], hold: &Hold) -> Result<Option<bool>, Failure> {
    let text = std::str::from_utf8(raw).map_err(|_| Failure::Protocol)?;
    let mut event = None;
    let mut data: Option<Cow<'_, str>> = None;
    for line in text.split(['\r', '\n']) {
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "" | "id" | "retry" => {}
            "event" if event.is_none() => event = Some(value),
            "data" => match &mut data {
                None => data = Some(Cow::Borrowed(value)),
                Some(data) => {
                    let joined = data.to_mut();
                    joined.push('\n');
                    joined.push_str(value);
                }
            },
            _ => return Err(Failure::Protocol),
        }
    }
    let named_error = event == Some("error");
    let Some(data) = data else {
        return if named_error {
            Err(Failure::Protocol)
        } else {
            Ok(None)
        };
    };
    if !named_error && data.trim_matches([' ', '\t', '\n']) == "[DONE]" {
        return Ok(Some(true));
    }
    if let Some(reason) = event::error(&data, named_error)? {
        return Err(hold.block(reason));
    }
    Ok(Some(false))
}
