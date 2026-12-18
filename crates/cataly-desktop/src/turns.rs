use std::{
    cell::{Cell, RefCell},
    os::unix::net::UnixStream,
    rc::{Rc, Weak},
};

use cataly_protocol::{Fault, MAX_JOBS, Reply, Request, SESSION_CHANGE, TurnInfo, TurnPhase};
use gtk::{gio, glib, prelude::*};

use crate::link::Client;

// WatchTurns arms exactly one edge for the entire connection. Only this
// observer consumes it. Each screen keeps its own selection and page cursor.
pub(super) struct Feed {
    panels: RefCell<Vec<Weak<Turns>>>,
    snapshot: RefCell<Option<Rc<Vec<TurnInfo>>>>,
    connected: Cell<bool>,
}

impl Feed {
    pub(super) fn new(client: Client, hints: UnixStream) -> Result<Rc<Self>, glib::Error> {
        let hints = gio::Socket::from_fd(hints.into())?;
        let feed = Rc::new(Self {
            panels: RefCell::default(),
            snapshot: RefCell::default(),
            connected: Cell::new(true),
        });
        let weak = Rc::downgrade(&feed);
        glib::MainContext::default().spawn_local_with_priority(
            glib::Priority::DEFAULT_IDLE,
            async move {
                while let Ok(Reply::Turns(turns)) = client.call(Request::WatchTurns).await {
                    let Some(feed) = weak.upgrade() else {
                        return;
                    };
                    let turns = Rc::new(turns);
                    feed.snapshot.replace(Some(turns.clone()));
                    feed.each(|panel| panel.watched(turns.clone()));
                    drop(feed);

                    // GLib waits for readiness; no worker thread, timer, or
                    // second registration while a refresh is outstanding.
                    gio::prelude::SocketExtManual::create_source_future(
                        &hints,
                        glib::IOCondition::IN,
                        gio::Cancellable::NONE,
                        glib::Priority::DEFAULT_IDLE,
                    )
                    .await;
                    let mut byte = [0];
                    if !matches!(
                        hints.receive_with_blocking(&mut byte, false, gio::Cancellable::NONE),
                        Ok(1)
                    ) || byte[0] != SESSION_CHANGE
                    {
                        break;
                    }
                    let Some(feed) = weak.upgrade() else {
                        return;
                    };
                    feed.snapshot.take();
                    feed.each(|panel| panel.state.borrow_mut().refresh = true);
                }
                if let Some(feed) = weak.upgrade() {
                    feed.connected.set(false);
                    client.observation_lost();
                    feed.each(|panel| panel.disconnect());
                }
            },
        );
        Ok(feed)
    }

    fn each(&self, update: impl Fn(&Rc<Turns>)) {
        self.panels.borrow_mut().retain(|weak| {
            if let Some(panel) = weak.upgrade() {
                update(&panel);
                true
            } else {
                false
            }
        });
    }
}

pub(super) struct Turns {
    pub(super) widget: gtk::Box,
    client: Client,
    running: Cell<bool>,
    syncing_choice: Cell<bool>,
    state: RefCell<State>,
    sessions: gtk::StringList,
    choice: gtk::DropDown,
    status: gtk::Label,
    stop: gtk::Button,
    forget: gtk::Button,
    apply: gtk::Button,
    text: gtk::TextBuffer,
}

struct State {
    connected: bool,
    refresh: bool,
    turns: Rc<Vec<TurnInfo>>,
    selected: Option<String>,
    selection: u64,
    preview: Preview,
    read_errors: Vec<(String, u64, Fault)>,
    action: Option<Action>,
    action_error: Option<(String, u64, Fault)>,
    stop_requested: Vec<String>,
}

#[derive(Default)]
struct Preview {
    offset: u64,
    total: Option<u64>,
    final_text: String,
    complete: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActionKind {
    Stop,
    Forget,
}

#[derive(Clone)]
struct Action {
    kind: ActionKind,
    session: String,
    version: u64,
}

struct Read {
    session: String,
    version: u64,
    selection: u64,
    offset: u64,
}

enum Work {
    Read(Read),
    Action(Action),
}

impl Work {
    fn request(&self) -> Request {
        match self {
            Self::Read(read) => Request::ReadTurn {
                session: read.session.clone(),
                version: read.version,
                offset: read.offset,
            },
            Self::Action(action) => match action.kind {
                ActionKind::Stop => Request::StopTurn {
                    session: action.session.clone(),
                },
                ActionKind::Forget => Request::ForgetTurn {
                    session: action.session.clone(),
                    version: action.version,
                },
            },
        }
    }
}

impl State {
    fn visible(&self) -> impl Iterator<Item = &TurnInfo> {
        self.turns.iter().take(MAX_JOBS)
    }

