//! Each private review channel authorizes only the built-in cancellation diagnostic.
//! Nothing read here is interpolated into an OMP command or a shell.

use std::fs::OpenOptions;
use std::io::{IsTerminal, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Instant;

use cataly_core::CancelCheck;
use rustix::event::{PollFd, PollFlags, Timespec, poll};

use super::Failure;
use cataly_protocol::{self as wire, Reply, Request};

pub(super) struct Review {
    pub(super) check: CancelCheck,
    pub(super) channel: OwnedFd,
    pub(super) receipt: Option<super::receipt::Pending>,
}

fn challenge(session: &str, expires: Instant) -> std::io::Result<(CancelCheck, String)> {
    let random = super::session_id()?;
    let token = random.get(..8).ok_or(std::io::ErrorKind::InvalidData)?;
    Ok((
        CancelCheck::new(session, token, expires),
        format!("{}{token}", CancelCheck::CONFIRM_PREFIX),
    ))
}

impl Review {
    pub(super) fn desktop(
        channel: &mut std::os::unix::net::UnixStream,
        session: &str,
    ) -> std::io::Result<Option<Self>> {
        let expires = Instant::now() + wire::APPROVAL_WINDOW;
        let (mut check, phrase) = challenge(session, expires)?;
        let mut conversation = wire::Deadline::new(channel, expires);
        wire::respond(
            &mut conversation,
            1,
            Reply::Confirm {
                session: session.into(),
                phrase,
            },
        )?;
        let Request::Decide { input } = wire::receive(&mut conversation, 2)? else {
            return Ok(None);
        };
        if !check.decide(&input, Instant::now()) {
            return Ok(None);
        }
        Ok(Some(Self {
            check,
            channel: channel.try_clone()?.into(),
            receipt: None,
        }))
    }

    pub(super) fn request(engine: &Path, session: &str) -> Result<Self, Failure> {
        let mut tty = terminal()?;
        let expires = Instant::now() + wire::APPROVAL_WINDOW;
        let (mut check, phrase) = challenge(session, expires).map_err(|_| Failure::Profile)?;
        writeln!(tty,
            "취소 진단 · {engine:?}\n임시 세션 {session}\n임시 폴더에서 `sleep 2`를 한 번 실행하고 즉시 `abort_bash`로 취소를 요청합니다.\n30초 이내에 {phrase} 입력 시에만 실행합니다. Enter 또는 다른 입력은 거절입니다."
        ).map_err(|_| Failure::Terminal)?;
        let mut line = [0; 64];
        let answer = read_decision(&mut tty, expires, &mut line)?;
        if !check.decide(answer, Instant::now()) {
            return Err(Failure::Denied);
        }
        Ok(Self {
            check,
            channel: tty.into(),
            receipt: None,
        })
    }

    // Consume at the last possible moment. A hangup, a second line of input
    // (including a revocation), or an expired decision closes the gate.
    pub(super) fn begin(&mut self, session: &str) -> bool {
        if self.receipt.as_ref().is_some_and(|r| r.check().is_err()) {
            self.check.storage_failed();
            return false;
        }
        if !still_connected(&self.channel) {
            self.check.disconnect();
            return false;
        }
        self.check.begin(session, Instant::now())
    }
}

pub(super) fn terminal() -> Result<std::fs::File, Failure> {
    if !std::io::stdin().is_terminal() {
        return Err(Failure::Terminal);
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open("/dev/tty")
        .map_err(|_| Failure::Terminal)
}

pub(super) fn read_decision<'a>(
    tty: &mut std::fs::File,
    expires: Instant,
    line: &'a mut [u8; 64],
) -> Result<&'a str, Failure> {
    let timeout = Timespec::try_from(expires.saturating_duration_since(Instant::now()))
        .map_err(|_| Failure::Terminal)?;
    let mut fds = [PollFd::new(&*tty, PollFlags::IN)];
    if poll(&mut fds, Some(&timeout)).map_err(|_| Failure::Terminal)? == 0
        || fds[0].revents() != PollFlags::IN
    {
        return Err(Failure::Denied);
    }
    let n = tty.read(line).map_err(|_| Failure::Terminal)?;
    std::str::from_utf8(&line[..n])
        .ok()
        .and_then(|s| s.strip_suffix('\n'))
        .ok_or(Failure::Denied)
}

pub(super) fn still_connected(channel: &impl std::os::fd::AsFd) -> bool {
    let mut fds = [PollFd::new(channel, PollFlags::IN)];
    matches!(poll(&mut fds, Some(&Timespec::default())), Ok(0))
}
