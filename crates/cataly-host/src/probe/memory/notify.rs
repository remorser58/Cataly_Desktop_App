//! Watch the visible hierarchy at host startup. A notification is a hint, not
//! proof of pressure: counters are cumulative and can include sibling activity.

use super::{MEMBERSHIP, ROOT, available, hierarchy, invalid, number};
use cataly_core::pressure::HEADROOM;
use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::Errno;
use std::fs::File;
use std::io::{self, Read};
use std::mem::MaybeUninit;
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub(crate) struct Watch {
    stop: UnixStream,
    owner: JoinHandle<()>,
    watching: Arc<AtomicBool>,
}

struct Events {
    fd: OwnedFd,
    sources: Vec<Source>,
    text: String,
}

impl Events {
    fn open(membership: &Path, root: &Path) -> io::Result<Option<Self>> {
        let events = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)?;
        let mut sources = Vec::new();
        let mut text = String::new();
        hierarchy(membership, root, |dir| {
            let path = dir.join("memory.events");
            // Arm before sampling. Neither existing counts nor a queued edge
            // already covered by the baseline should cancel a new worker.
            match inotify::add_watch(&events, &path, WatchFlags::MODIFY | WatchFlags::MOVE_SELF) {
                Ok(_) => {
                    let last = counters(&path, &mut text)?;
                    sources.push(Source { path, last });
                    Ok(())
                }
                Err(Errno::NOENT) => Ok(()),
                Err(err) => Err(err.into()),
            }
        })?;
        Ok((!sources.is_empty()).then_some(Self {
            fd: events,
            sources,
            text,
        }))
    }
}

impl Watch {
    pub(crate) fn start(
        on_pressure: impl Fn() + Send + 'static,
        on_loss: impl FnOnce() + Send + 'static,
    ) -> io::Result<Self> {
        let events = Events::open(Path::new(MEMBERSHIP), Path::new(ROOT))
            .ok()
            .flatten();
        Self::spawn(events, available, on_pressure, on_loss)
    }

    #[cfg(test)]
    pub(crate) fn without_events(on_loss: impl FnOnce() + Send + 'static) -> Self {
        Self::spawn(None, || unreachable!(), || unreachable!(), on_loss).unwrap()
    }

    fn spawn(
        events: Option<Events>,
        measure: impl Fn() -> io::Result<u64> + Send + 'static,
        on_pressure: impl Fn() + Send + 'static,
        on_loss: impl FnOnce() + Send + 'static,
    ) -> io::Result<Self> {
        let watching = Arc::new(AtomicBool::new(events.is_some()));
        let flag = watching.clone();
        let (stop, lifetime) = UnixStream::pair()?;
        stop.set_read_timeout(Some(Duration::from_millis(250)))?;
        let owner = thread::Builder::new()
            .name("memory".into())
            .spawn(move || {
                if let Some(mut events) = events {
                    if observe(&lifetime, &events.fd, || {
                        if pressured(&mut events.sources, &mut events.text, &measure) {
                            on_pressure();
                        }
                    }) {
                        return;
                    }
                    flag.store(false, Ordering::Relaxed);
                }
                // Reuse this thread on loss, including an unavailable hierarchy
                // at startup. Release the inotify descriptor before parking.
                on_loss();
            })?;
        Ok(Self {
            stop,
            owner,
            watching,
        })
    }

    pub(crate) fn active(&self) -> bool {
        self.watching.load(Ordering::Relaxed) && !self.owner.is_finished()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // Wake poll and wait for peer EOF, bounded even if a callback stalls.
        let _ = self.stop.shutdown(Shutdown::Write);
        let _ = self.stop.read(&mut [0]);
    }
}

// True only for explicit shutdown. Other exits need fallback monitoring.
fn observe(lifetime: &UnixStream, events: &OwnedFd, mut sample: impl FnMut()) -> bool {
    let mut fds = [
        PollFd::new(lifetime, PollFlags::IN),
        PollFd::new(events, PollFlags::IN),
    ];
    let mut buf = [MaybeUninit::uninit(); 4096];
    let mut reader = inotify::Reader::new(events, &mut buf);
    loop {
        match poll(&mut fds, None) {
            Err(Errno::INTR) => continue,
            Ok(_) if !fds[0].revents().is_empty() => return true,
            Ok(_) if fds[1].revents() == PollFlags::IN => (),
            _ => return false,
        }
        // Consume just one read before checking shutdown again, even under a
        // continuous stream. Overflow also calls for a full counter snapshot.
        loop {
            match reader.next() {
                Ok(event) => {
                    let hint = ReadFlags::MODIFY | ReadFlags::QUEUE_OVERFLOW;
                    if !event.events().intersects(hint) {
                        return false; // lost watch, unmount or move
                    }
                }
                Err(Errno::INTR | Errno::AGAIN) => break,
                Err(_) => return false,
            }
            if reader.is_buffer_empty() {
                sample();
                break;
            }
        }
    }
}

