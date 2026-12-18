use super::{Events, Failure, Hold, MAX_HEAD, MAX_HEADERS, MAX_STREAM};

#[derive(Default)]
pub(super) struct Chunks {
    phase: Phase,
    metadata: Vec<u8>,
}

#[derive(Default)]
enum Phase {
    #[default]
    Size,
    Data(usize),
    Delimiter,
    Trailers,
    Done,
}

impl Chunks {
    // Feed payload as it arrives. In particular, a denial does not depend on
    // the remainder of the chunk, the zero chunk, or closing the connection.
    pub(super) fn push(
        &mut self,
        mut bytes: &[u8],
        events: &mut Events,
        hold: &Hold,
    ) -> Result<bool, Failure> {
        while !bytes.is_empty() {
            if let Phase::Data(left) = self.phase {
                let n = left.min(bytes.len());
                events.push(&bytes[..n], hold)?;
                bytes = &bytes[n..];
                self.phase = if n == left {
                    Phase::Delimiter
                } else {
                    Phase::Data(left - n)
                };
                continue;
            }
            if matches!(self.phase, Phase::Done) {
                return Err(Failure::Protocol);
            }
            let byte = bytes[0];
            bytes = &bytes[1..];
            if self.metadata.last() == Some(&b'\r') && byte != b'\n' {
                return Err(Failure::Protocol);
            }
            if matches!(self.phase, Phase::Delimiter) && !matches!(byte, b'\r' | b'\n') {
                return Err(Failure::Protocol);
            }
            if self.metadata.len() == MAX_HEAD {
                return Err(Failure::Oversize);
            }
            self.metadata.push(byte);
            if byte != b'\n' {
                continue;
            }
            let line = &self.metadata;
            if !line.ends_with(b"\r\n") {
                return Err(Failure::Protocol);
            }
            self.phase = match self.phase {
                Phase::Size => {
                    if !line[0].is_ascii_hexdigit() {
                        return Err(Failure::Protocol);
                    }
                    match httparse::parse_chunk_size(line) {
                        Ok(httparse::Status::Complete((_, 0))) => Phase::Trailers,
                        Ok(httparse::Status::Complete((_, n))) if n <= MAX_STREAM as u64 => {
                            Phase::Data(n as usize)
                        }
                        Ok(httparse::Status::Complete(_)) => return Err(Failure::Oversize),
                        _ => return Err(Failure::Protocol),
                    }
                }
                Phase::Delimiter if line == b"\r\n" => Phase::Size,
                Phase::Trailers => {
                    if line != b"\r\n" && !line.ends_with(b"\r\n\r\n") {
                        continue;
                    }
                    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
                    match httparse::parse_headers(line, &mut headers) {
                        Ok(httparse::Status::Complete((n, _))) if n == line.len() => Phase::Done,
                        _ => return Err(Failure::Protocol),
                    }
                }
                _ => return Err(Failure::Protocol),
            };
            self.metadata.clear();
        }
        Ok(matches!(self.phase, Phase::Done))
    }
}
