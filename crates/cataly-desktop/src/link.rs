//! A private, unnamed socket per host role. No PATH lookup, shared listening
//! port, ambient OMP credentials or shell. All blocking calls run off GTK.

use cataly_protocol::{self as wire, Connection, HostLaunch, Reply, Request};
use futures_util::lock::Mutex;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

#[derive(Clone)]
pub(super) struct Local {
    pub guard: PathBuf,
    pub engine: PathBuf,
    pub port: String,
    pub model: String,
    pub records: PathBuf,
    pub keep_history: bool,
    pub jobs: Option<u32>,
}

// GTK only queues work. The connection is borrowed across the blocking task,
// and discarded on a broken frame rather than reusing an ambiguous id.
#[derive(Clone)]
pub(super) struct Client {
    host: Rc<Host>,
    window: u64,
    closing: Rc<Cell<bool>>,
}

struct Host {
    link: Mutex<Option<Link>>,
    mode: Cell<Mode>,
    active: Cell<bool>,
    windows: RefCell<HashMap<u64, Box<dyn Fn()>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Primary,
    Unobserved,
    Restored,
    Detached,
    Lost,
}

impl Client {
    pub fn project(local: Option<&Local>) -> io::Result<(Self, Option<UnixStream>)> {
        let (link, hints) = if let Some(config) = local {
            let (mut link, hints) = Link::spawn(HostLaunch::Local {
                guard: &config.guard,
                engine: &config.engine,
                port: &config.port,
                model: &config.model,
                records: &config.records,
                keep_history: config.keep_history,
                standby: true,
            })?;
            link.jobs = config.jobs;
            (link, hints)
        } else {
            Link::spawn(HostLaunch::Files)?
        };
        Ok((
            Self {
                host: Rc::new(Host {
                    link: Mutex::new(Some(link)),
                    mode: Cell::new(Mode::Primary),
                    active: Cell::new(false),
                    windows: RefCell::default(),
                }),
                window: 0,
                closing: Rc::default(),
            },
            hints,
        ))
    }

    pub fn register(&self, on_read_only: impl Fn() + 'static) {
        if !self.writable() {
            on_read_only();
        }
        self.host
            .windows
            .borrow_mut()
            .insert(self.window, Box::new(on_read_only));
    }

    pub fn restored(&self) -> bool {
        self.host.mode.get() == Mode::Restored
    }

    pub fn writable(&self) -> bool {
        self.host.mode.get() == Mode::Primary
    }

    pub fn observation_lost(&self) {
        if self.writable() {
            // The control socket may still be live. Keep it for revoking
            // window contexts, never for submitting new work without hints.
            self.restrict(Mode::Unobserved);
        }
    }

    fn has_projects(&self) -> bool {
        matches!(self.host.mode.get(), Mode::Primary | Mode::Unobserved)
    }

    pub fn closing(&self) -> bool {
        self.closing.get()
    }

    pub fn begin_close(&self) -> bool {
        !self.closing.replace(true)
    }

    pub fn cancel_close(&self) {
        self.closing.set(false);
    }

    pub fn primary_window(&self) -> bool {
        self.window == 0
    }

    pub fn last_window(&self) -> bool {
        self.host.windows.borrow().len() == 1
    }

    pub fn active(&self) -> bool {
        self.host.active.get()
    }

    pub async fn open_window(&self) -> Result<Self, wire::Fault> {
        match self.call(Request::OpenWindow).await {
            Ok(Reply::Window { window })
                if window != 0 && !self.host.windows.borrow().contains_key(&window) =>
            {
                Ok(Self {
                    host: self.host.clone(),
                    window,
                    closing: Rc::default(),
                })
            }
            Ok(Reply::Error(fault)) => Err(fault),
            _ => Err(wire::Fault::Unavailable),
        }
    }

    // The caller serializes window creation and retirement, including the
    // close prompt. Only the last window owns the socket shutdown decision.
    pub async fn close_window(&self) -> bool {
        if self.has_projects() {
            let result = self
                .call(Request::CloseWindow {
                    window: self.window,
                })
                .await;
            // Resuming destroys *all* project contexts. Never replay a close
            // on that generation, or send subsequent work to a retired id.
            if self.has_projects()
                && !matches!(result, Ok(Reply::WindowClosed { window }) if window == self.window)
            {
                return false;
            }
        }
        if self.last_window() {
            self.host.link.lock().await.take();
        }
        self.host.windows.borrow_mut().remove(&self.window);
        true
    }

    fn restrict(&self, mode: Mode) {
        if self.host.mode.replace(mode) == Mode::Primary {
            for disable in self.host.windows.borrow().values() {
                disable();
            }
        }
    }

