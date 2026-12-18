//! Explicit `connect` launch mode. A failed opening never falls back to a
//! legacy request or carries a project path, prompt or approval.
use super::{Deadline, Fault, Reply, Request, call_framed, recv, request_frame, send};
use serde::{Deserialize, Serialize};
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;

/// Maximum encoded opening frame size in bytes, excluding the length prefix.
pub const OPENING_LIMIT: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostRole {
    Files,
    Engine,
    Sessions,
    Workspace,
    Local,
    LocalHistory,
    Recovery,
}

impl HostRole {
    /// Whether this platform ships the role, not a grant or a readiness check.
    pub fn supported_here(self) -> bool {
        match self {
            Self::Files | Self::Recovery => cfg!(any(target_os = "linux", target_os = "macos")),
            Self::Engine | Self::Sessions | Self::Workspace => cfg!(any(
                target_os = "linux",
                all(target_os = "macos", feature = "macos-probe")
            )),
            Self::Local | Self::LocalHistory => cfg!(target_os = "linux"),
        }
    }

    /// Whether a native launcher supplies a separate notification socket.
    /// The negotiated response, not this build preference, controls its use.
    pub fn uses_hints(self) -> bool {
        self.supported_here()
            && matches!(
                self,
                Self::Sessions | Self::Workspace | Self::Local | Self::LocalHistory
            )
    }

    pub(super) fn check_platform(self) -> io::Result<()> {
        // Other Unix targets have only the platform-neutral wire transport.
        if cfg!(any(target_os = "linux", target_os = "macos")) && !self.supported_here() {
            return Err(ErrorKind::Unsupported.into());
        }
        Ok(())
    }

    pub fn argument(self) -> &'static str {
        match self {
            Self::Files => "files",
            Self::Engine => "engine",
            Self::Sessions => "sessions",
            Self::Workspace => "workspace",
            Self::Local => "local",
            Self::LocalHistory => "local-history",
            Self::Recovery => "recovery",
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Opening {
    Connect(HostRole),
}

/// Describes the running role, not authorization or engine availability.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    pub role: HostRole,
    pub hints: bool,
    pub standby: bool,
    pub max_text: usize,
    pub max_review_files: usize,
    pub turn_limit: usize,
}

impl Capabilities {
    fn new(role: HostRole, hints: bool, standby: bool) -> io::Result<Self> {
        let local = matches!(role, HostRole::Local | HostRole::LocalHistory);
        let files = local || matches!(role, HostRole::Files | HostRole::Workspace);
        if (local && !hints)
            || (standby && !local)
            || (hints
                && matches!(
                    role,
                    HostRole::Files | HostRole::Engine | HostRole::Recovery
                ))
        {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(Self {
            role,
            hints,
            standby,
            max_text: if files { super::MAX_TEXT } else { 0 },
            max_review_files: if files { super::MAX_REVIEW_FILES } else { 0 },
            turn_limit: if local { super::TURN_LIMIT } else { 0 },
        })
    }
}

/// Only on a fresh primary socket, after validating inherited descriptors.
/// Both sides require the same frame version. Business IDs still start at 1.
pub fn accept(
    stream: &mut (impl Read + Write),
    role: HostRole,
    hints: bool,
    standby: bool,
) -> io::Result<()> {
    role.check_platform()?;
    let Opening::Connect(expected) = recv(stream, 0, OPENING_LIMIT)?;
    if expected != role {
        return Err(ErrorKind::PermissionDenied.into());
    }
    send(
        stream,
        0,
        Capabilities::new(role, hints, standby)?,
        OPENING_LIMIT,
    )
}

/// One blocking, ordered stream. Constructing it performs no I/O. Use on a
/// worker thread. Transport errors close the stream; `Reply::Error` does not.
/// A request too large to frame yields `Reply::Error(Fault::TooLarge)`
/// without writing it or spending its ID; the stream stays usable.
pub struct Connection {
    socket: UnixStream,
    budget: Duration,
    expected: Option<HostRole>,
    channels: Option<(bool, bool)>,
    capabilities: Option<Capabilities>,
    next: Option<u64>,
}

impl Connection {
    pub fn new(socket: UnixStream, expected: HostRole, budget: Duration) -> Self {
        Self {
            socket,
            budget,
            expected: Some(expected),
            channels: None,
            capabilities: None,
            next: Some(1),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn with_channels(mut self, hints: bool, standby: bool) -> Self {
        self.channels = Some((hints, standby));
        self
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn primary_role(&self) -> Option<HostRole> {
        self.expected
    }

    /// A standby socket can resume observation, never negotiate a primary role.
    pub fn resume(socket: UnixStream, budget: Duration) -> io::Result<(Self, Reply)> {
        HostRole::Local.check_platform()?;
        let mut connection = Self {
            socket,
            budget,
            expected: None,
            channels: None,
            capabilities: None,
            next: Some(1),
        };
        let snapshot = connection.call(Request::ResumeTurns)?;
        if !matches!(snapshot, Reply::Turns(_)) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        Ok((connection, snapshot))
    }

    /// Performs discovery once; `call` also does this lazily for primary sockets.
    pub fn negotiate(&mut self) -> io::Result<Capabilities> {
        if self.next.is_none() {
            return Err(ErrorKind::NotConnected.into());
        }
        if let Some(caps) = self.capabilities {
            return Ok(caps);
        }
        self.expected.ok_or(ErrorKind::Unsupported)?;
        self.exchange(|_, caps, _| caps.ok_or(ErrorKind::InvalidData.into()))
    }

    pub fn call(&mut self, request: Request) -> io::Result<Reply> {
        self.exchange(|stream, _, next| {
            let id = *next;
            let Some(frame) = request_frame(id, &request)? else {
                return Ok(Reply::Error(Fault::TooLarge));
            };
            *next = id.checked_add(1).ok_or(ErrorKind::InvalidData)?;
            call_framed(stream, id, request, &frame)
        })
    }

    fn exchange<T>(
        &mut self,
        action: impl FnOnce(&mut Deadline<'_>, Option<Capabilities>, &mut u64) -> io::Result<T>,
    ) -> io::Result<T> {
        let mut next = self.next.take().ok_or(ErrorKind::NotConnected)?;
        let result = (|| {
            let expires = Instant::now()
                .checked_add(self.budget)
                .ok_or(ErrorKind::InvalidInput)?;
            let mut stream = Deadline::new(&self.socket, expires);
            if let Some(role) = self.expected
                && self.capabilities.is_none()
            {
                role.check_platform()?;
                send(&mut stream, 0, Opening::Connect(role), OPENING_LIMIT)?;
                let caps: Capabilities = recv(&mut stream, 0, OPENING_LIMIT)?;
                if caps != Capabilities::new(role, caps.hints, caps.standby)?
                    || self
                        .channels
                        .is_some_and(|expected| expected != (caps.hints, caps.standby))
                {
                    return Err(ErrorKind::InvalidData.into());
                }
                self.capabilities = Some(caps);
            }
            action(&mut stream, self.capabilities, &mut next)
        })();
        if result.is_ok() {
            self.next = Some(next);
        } else {
            let _ = self.socket.shutdown(Shutdown::Both);
        }
        result
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}