    fn selected_turn(&self) -> Option<&TurnInfo> {
        let session = self.selected.as_deref()?;
        self.visible().find(|turn| turn.session == session)
    }

    fn read_error(&self, turn: &TurnInfo) -> Option<Fault> {
        self.read_errors
            .iter()
            .find(|(session, version, _)| session == &turn.session && *version == turn.version)
            .map(|(_, _, fault)| *fault)
    }

    fn can_act(&self, kind: ActionKind, turn: &TurnInfo) -> bool {
        match kind {
            ActionKind::Stop => {
                matches!(
                    turn.phase,
                    TurnPhase::Starting | TurnPhase::Sending | TurnPhase::Responding
                ) && !self.stop_requested.contains(&turn.session)
            }
            ActionKind::Forget => turn.phase == TurnPhase::Finished,
        }
    }

    fn next_work(&mut self) -> Option<Work> {
        if !self.connected {
            return None;
        }
        if let Some(action) = self.action.clone() {
            if self.turns.iter().any(|turn| {
                turn.session == action.session
                    && (action.kind == ActionKind::Stop || turn.version == action.version)
                    && self.can_act(action.kind, turn)
            }) {
                return Some(Work::Action(action));
            }
            self.action = None;
        }
        if self.refresh {
            return None;
        }
        let turn = self.selected_turn()?;
        if self.read_error(turn).is_some() {
            return None;
        }
        let needs_read = if turn.phase == TurnPhase::Finished {
            turn.bytes > 0 && !self.preview.complete
        } else {
            self.preview.offset < self.preview.total.unwrap_or(turn.bytes)
        };
        needs_read.then(|| {
            Work::Read(Read {
                session: turn.session.clone(),
                version: turn.version,
                selection: self.selection,
                offset: self.preview.offset,
            })
        })
    }

    fn reset_preview(&mut self) {
        self.selection = self.selection.wrapping_add(1);
        self.preview = Preview::default();
    }