struct Source {
    path: PathBuf,
    last: [u64; 5],
}

fn pressured(
    sources: &mut [Source],
    text: &mut String,
    measure: impl FnOnce() -> io::Result<u64>,
) -> bool {
    // Advance every baseline before measuring once, including when headroom
    // turns out to be unknown. Never replay a stale event on the next wake.
    let mut changed = false;
    for source in sources {
        if let Ok(next) = counters(&source.path, text) {
            changed |= next.iter().zip(&source.last).any(|(new, old)| new > old);
            source.last = next;
        }
    }
    changed && measure().is_ok_and(|bytes| bytes < HEADROOM)
}

fn counters(path: &Path, text: &mut String) -> io::Result<[u64; 5]> {
    text.clear();
    File::open(path)?.read_to_string(text)?;
    let mut values = [None; 5];
    for line in text.lines() {
        let Some((key, value)) = line.split_once(' ') else {
            return Err(invalid("malformed memory.events"));
        };
        let index = match key {
            "high" => 0,
            "max" => 1,
            "oom" => 2,
            "oom_kill" => 3,
            "oom_group_kill" => 4,
            _ => continue,
        };
        if values[index].replace(number(value)?).is_some() {
            return Err(invalid("duplicate memory.events counter"));
        }
    }
    let [Some(high), Some(max), Some(oom), kill, group] = values else {
        return Err(invalid("missing memory.events counter"));
    };
    Ok([high, max, oom, kill.unwrap_or(0), group.unwrap_or(0)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, sync::mpsc};

    const INITIAL: &str = "low 1\nhigh 4\nmax 2\noom 0\n";

    #[test]
    fn one_measurement_per_batch_without_replaying_unknown_pressure() {
        let temp = tempfile::tempdir().unwrap();
        let mut text = String::new();
        let mut sources = ["parent", "child"].map(|name| {
            let path = temp.path().join(name);
            fs::write(&path, INITIAL).unwrap();
            let last = counters(&path, &mut text).unwrap();
            Source { path, last }
        });
        let mut sample = |room| pressured(&mut sources, &mut text, || room);
        let parent = temp.path().join("parent");
        let child = temp.path().join("child");
        fs::write(&child, "low 9\nhigh 4\nmax 2\noom 0\n").unwrap();
        assert!(!sample(Ok(0)));
        fs::write(&parent, "high 7\nmax 2\noom 0\n").unwrap();
        fs::write(&child, "high 7\nmax 3\noom 1\n").unwrap();
        assert!(!sample(Err(io::ErrorKind::PermissionDenied.into())));
        assert!(!sample(Ok(0)));
        fs::write(&parent, "high 7\nmax 3\noom 0\n").unwrap();
        assert!(!sample(Ok(HEADROOM)));
        fs::write(&child, "high 7\nmax 3\noom 2\n").unwrap();
        assert!(sample(Ok(HEADROOM - 1)));
        assert!(!sample(Ok(0)));
    }

    #[test]
    fn ancestor_wakes_observer_and_idle_drop_releases_callback() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let membership = root.join("membership");
        fs::write(&membership, "0::/leaf\n").unwrap();
        fs::create_dir(root.join("leaf")).unwrap();
        let path = root.join("memory.events");
        let start = || Events::open(&membership, root);
        assert!(start().unwrap().is_none());
        fs::write(&path, "high broken\n").unwrap();
        assert!(start().is_err());
        fs::write(&path, INITIAL).unwrap();
        let (tx, rx) = mpsc::channel();
        let watch = Watch::spawn(
            start().unwrap(),
            || Ok(0),
            move || tx.send(()).unwrap(),
            || unreachable!(),
        )
        .unwrap();
        fs::write(&path, "high 5\nmax 2\noom 0\n").unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(watch.active());
        drop(watch);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn losing_an_armed_file_hands_off_to_fallback_without_another_event() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let membership = root.join("membership");
        fs::write(&membership, "0::/\n").unwrap();
        let path = root.join("memory.events");
        fs::write(&path, INITIAL).unwrap();
        let (tx, rx) = mpsc::channel();
        let watch = Watch::spawn(
            Events::open(&membership, root).unwrap(),
            || Ok(0),
            || unreachable!(),
            move || tx.send(()).unwrap(),
        )
        .unwrap();
        assert!(watch.active());
        fs::rename(path, root.join("moved")).unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!watch.active());
    }
}
