//! Absolute-deadline I/O over a blocking, exclusively used `UnixStream`.
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// Applies one absolute deadline to every read/write. Each call sets the remaining
/// time before I/O, never retries or re-sends, and yields `TimedOut` once the deadline passes.
/// The socket must be in blocking mode and not used concurrently elsewhere.
pub struct Deadline<'a> {
    socket: &'a UnixStream,
    expires: Option<Instant>,
    idle: Option<Duration>,
}

impl<'a> Deadline<'a> {
    pub fn new(socket: &'a UnixStream, expires: Instant) -> Self {
        Self {
            socket,
            expires: Some(expires),
            idle: None,
        }
    }

    /// Host file worker only: no deadline until a read first returns bytes, then `budget`.
    pub fn idle(socket: &'a UnixStream, budget: Duration) -> Self {
        Self {
            socket,
            expires: None,
            idle: Some(budget),
        }
    }

    fn remaining(&self) -> io::Result<Option<Duration>> {
        let Some(e) = self.expires else {
            return Ok(None);
        };
        match e.checked_duration_since(Instant::now()) {
            Some(d) if !d.is_zero() => Ok(Some(d)),
            _ => Err(timed_out()),
        }
    }

    fn finish<T>(&self, r: io::Result<T>) -> io::Result<T> {
        if self.expires.is_some_and(|e| Instant::now() >= e) {
            return Err(timed_out());
        }
        r.map_err(|e| {
            if e.kind() == io::ErrorKind::WouldBlock {
                timed_out()
            } else {
                e
            }
        })
    }
}

fn timed_out() -> io::Error {
    io::ErrorKind::TimedOut.into()
}

impl Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.socket.set_read_timeout(self.remaining()?)?;
        let r = self.socket.read(buf);
        if let Ok(1..) = r
            && let Some(b) = self.idle.take()
        {
            self.expires = Some(Instant::now().checked_add(b).ok_or_else(timed_out)?);
        }
        self.finish(r)
    }
}

impl Write for Deadline<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.socket.set_write_timeout(self.remaining()?)?;
        let r = self.socket.write(buf);
        self.finish(r)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use io::ErrorKind::{TimedOut, WouldBlock};

    #[test]
    fn expired_ready_read_consumes_nothing() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        b.write_all(b"x").unwrap();
        let err = Deadline::new(&a, Instant::now())
            .read(&mut [0; 1])
            .unwrap_err();
        assert_eq!(err.kind(), TimedOut);
        assert_eq!(a.read(&mut [0; 1]).unwrap(), 1);
    }

    #[test]
    fn expired_blocked_read_returns_immediately() {
        let (a, _b) = UnixStream::pair().unwrap();
        let err = Deadline::new(&a, Instant::now())
            .read(&mut [0; 1])
            .unwrap_err();
        assert_eq!(err.kind(), TimedOut);
    }

    #[test]
    fn expired_write_sends_nothing() {
        let (a, mut b) = UnixStream::pair().unwrap();
        assert_eq!(
            Deadline::new(&a, Instant::now())
                .write(b"x")
                .unwrap_err()
                .kind(),
            TimedOut
        );
        b.set_nonblocking(true).unwrap();
        assert_eq!(b.read(&mut [0; 1]).unwrap_err().kind(), WouldBlock);
    }

    #[test]
    fn idle_arms_on_first_bytes_and_checks_after_success() {
        let (a, mut b) = UnixStream::pair().unwrap();
        b.write_all(b"xyz").unwrap();
        assert_eq!(
            Deadline::idle(&a, Duration::from_secs(60))
                .read(&mut [0; 1])
                .unwrap(),
            1
        );
        let mut d = Deadline::idle(&a, Duration::ZERO);
        assert_eq!(d.read(&mut [0; 1]).unwrap_err().kind(), TimedOut);
        assert_eq!(d.read(&mut [0; 1]).unwrap_err().kind(), TimedOut);
    }
}