    fn install(&mut self, turns: Rc<Vec<TurnInfo>>) -> bool {
        let previous = self.selected_turn().cloned();
        self.stop_requested.retain(|session| {
            let old = self.turns.iter().find(|turn| &turn.session == session);
            let new = turns.iter().find(|turn| &turn.session == session);
            matches!((old, new), (Some(old), Some(new))
                if new.phase != TurnPhase::Finished && !replaced(old, new))
        });

        self.turns = turns;
        self.selected = self
            .selected
            .take()
            .filter(|session| self.visible().any(|turn| &turn.session == session))
            .or_else(|| self.turns.first().map(|turn| turn.session.clone()));

        match (previous.as_ref(), self.selected_turn()) {
            (None, None) => false,
            (Some(old), Some(new)) if !replaced(old, new) => {
                if new.phase == TurnPhase::Finished
                    && (old.phase != TurnPhase::Finished
                        || old.version != new.version
                        || old.bytes != new.bytes)
                {
                    self.reset_preview();
                    return old.phase == TurnPhase::Finished;
                }
                false
            }
            _ => {
                self.reset_preview();
                true
            }
        }
    }
}

fn replaced(old: &TurnInfo, new: &TurnInfo) -> bool {
    old.session != new.session
        || old.root != new.root
        || new.version < old.version
        || new.bytes < old.bytes
        || (old.started && !new.started)
        || (old.phase == TurnPhase::Finished && new.phase != TurnPhase::Finished)
        || (old.phase != TurnPhase::Starting && new.phase == TurnPhase::Starting)
}

impl Turns {
    pub(super) fn new(client: Client, feed: &Feed) -> Rc<Self> {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let sessions = gtk::StringList::new(&[]);
        let choice = gtk::DropDown::new(Some(sessions.clone()), None::<gtk::Expression>);
        choice.update_property(&[gtk::accessible::Property::Label("검토 세션")]);
        widget.append(&choice);

        let status = gtk::Label::new(None);
        status.set_xalign(0.0);
        status.set_wrap(true);
        widget.append(&status);

        let view = gtk::TextView::builder()
            .editable(false)
            .cursor_visible(false)
            .wrap_mode(gtk::WrapMode::WordChar)
            .build();
        view.update_property(&[gtk::accessible::Property::Label("모델 검토 결과")]);
        let scroll = gtk::ScrolledWindow::builder()
            .child(&view)
            .min_content_height(120)
            .vexpand(true)
            .build();
        widget.append(&scroll);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let stop = gtk::Button::with_label("중지 요청");
        let forget = gtk::Button::with_label("결과 지우기");
        actions.append(&stop);
        let apply = gtk::Button::with_label("수정안 비교 및 적용");
        actions.append(&apply);
        actions.append(&forget);
        widget.append(&actions);

        let panel = Rc::new(Self {
            widget,
            client,
            running: Cell::new(false),
            syncing_choice: Cell::new(false),
            state: RefCell::new(State {
                connected: feed.connected.get(),
                refresh: true,
                turns: Rc::default(),
                selected: None,
                selection: 0,
                preview: Preview::default(),
                read_errors: Vec::new(),
                action: None,
                action_error: None,
                stop_requested: Vec::new(),
            }),
            sessions,
            choice,
            status,
            stop,
            forget,
            apply,
            text: view.buffer(),
        });

        let weak = Rc::downgrade(&panel);
        panel.apply.connect_clicked(move |_| {
            let Some(panel) = weak.upgrade() else {
                return;
            };
            if panel.client.closing() || !panel.client.writable() {
                return;
            }
            let Some(parent) = panel.widget.root().and_downcast::<gtk::Window>() else {
                return;
            };
            let Some(session) = panel.state.borrow().selected.clone() else {
                return;
            };
            crate::apply::show(&parent, panel.client.clone(), session);
        });
        let weak = Rc::downgrade(&panel);
        panel.choice.connect_selected_notify(move |choice| {
            if let Some(panel) = weak.upgrade() {
                panel.select(choice.selected());
            }
        });
        for (button, kind) in [
            (&panel.stop, ActionKind::Stop),
            (&panel.forget, ActionKind::Forget),
        ] {
            let weak = Rc::downgrade(&panel);
            button.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    panel.queue(kind);
                }
            });
        }
        let mut panels = feed.panels.borrow_mut();
        panels.retain(|weak| weak.strong_count() > 0);
        panels.push(Rc::downgrade(&panel));
        if let Some(snapshot) = feed.snapshot.borrow().as_ref() {
            panel.watched(snapshot.clone());
        } else {
            panel.render();
        }
        panel
    }

    pub(super) fn background_candidates(&self) -> Vec<String> {
        let state = self.state.borrow();
        if !state.connected
            || state.refresh
            || !self.client.writable()
            || state.action.is_some()
            || state
                .turns
                .iter()
                .any(|t| !matches!(t.phase, TurnPhase::Finished | TurnPhase::Responding))
        {
            return Vec::new();
        }
        state
            .turns
            .iter()
            .filter(|t| t.phase == TurnPhase::Responding)
            .map(|t| t.session.clone())
            .collect()
    }

    pub(super) fn active(&self) -> bool {
        self.client.active() || !self.state.borrow().connected
    }

    fn select(self: &Rc<Self>, index: u32) {
        if self.syncing_choice.get() {
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            let selected = state
                .visible()
                .nth(index as usize)
                .map(|t| t.session.clone());
            if !state.connected || state.selected == selected {
                return;
            }
            state.selected = selected;
            state.reset_preview();
        }
        self.text.set_text("");
        self.render();
        self.drive();
    }

    fn queue(self: &Rc<Self>, kind: ActionKind) {
        if self.client.closing() || (kind == ActionKind::Forget && !self.client.writable()) {
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            if !state.connected || state.action.is_some() {
                return;
            }
            let Some(turn) = state
                .selected_turn()
                .filter(|turn| state.can_act(kind, turn))
            else {
                return;
            };
            state.action = Some(Action {
                kind,
                session: turn.session.clone(),
                version: turn.version,
            });
            state.action_error = None;
        }
        self.render();
        self.drive();
    }

    fn drive(self: &Rc<Self>) {
        if !self.state.borrow().connected || self.running.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local_with_priority(
            glib::Priority::DEFAULT_IDLE,
            async move {
                let Some(panel) = weak.upgrade() else {
                    return;
                };
                let work = panel.state.borrow_mut().next_work();
                let Some(work) = work else {
                    panel.running.set(false);
                    panel.render();
                    return;
                };
                let client = panel.client.clone();
                drop(panel);

                let reply = client.call(work.request()).await;
                let Some(panel) = weak.upgrade() else {
                    return;
                };
                panel.running.set(false);
                if !panel.state.borrow().connected {
                    return;
                }
                let Ok(reply) = reply else {
                    panel.disconnect();
                    return;
                };
                match work {
                    Work::Read(read) => panel.read_finished(read, reply),
                    Work::Action(action) => panel.action_finished(action, reply),
                }
                panel.render();
                panel.drive();
            },
        );
    }

    fn watched(self: &Rc<Self>, turns: Rc<Vec<TurnInfo>>) {
        let clear = {
            let mut state = self.state.borrow_mut();
            state.refresh = false;
            state.read_errors.clear();
            let clear = state.install(turns);
            if state
                .selected_turn()
                .is_some_and(|turn| turn.phase != TurnPhase::Finished)
            {
                state.preview.total = None;
            }
            clear
        };
        if clear {
            self.text.set_text("");
        }
        self.render();
        self.drive();
    }

    fn read_finished(&self, read: Read, reply: Reply) {
        let update = {
            let mut state = self.state.borrow_mut();
            if state.refresh || state.selection != read.selection {
                return;
            }
            let Some(turn) = state
                .selected_turn()
                .filter(|turn| turn.session == read.session && turn.version == read.version)
            else {
                return;
            };
            let finished = turn.phase == TurnPhase::Finished;
            let preview = &mut state.preview;
            let fault = match reply {
                Reply::Preview {
                    path,
                    offset,
                    total,
                    cursor,
                    text,
                } if path == read.session
                    && offset == read.offset
                    && offset == preview.offset
                    && cursor == read.version
                    && (!finished || preview.total.is_none_or(|prior| prior == total)) =>
                {
                    preview.offset += text.len() as u64;
                    preview.total = Some(total);
                    if !finished {
                        Some(Ok((false, text)))
                    } else {
                        preview.final_text.push_str(&text);
                        if preview.offset == total {
                            preview.complete = true;
                            Some(Ok((true, std::mem::take(&mut preview.final_text))))
                        } else {
                            None
                        }
                    }
                }
                Reply::Error(fault) => Some(Err(fault)),
                _ => Some(Err(Fault::Unavailable)),
            };
            match fault {
                Some(Err(fault)) => {
                    if finished {
                        state.preview = Preview::default();
                    }
                    state.read_errors.push((read.session, read.version, fault));
                    None
                }
                Some(Ok(update)) => Some(update),
                None => None,
            }
        };
        if let Some((replace, text)) = update {
            if replace {
                self.text.set_text(&text);
            } else {
                self.text.insert(&mut self.text.end_iter(), &text);
            }
        }
    }

    fn action_finished(&self, action: Action, reply: Reply) {
        let clear = {
            let mut state = self.state.borrow_mut();
            state.action = None;
            match reply {
                Reply::Turn(turn)
                    if action.kind == ActionKind::Stop && turn.session == action.session =>
                {
                    let still_active = turn.phase != TurnPhase::Finished;
                    let clear = if state.refresh {
                        false
                    } else {
                        let mut turns = state.turns.as_ref().clone();
                        if let Some(row) =
                            turns.iter_mut().find(|row| row.session == action.session)
                        {
                            *row = turn;
                        }
                        state.install(Rc::new(turns))
                    };
                    if still_active && !state.stop_requested.contains(&action.session) {
                        state.stop_requested.push(action.session);
                    }
                    clear
                }
                Reply::Acknowledged { id }
                    if action.kind == ActionKind::Forget && id == action.session =>
                {
                    let mut turns = state.turns.as_ref().clone();
                    turns.retain(|turn| turn.session != id || turn.version != action.version);
                    state.install(Rc::new(turns))
                }
                reply => {
                    let fault = match reply {
                        Reply::Error(fault) => fault,
                        _ => Fault::Unavailable,
                    };
                    state.action_error = Some((action.session, action.version, fault));
                    false
                }
            }
        };
        if clear {
            self.text.set_text("");
        }
    }

    fn disconnect(&self) {
        {
            let mut state = self.state.borrow_mut();
            state.connected = false;
            state.action = None;
            state.reset_preview();
        }
        self.render();
    }

    fn render(&self) {
        let state = self.state.borrow();
        let labels: Vec<_> = state.visible().map(|turn| turn.session.as_str()).collect();
        let index = labels
            .iter()
            .position(|session| Some(*session) == state.selected.as_deref())
            .map_or(u32::MAX, |index| index as u32);

        self.syncing_choice.set(true);
        if self.sessions.n_items() as usize != labels.len()
            || labels
                .iter()
                .enumerate()
                .any(|(index, label)| self.sessions.string(index as u32).as_deref() != Some(*label))
        {
            self.sessions.splice(0, self.sessions.n_items(), &labels);
        }
        self.choice.set_selected(index);
        self.syncing_choice.set(false);
        self.choice
            .set_sensitive(state.connected && !labels.is_empty());

        let selected = state.selected_turn();
        let ready = state.connected && state.action.is_none();
        self.stop.set_visible(
            state.connected && selected.is_some_and(|t| t.phase != TurnPhase::Finished),
        );
        self.apply
            .set_visible(ready && !self.client.restored() && selected.is_some_and(|t| t.editable));
        self.forget.set_visible(
            state.connected && selected.is_some_and(|t| t.phase == TurnPhase::Finished),
        );
        self.stop
            .set_sensitive(ready && selected.is_some_and(|t| state.can_act(ActionKind::Stop, t)));
        self.forget
            .set_sensitive(ready && selected.is_some_and(|t| state.can_act(ActionKind::Forget, t)));

        if !state.connected {
            self.status.set_text("상태 알 수 없음 · 연결 끊김");
            return;
        }
        let Some(turn) = selected else {
            self.status.set_text(if state.refresh {
                "검토 상태 확인 중"
            } else {
                "검토 세션 없음"
            });
            return;
        };
        let phase = match turn.phase {
            TurnPhase::Starting => "시작 중",
            TurnPhase::Sending => "전송 중",
            TurnPhase::Responding => "응답 수신 중",
            TurnPhase::Stopping => "중지 요청됨",
            TurnPhase::Finished if turn.success => "성공",
            TurnPhase::Finished if turn.started => "결과 확인 필요 · 부분 응답일 수 있음",
            TurnPhase::Finished => "종료",
        };
        let started = if turn.started {
            "OMP 전송 시작됨"
        } else {
            "OMP 전송 전"
        };
        let mut status = format!("{} · {phase} · {started}", turn.root);
        if state.stop_requested.contains(&turn.session)
            && matches!(
                turn.phase,
                TurnPhase::Starting | TurnPhase::Sending | TurnPhase::Responding
            )
        {
            status.push_str(" · 중지 요청됨");
        }
        if let Some(cause) = turn.cause {
            status.push_str(&format!(" · {}", fault_label(cause)));
        }
        if turn.storage_failed && turn.cause != Some(Fault::Storage) {
            status.push_str(" · 저장 실패");
        }
        match state.read_error(turn) {
            Some(Fault::Changed) => status.push_str(" · 결과 갱신 대기 중"),
            Some(fault) => status.push_str(&format!(" · 결과 읽기 실패 ({})", fault_label(fault))),
            None if turn.phase == TurnPhase::Finished
                && turn.bytes > 0
                && !state.preview.complete =>
            {
                status.push_str(" · 최종 결과 확인 중");
            }
            None => {}
        }
        if let Some((session, version, fault)) = &state.action_error
            && session == &turn.session
            && *version == turn.version
        {
            status.push_str(&format!(" · 요청 실패 ({})", fault_label(*fault)));
        }
        if self.client.restored() {
            status.push_str(" · 재연결됨 · 조회와 중지만 가능");
            self.forget.set_sensitive(false);
        }
        self.status.set_text(&status);
    }
}

fn fault_label(fault: Fault) -> String {
    match fault {
        Fault::Unavailable => "사용 불가",
        Fault::Storage => "저장 실패",
        Fault::Changed => "상태 변경",
        Fault::Isolation => "격리 실패",
        Fault::Denied => "요청 거부",
        Fault::NotSent => "전송되지 않음",
        other => return format!("오류 ({other:?})"),
    }
    .into()
}
