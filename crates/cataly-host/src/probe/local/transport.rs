use std::io::IoSlice;
use std::net::Ipv4Addr;
use std::sync::Mutex;
use std::time::Duration;

use cataly_protocol::ProviderHold;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::Failure;

mod chunks;
mod event;
#[cfg(test)]
mod relay_tests;
mod stream;

use chunks::Chunks;
use stream::Events;

const MAX_HEAD: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_STREAM: usize = 4 * 1024 * 1024;
const IDLE: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct Hold {
    reason: Mutex<Option<ProviderHold>>,
    changed: tokio::sync::Notify,
}

impl Hold {
    pub(super) fn get(&self) -> Option<ProviderHold> {
        *self.reason.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) async fn blocked(&self) {
        let changed = self.changed.notified();
        if self.get().is_none() {
            changed.await;
        }
    }

    // Serialize a single nonblocking write with revocation. Never hold the
    // lock while waiting for a socket, authorizing, or flushing a body.
    pub(super) fn while_open<T>(&self, send: impl FnOnce() -> T) -> Result<T, Failure> {
        let reason = self.reason.lock().unwrap_or_else(|e| e.into_inner());
        if reason.is_some() {
            return Err(Failure::Denied);
        }
        Ok(send())
    }

    async fn begin(&self, stream: &TcpStream, head: &[u8], body: &[u8]) -> Result<(), Failure> {
        // One writev on the common path; never concatenate the approved body.
        // Recheck the fence on every short-write continuation, not just on
        // the HTTP header. Only a failure after sending bytes is ambiguous.
        let mut started = false;
        let result = idle(async {
            let mut remaining = &mut [IoSlice::new(head), IoSlice::new(body)][..];
            while !remaining.is_empty() {
                stream.writable().await?;
                match self.while_open(|| stream.try_write_vectored(remaining)) {
                    Err(denied) => return Ok(Err(denied)),
                    Ok(Ok(0)) => return Err(std::io::ErrorKind::WriteZero.into()),
                    Ok(Ok(sent)) => {
                        started = true;
                        IoSlice::advance_slices(&mut remaining, sent);
                    }
                    Ok(Err(e)) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                    Ok(Err(e)) => return Err(e),
                }
            }
            Ok(Ok(()))
        })
        .await;
        if started {
            self.upstream(result)?
        } else {
            result?
        }
    }

    fn check(&self) -> Result<(), Failure> {
        if self.get().is_some() {
            return Err(Failure::Denied);
        }
        Ok(())
    }

    // Only actual upstream IO results after begin sent the first byte.
    // Dropping a cancelled transfer or losing the worker is not such a result.
    fn upstream<T>(&self, result: Result<T, Failure>) -> Result<T, Failure> {
        match result {
            Err(Failure::Io | Failure::Deadline) => Err(self.block(ProviderHold::Unresolved)),
            other => other,
        }
    }

    fn check_status(&self, status: Option<u16>) -> Result<(), Failure> {
        if status == Some(200) {
            return Ok(());
        }
        Err(self.block(status.and_then(status_reason).ok_or(Failure::Protocol)?))
    }

    pub(super) fn block(&self, reason: ProviderHold) -> Failure {
        // In-flight requests can fail concurrently. Keep only the first reason.
        self.reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(reason);
        self.changed.notify_waiters();
        Failure::Denied
    }
}

fn status_reason(status: u16) -> Option<ProviderHold> {
    match status {
        401 | 403 => Some(ProviderHold::Authentication),
        402 => Some(ProviderHold::Payment),
        429 => Some(ProviderHold::RateLimit),
        _ => None,
    }
}

enum Framing {
    Length(usize),
    Chunked(Chunks),
    Close,
}