    pub async fn call(&self, request: Request) -> io::Result<Reply> {
        let watch = matches!(request, Request::WatchTurns);
        let read = watch || matches!(request, Request::ReadTurn { .. });
        let shared = read || matches!(request, Request::StopTurn { .. });
        let close = matches!(request, Request::CloseWindow { .. });
        let detach = matches!(request, Request::DetachTurns { .. });
        let recovery = matches!(request, Request::Recovery);
        let mode = self.host.mode.get();
        let mut slot = self.host.link.lock().await;
        // Recheck after waiting for other windows. A queued decision must not
        // follow a close, or cross a control generation boundary.
        let permitted = match self.host.mode.get() {
            Mode::Primary => true,
            Mode::Unobserved => close,
            Mode::Restored => shared,
            Mode::Detached | Mode::Lost => return Err(ErrorKind::NotConnected.into()),
        };
        if !permitted
            || (!read && self.closing() != (close || detach))
            || (!read && !close && self.host.mode.get() != mode)
            || (detach && !self.last_window())
        {
            return Ok(Reply::Error(wire::Fault::NotSent));
        }
        let mut link = slot.take().ok_or(ErrorKind::NotConnected)?;
        let final_close = (close || detach) && self.last_window();
        let request =
            if self.primary_window() || shared || close || matches!(request, Request::OpenWindow) {
                request
            } else {
                Request::InWindow {
                    window: self.window,
                    request: Box::new(request),
                }
            };
        let result = gtk::gio::spawn_blocking(move || {
            match link.call(request) {
                Ok(reply) => Ok((link, reply, false)),
                // Neither a startup status query nor a final shutdown is
                // permission to establish a new control generation.
                Err(error) if recovery || final_close => Err(error),
                Err(error) => {
                    let Some(socket) = link.reserve.take() else {
                        return Err(error);
                    };
                    // Never retry the interrupted command. A new control
                    // generation can only observe and stop existing turns.
                    drop(link);
                    let (connection, snapshot) =
                        Connection::resume(socket, Duration::from_secs(3))?;
                    let fresh = Link {
                        connection,
                        reserve: None,
                        jobs: None,
                    };
                    let reply = if watch {
                        snapshot
                    } else {
                        Reply::Error(wire::Fault::Unavailable)
                    };
                    Ok((fresh, reply, true))
                }
            }
        })
        .await
        .map_err(|_| io::Error::from(ErrorKind::BrokenPipe))
        .and_then(|result| result);
        let (link, reply, restored) = result.inspect_err(|_| self.restrict(Mode::Lost))?;
        if detach && matches!(reply, Reply::Detached) {
            // Detach is terminal. Drop both sockets without a CloseWindow
            // or a subsequent watch that would invalidate the handoff.
            self.host.mode.set(Mode::Detached);
            return Ok(reply);
        }
        if restored {
            self.restrict(Mode::Restored);
            // The interrupted operation may have started a job. Until the
            // first standby snapshot, closing must not silently stop it.
            self.host.active.set(true);
        }
        // A newly admitted turn can precede its hint. Closing the last
        // screen in that gap must still require an explicit stop decision.
        match &reply {
            Reply::Turn(turn) if turn.phase != wire::TurnPhase::Finished => {
                self.host.active.set(true);
            }
            Reply::Turns(turns) => self
                .host
                .active
                .set(turns.iter().any(|t| t.phase != wire::TurnPhase::Finished)),
            _ => {}
        }
        *slot = Some(link);
        Ok(reply)
    }
}

pub struct Link {
    connection: Connection,
    reserve: Option<UnixStream>,
    jobs: Option<u32>,
}

impl Link {
    pub fn recovery(records: &Path) -> io::Result<Reply> {
        // This one-shot reader runs on the blocking pool. It owns the child
        // until reaped; do not also register it with the GUI event loop.
        let mut host = HostLaunch::Recovery { records }.spawn(&Self::binary()?)?;
        let response = host
            .connection
            .negotiate()
            .and_then(|_| host.connection.call(Request::Recovery));
        let status = host.shutdown();
        let reply = response?;
        if !status?.success() {
            return Err(ErrorKind::BrokenPipe.into());
        }
        Ok(reply)
    }

    fn binary() -> io::Result<PathBuf> {
        Ok(std::env::current_exe()?.with_file_name("cataly-host"))
    }

    pub fn start(engine: Option<&Path>) -> io::Result<Self> {
        let launch = match engine {
            Some(engine) => HostLaunch::Engine {
                engine,
                receipt: None,
            },
            None => HostLaunch::Files,
        };
        Ok(Self::spawn(launch)?.0)
    }

    fn spawn(launch: HostLaunch<'_>) -> io::Result<(Self, Option<UnixStream>)> {
        let host = launch.spawn(&Self::binary()?)?;
        // GLib reaps without waiting on the UI thread or racing OMP's own
        // descendant supervisor. The socket is the lifetime of this session.
        gtk::glib::source::child_watch_add(gtk::glib::Pid(host.child.id() as i32), |_, _| {});
        Ok((
            Self {
                connection: host.connection,
                reserve: host.standby,
                jobs: None,
            },
            host.hints,
        ))
    }

    pub fn call(&mut self, request: Request) -> io::Result<Reply> {
        // Never send a standby request when primary discovery itself failed.
        if self.reserve.is_some() && !self.connection.negotiate().is_ok_and(|caps| caps.standby) {
            self.reserve = None;
            return Err(ErrorKind::NotConnected.into());
        }
        // This is primary setup, not a recoverable business request. An
        // unconfirmed ceiling must not fall back to the host's default.
        if let Some(jobs) = self.jobs.take()
            && !matches!(
                self.connection.call(Request::SetCapacity { jobs }),
                Ok(Reply::Capacity { jobs: accepted }) if accepted == jobs
            )
        {
            self.reserve = None;
            return Err(ErrorKind::InvalidData.into());
        }
        self.connection.call(request)
    }
}