pub(super) async fn receive(
    client: &mut TcpStream,
    path: &str,
    port: u16,
) -> Result<Vec<u8>, Failure> {
    let (buf, head_len) = read_head(client, Failure::Protocol).await?;
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut req = httparse::Request::new(&mut headers);
    match req.parse(&buf) {
        Ok(httparse::Status::Complete(n)) if n == head_len => {}
        _ => return Err(Failure::Protocol),
    }

    if req.method != Some("POST") || req.path != Some(path) || req.version != Some(1) {
        return Err(Failure::Protocol);
    }

    let host = format!("127.0.0.1:{port}");
    if single(req.headers, "host")? != Some(host.as_bytes()) {
        return Err(Failure::Denied);
    }
    for banned in ["transfer-encoding", "expect", "content-encoding"] {
        if req
            .headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case(banned))
        {
            return Err(Failure::Protocol);
        }
    }
    let len = decimal(
        single(req.headers, "content-length")?.ok_or(Failure::Protocol)?,
        cataly_protocol::MAX_RELAY_BODY,
    )?;

    let buffered = buf.len() - head_len;
    if buffered > len {
        return Err(Failure::Protocol);
    }
    let mut body = buf;
    body.copy_within(head_len.., 0);
    body.resize(len, 0);
    idle(client.read_exact(&mut body[buffered..])).await?;
    Ok(body)
}

pub(super) async fn forward(
    hold: &Hold,
    client: &mut TcpStream,
    port: u16,
    body: impl AsRef<[u8]>,
    authorize: impl FnOnce(usize) -> Result<(), Failure>,
) -> Result<(), Failure> {
    hold.check()?;
    let mut up = idle(TcpStream::connect((Ipv4Addr::LOCALHOST, port))).await?;
    let len = body.as_ref().len();
    let request = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
         Content-Type: application/json\r\nAccept: text/event-stream\r\n\
         Content-Length: {len}\r\nConnection: close\r\n\r\n"
    );
    // Don't consume an approval if a hold arrived during connect, or send
    // the POST if another request tripped the hold during authorization.
    hold.check()?;
    authorize(len)?;
    hold.begin(&up, request.as_bytes(), body.as_ref()).await?;
    drop(body);

    let (mut buf, head_len) = hold.upstream(read_head(&mut up, Failure::Io).await)?;
    let mut framing = {
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut resp = httparse::Response::new(&mut headers);
        match resp.parse(&buf) {
            Ok(httparse::Status::Complete(n)) if n == head_len => {}
            _ => return Err(Failure::Protocol),
        }
        hold.check_status(resp.code)?;
        let ct = single(resp.headers, "content-type")?.ok_or(Failure::Protocol)?;
        let media = ct
            .split(|&b| b == b';')
            .next()
            .unwrap_or_default()
            .trim_ascii();
        if !media.eq_ignore_ascii_case(b"text/event-stream")
            || single(resp.headers, "content-encoding")?.is_some()
        {
            return Err(Failure::Protocol);
        }
        match (
            single(resp.headers, "transfer-encoding")?,
            single(resp.headers, "content-length")?,
        ) {
            (Some(te), None) if resp.version == Some(1) && te.eq_ignore_ascii_case(b"chunked") => {
                Framing::Chunked(Chunks::default())
            }
            (None, Some(cl)) => Framing::Length(decimal(cl, MAX_STREAM)?),
            (None, None) => Framing::Close,
            _ => return Err(Failure::Protocol),
        }
    };

    // Relay only complete, checked events. Strip upstream chunk extensions
    // and trailers; the worker already expects a single response per socket.
    const HEAD: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
        Cache-Control: no-cache\r\nConnection: close\r\n\r\n";
    let mut events = Events::default();
    let mut total = 0;
    let end = buf.len();
    buf.resize(MAX_HEAD, 0);
    let mut part = &buf[head_len..end];
    let mut send_head = true;
    loop {
        total += part.len();
        if total > MAX_STREAM {
            return Err(Failure::Oversize);
        }
        // Inspect everything already read before yielding to a worker write.
        // A terminal event must revoke the host even if the worker stalls.
        let complete = match &mut framing {
            Framing::Chunked(chunks) => chunks.push(part, &mut events, hold)?,
            Framing::Length(len) => {
                if total > *len {
                    return Err(Failure::Protocol);
                }
                events.push(part, hold)?;
                total == *len
            }
            Framing::Close => {
                events.push(part, hold)?;
                false
            }
        };
        if complete && !events.complete() {
            return Err(hold.block(ProviderHold::Unresolved));
        }
        if send_head {
            idle(client.write_all(HEAD)).await?;
            send_head = false;
        }
        events.flush(client).await?;
        if complete {
            break;
        }
        let n = hold.upstream(idle(up.read(&mut buf)).await)?;
        if n == 0 {
            if !matches!(framing, Framing::Close) || !events.complete() {
                return Err(hold.block(ProviderHold::Unresolved));
            }
            break;
        }
        part = &buf[..n];
    }
    idle(client.shutdown()).await
}

async fn read_head(stream: &mut TcpStream, eof: Failure) -> Result<(Vec<u8>, usize), Failure> {
    let mut buf = vec![0u8; MAX_HEAD];
    let mut filled = 0;
    loop {
        if filled == MAX_HEAD {
            return Err(Failure::Oversize);
        }
        let n = idle(stream.read(&mut buf[filled..])).await?;
        if n == 0 {
            return Err(eof);
        }
        let start = filled.saturating_sub(3);
        filled += n;
        if let Some(i) = buf[start..filled].windows(4).position(|w| w == b"\r\n\r\n") {
            buf.truncate(filled);
            return Ok((buf, start + i + 4));
        }
    }
}

fn single<'b>(headers: &[httparse::Header<'b>], name: &str) -> Result<Option<&'b [u8]>, Failure> {
    let mut found = None;
    for h in headers.iter().filter(|h| h.name.eq_ignore_ascii_case(name)) {
        if found.replace(h.value).is_some() {
            return Err(Failure::Protocol);
        }
    }
    Ok(found)
}

fn decimal(v: &[u8], max: usize) -> Result<usize, Failure> {
    if v.first().is_none_or(|&b| b == b'0') || !v.iter().all(u8::is_ascii_digit) {
        return Err(Failure::Protocol);
    }
    if v.len() > 9 {
        return Err(Failure::Oversize);
    }
    let n = v.iter().fold(0usize, |n, d| n * 10 + usize::from(d - b'0'));
    if n > max {
        Err(Failure::Oversize)
    } else {
        Ok(n)
    }
}

async fn idle<T>(fut: impl Future<Output = std::io::Result<T>>) -> Result<T, Failure> {
    match tokio::time::timeout(IDLE, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(_)) => Err(Failure::Io),
        Err(_) => Err(Failure::Deadline),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn provider_denial_stops_only_this_host_before_another_connect() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut worker = TcpStream::connect(addr).await.unwrap();
        let (mut client, _) = listener.accept().await.unwrap();

        for (status, reason) in [
            (401, ProviderHold::Authentication),
            (403, ProviderHold::Authentication),
            (402, ProviderHold::Payment),
            (429, ProviderHold::RateLimit),
        ] {
            let hold = Hold::default();
            assert_eq!(hold.get(), None);
            let server = async {
                let (mut peer, _) = listener.accept().await.unwrap();
                let body = receive(&mut peer, "/v1/chat/completions", addr.port())
                    .await
                    .unwrap();
                assert_eq!(body, b"{}");
                // Leave the body outstanding: the status alone must stop the host.
                let head = format!("HTTP/1.1 {status} Denied\r\nContent-Length: 8\r\n\r\n");
                peer.write_all(head.as_bytes()).await.unwrap();
                peer
            };
            let (result, _open) = tokio::join!(
                forward(&hold, &mut client, addr.port(), b"{}", |_| Ok(())),
                server
            );
            assert_eq!(result, Err(Failure::Denied));
            assert_eq!(hold.get(), Some(reason));
            let next = forward(&hold, &mut client, addr.port(), b"{}", |_| {
                panic!("held request reached authorization")
            })
            .await;
            assert_eq!(next, Err(Failure::Denied));
        }
        let listener = listener.into_std().unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(client);
        assert_eq!(worker.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn first_hold_during_authorization_prevents_any_http_bytes() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _worker = TcpStream::connect(addr).await.unwrap();
        let (mut client, _) = listener.accept().await.unwrap();
        let hold = Hold::default();
        assert_eq!(hold.check_status(Some(503)), Err(Failure::Protocol));
        let result = forward(&hold, &mut client, addr.port(), b"{}", |_| {
            assert_eq!(hold.check_status(Some(429)), Err(Failure::Denied));
            assert_eq!(hold.check_status(Some(402)), Err(Failure::Denied));
            Ok(())
        })
        .await;
        assert_eq!(result, Err(Failure::Denied));
        assert_eq!(hold.get(), Some(ProviderHold::RateLimit));
        let (mut peer, _) = listener.accept().await.unwrap();
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    }
}
