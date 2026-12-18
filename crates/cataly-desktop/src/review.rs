use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::{glib, prelude::*};

use crate::link::Client;
use cataly_protocol::{MAX_REVIEW_FILES, Reply, Request, ReviewFile};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Baseline,
    Compare,
    Prepare,
    Offer,
    Decide,
}

#[derive(Clone, Copy)]
struct Bundle {
    revision: u64,
    sha256: [u8; 32],
}

pub(super) struct Review {
    pub(super) widget: gtk::Box,
    client: Client,
    local: bool,
    ticket: Cell<u64>,
    pending: Cell<Option<Op>>,
    current: RefCell<Option<String>>,
    paths: RefCell<Vec<String>>,
    baseline: Cell<Option<u64>>,
    revision: Cell<Option<u64>>,
    checks: RefCell<Vec<(u32, gtk::CheckButton)>>,
    bundle: Cell<Option<Bundle>>,
    offer: RefCell<Option<String>>,
    current_label: gtk::Label,
    count: gtk::Label,
    add: gtk::Button,
    clear: gtk::Button,
    path_box: gtk::Box,
    record: gtk::Button,
    compare: gtk::Button,
    file_box: gtk::Box,
    instruction: gtk::Entry,
    prepare: gtk::Button,
    edit: gtk::Button,
    bundle_info: gtk::Label,
    bundle_view: gtk::TextView,
    offer_button: gtk::Button,
    offer_box: gtk::Box,
    offer_info: gtk::Label,
    phrase_label: gtk::Label,
    phrase: gtk::Entry,
    approve: gtk::Button,
    reject: gtk::Button,
    status: gtk::Label,
}

fn label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label
}

fn wrapped(text: &str) -> gtk::Label {
    let label = label(text);
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    label
}

fn row() -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Horizontal, 4)
}

fn clear_children(container: &gtk::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

fn count_text(n: usize) -> String {
    format!("검토 목록 {n}/{MAX_REVIEW_FILES}")
}

fn hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn reason(file: &ReviewFile) -> (bool, String) {
    match (&file.before, &file.after, file.changed) {
        (Err(f), _, _) => (false, format!("기준 읽기 실패({f:?})")),
        (Ok(_), None, _) => (false, "누락: 현재 파일 없음".into()),
        (Ok(_), Some(Err(f)), _) => (false, format!("현재 읽기 실패({f:?})")),
        (Ok(_), Some(Ok(_)), Some(true)) => (true, "변경됨".into()),
        (Ok(_), Some(Ok(_)), Some(false)) => (false, "변경 없음".into()),
        (Ok(_), Some(Ok(_)), None) => (false, "판정 불가: 전체를 읽지 못함".into()),
    }
}

fn forget(client: &Client, request: Request) {
    let client = client.clone();
    glib::spawn_future_local(async move {
        let _ = client.call(request).await;
    });
}

fn cleanup(client: &Client, op: Op, reply: Reply) {
    match reply {
        Reply::TurnOffer { session, .. } => forget(
            client,
            Request::DecideTurn {
                session,
                input: String::new(),
            },
        ),
        Reply::Review { baseline, .. } if op == Op::Baseline => {
            forget(client, Request::ReleaseReview { baseline })
        }
        _ => {}
    }
}

impl Review {
    pub(super) fn new(client: Client, local: bool) -> Rc<Self> {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 4);
        widget.set_margin_top(6);
        widget.set_margin_bottom(6);
        widget.set_margin_start(6);
        widget.set_margin_end(6);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&content)
            .build();

        let current_label = label("선택된 파일 없음");
        current_label.set_hexpand(true);
        current_label.set_ellipsize(gtk::pango::EllipsizeMode::Start);
        current_label.add_css_class("dim-label");
        let add = gtk::Button::with_label("목록에 추가");
        let top = row();
        top.append(&current_label);
        top.append(&add);
        content.append(&top);

        let count = label(&count_text(0));
        count.add_css_class("heading");
        content.append(&count);
        let path_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
        content.append(&path_box);

        let record = gtk::Button::with_label("기준선 기록");
        let compare = gtk::Button::with_label("비교");
        let clear = gtk::Button::with_label("목록 비우기");
        let actions = row();
        actions.append(&record);
        actions.append(&compare);
        actions.append(&clear);
        content.append(&actions);

        let file_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
        content.append(&file_box);

        let instruction = gtk::Entry::new();
        instruction.set_placeholder_text(Some("검토 지시 입력"));
        instruction.set_max_length(4096);
        content.append(&instruction);
        let prepare = gtk::Button::with_label("검토 자료 준비");
        prepare.set_halign(gtk::Align::Start);
        let edit = gtk::Button::with_label("수정안 요청 준비");
        edit.set_tooltip_text(Some("검토 목록에 추가한 파일의 전체 내용으로 수정안을 만듭니다. 원본 반영은 별도 승인합니다."));
        edit.set_visible(local);
        let requests = row();
        requests.append(&prepare);
        requests.append(&edit);
        content.append(&requests);

        let bundle_info = wrapped("");
        bundle_info.set_selectable(true);
        bundle_info.add_css_class("monospace");
        content.append(&bundle_info);
        let bundle_view = gtk::TextView::new();
        bundle_view.set_editable(false);
        bundle_view.set_cursor_visible(false);
        bundle_view.set_monospace(true);
        bundle_view.set_wrap_mode(gtk::WrapMode::Char);
        let bundle_scroller = gtk::ScrolledWindow::builder()
            .min_content_height(120)
            .child(&bundle_view)
            .build();
        content.append(&bundle_scroller);

        let offer_button = gtk::Button::with_label("로컬 모델 전송 검토");
        offer_button.set_halign(gtk::Align::Start);
        let offer_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        offer_box.set_visible(false);
        let warning = wrapped(
            "승인하면 위 검토 자료 전체가 아래 대상에게 한 번 전달됩니다. \
             외부 중계와 과금이 없는 로컬 서버인지 확인하세요.",
        );
        warning.add_css_class("warning");
        let offer_info = wrapped("");
        offer_info.set_selectable(true);
        offer_info.add_css_class("monospace");
        let phrase_label = wrapped("");
        phrase_label.add_css_class("heading");
        let phrase = gtk::Entry::new();
        phrase.set_max_length(64);
        phrase.set_placeholder_text(Some("위 확인 문구를 직접 입력"));
        let approve = gtk::Button::with_label("승인");
        approve.add_css_class("destructive-action");
        let reject = gtk::Button::with_label("거부");
        let decision = row();
        decision.append(&approve);
        decision.append(&reject);
        offer_box.append(&warning);
        offer_box.append(&offer_info);
        offer_box.append(&phrase_label);
        offer_box.append(&phrase);
        offer_box.append(&decision);
        if local {
            content.append(&offer_button);
            content.append(&offer_box);
        } else {
            let note = wrapped("파일 전용 모드 · 모델에 전송하지 않습니다.");
            note.add_css_class("dim-label");
            content.append(&note);
        }

        let status = wrapped("");
        status.set_selectable(true);
        widget.append(&scroller);
        widget.append(&status);

        let this = Rc::new(Self {
            widget,
            client,
            local,
            ticket: Cell::new(0),
            pending: Cell::new(None),
            current: RefCell::new(None),
            paths: RefCell::new(Vec::new()),
            baseline: Cell::new(None),
            revision: Cell::new(None),
            checks: RefCell::new(Vec::new()),
            bundle: Cell::new(None),
            offer: RefCell::new(None),
            current_label,
            count,
            add,
            clear,
            path_box,
            record,
            compare,
            file_box,
            instruction,
            prepare,
            edit,
            bundle_info,
            bundle_view,
            offer_button,
            offer_box,
            offer_info,
            phrase_label,
            phrase,
            approve,
            reject,
            status,
        });

        this.on(&this.add, |t| t.add());
        this.on(&this.clear, |t| {
            t.paths.borrow_mut().clear();
            t.paths_changed();
        });
        this.on(&this.record, |t| t.record());
        this.on(&this.compare, |t| t.compare());
        this.on(&this.prepare, |t| t.prepare());
        this.on(&this.edit, |t| t.prepare_edit());
        this.on(&this.offer_button, |t| t.offer());
        this.on(&this.approve, |t| t.decide());
        this.on(&this.reject, |t| {
            if t.discard_offer() {
                t.set_status("거부했습니다.");
            }
            t.sync();
        });
        let weak = Rc::downgrade(&this);
        this.instruction.connect_changed(move |_| {
            if let Some(t) = weak.upgrade() {
                if t.invalidate_bundle() {
                    t.set_status("지시가 바뀌어 검토 자료가 무효화되었습니다.");
                }
                t.sync();
            }
        });
        let weak = Rc::downgrade(&this);
        this.phrase.connect_changed(move |_| {
            if let Some(t) = weak.upgrade() {
                t.sync();
            }
        });
        this.sync();
        this
    }

    pub(super) fn opened(&self) {
        self.bump();
        self.pending.set(None);
        self.reset_compare();
        self.release_baseline();
        self.paths.borrow_mut().clear();
        clear_children(&self.path_box);
        self.count.set_text(&count_text(0));
        *self.current.borrow_mut() = None;
        self.current_label.set_text("선택된 파일 없음");
        self.current_label.set_tooltip_text(None);
        self.instruction.set_text("");
        self.set_status("");
        self.sync();
    }

    pub(super) fn selected(&self, path: &str) {
        *self.current.borrow_mut() = Some(path.to_owned());
        self.current_label.set_text(path);
        self.current_label.set_tooltip_text(Some(path));
        let cancelled = self.cancel_pending(&[Op::Offer]);
        if self.discard_offer() || cancelled {
            self.set_status("다른 파일로 이동하여 승인 요청을 취소했습니다.");
        }
        self.sync();
    }

    fn on(self: &Rc<Self>, button: &gtk::Button, action: fn(&Rc<Self>)) {
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            if let Some(t) = weak.upgrade() {
                action(&t);
            }
        });
    }

    fn set_status(&self, text: &str) {
        self.status.set_text(text);
    }

    fn unexpected(&self) {
        self.set_status("예상치 못한 응답입니다.");
    }

    fn bump(&self) -> u64 {
        let ticket = self.ticket.get().wrapping_add(1);
        self.ticket.set(ticket);
        ticket
    }

    fn send(
        self: &Rc<Self>,
        op: Op,
        request: Request,
        done: impl FnOnce(&Rc<Self>, Reply) + 'static,
    ) {
        let ticket = self.bump();
        self.pending.set(Some(op));
        self.set_status("요청 중…");
        self.sync();
        let client = self.client.clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = client.call(request).await;
            let Some(this) = weak.upgrade().filter(|t| t.ticket.get() == ticket) else {
                if let Ok(reply) = result {
                    cleanup(&client, op, reply);
                }
                return;
            };
            this.pending.set(None);
            match result {
                Ok(Reply::Error(fault)) => this.set_status(&format!("실패: {fault:?}")),
                Ok(reply) => done(&this, reply),
                Err(error) => this.set_status(&format!("연결 오류: {error}")),
            }
            this.sync();
        });
    }

    fn cancel_pending(&self, ops: &[Op]) -> bool {
        if self.pending.get().is_some_and(|p| ops.contains(&p)) {
            self.bump();
            self.pending.set(None);
            true
        } else {
            false
        }
    }

    fn discard_offer(&self) -> bool {
        let session = self.offer.borrow_mut().take();
        self.offer_box.set_visible(false);
        self.phrase.set_text("");
        match session {
            Some(session) => {
                forget(
                    &self.client,
                    Request::DecideTurn {
                        session,
                        input: String::new(),
                    },
                );
                true
            }
            None => false,
        }
    }

    fn invalidate_bundle(&self) -> bool {
        let cancelled = self.cancel_pending(&[Op::Prepare, Op::Offer]);
        let discarded = self.discard_offer();
        let dropped = self.bundle.take().is_some();
        self.bundle_info.set_text("");
        self.bundle_view.buffer().set_text("");
        cancelled || discarded || dropped
    }

    fn reset_compare(&self) {
        self.invalidate_bundle();
        self.revision.set(None);
        self.checks.borrow_mut().clear();
        clear_children(&self.file_box);
    }

    fn release_baseline(&self) {
        if let Some(baseline) = self.baseline.take() {
            forget(&self.client, Request::ReleaseReview { baseline });
        }
    }

    fn paths_changed(self: &Rc<Self>) {
        self.reset_compare();
        self.release_baseline();
        self.rebuild_paths();
        self.set_status("");
        self.sync();
    }

    fn rebuild_paths(self: &Rc<Self>) {
        clear_children(&self.path_box);
        let paths = self.paths.borrow();
        self.count.set_text(&count_text(paths.len()));
        for path in paths.iter().cloned() {
            let item = row();
            let name = label(&path);
            name.set_hexpand(true);
            name.set_ellipsize(gtk::pango::EllipsizeMode::Start);
            name.set_tooltip_text(Some(&path));
            let remove = gtk::Button::with_label("제거");
            remove.add_css_class("flat");
            let weak = Rc::downgrade(self);
            remove.connect_clicked(move |_| {
                if let Some(t) = weak.upgrade() {
                    t.paths.borrow_mut().retain(|p| *p != path);
                    t.paths_changed();
                }
            });
            item.append(&name);
            item.append(&remove);
            self.path_box.append(&item);
        }
    }

    fn add(self: &Rc<Self>) {
        let Some(path) = self.current.borrow().clone() else {
            return;
        };
        {
            let mut paths = self.paths.borrow_mut();
            if paths.len() >= MAX_REVIEW_FILES || paths.contains(&path) {
                return;
            }
            paths.push(path);
        }
        self.paths_changed();
    }

    fn record(self: &Rc<Self>) {
        let paths = self.paths.borrow().clone();
        if paths.is_empty() {
            return;
        }
        self.reset_compare();
        self.release_baseline();
        self.send(
            Op::Baseline,
            Request::Baseline { paths },
            |this, reply| match reply {
                Reply::Review {
                    baseline, files, ..
                } => {
                    this.baseline.set(Some(baseline));
                    this.render(&files, false);
                    this.set_status("기준선을 기록했습니다. 외부에서 편집한 뒤 비교하세요.");
                }
                _ => this.unexpected(),
            },
        );
    }

    fn compare(self: &Rc<Self>) {
        let Some(baseline) = self.baseline.get() else {
            return;
        };
        self.reset_compare();
        self.send(
            Op::Compare,
            Request::Compare { baseline },
            move |this, reply| match reply {
                Reply::Review {
                    baseline: b,
                    revision,
                    files,
                } if b == baseline => {
                    this.revision.set(Some(revision));
                    this.render(&files, true);
                    let changed = files.iter().filter(|f| f.changed == Some(true)).count();
                    this.set_status(&format!(
                        "비교 완료: 변경 {changed}개. 포함할 항목을 직접 고르세요."
                    ));
                }
                _ => this.unexpected(),
            },
        );
    }

    fn render(self: &Rc<Self>, files: &[ReviewFile], compared: bool) {
        clear_children(&self.file_box);
        let mut checks = Vec::new();
        if files.is_empty() {
            self.file_box.append(&label("결과 없음"));
        }
        for (index, file) in files.iter().enumerate() {
            let (selectable, text) = if compared {
                reason(file)
            } else {
                match &file.before {
                    Ok(_) => (false, "기준 기록됨".into()),
                    Err(f) => (false, format!("기준 읽기 실패({f:?})")),
                }
            };
            let item = row();
            if selectable {
                let check = gtk::CheckButton::new();
                let weak = Rc::downgrade(self);
                check.connect_toggled(move |_| {
                    if let Some(t) = weak.upgrade() {
                        if t.invalidate_bundle() {
                            t.set_status("선택이 바뀌어 검토 자료가 무효화되었습니다.");
                        }
                        t.sync();
                    }
                });
                item.append(&check);
                checks.push((index as u32, check));
            }
            let full = format!("{} — {text}", file.path);
            let name = label(&full);
            name.set_hexpand(true);
            name.set_ellipsize(gtk::pango::EllipsizeMode::Start);
            name.set_tooltip_text(Some(&full));
            if !selectable {
                name.add_css_class("dim-label");
            }
            item.append(&name);
            self.file_box.append(&item);
        }
        *self.checks.borrow_mut() = checks;
    }

    fn prepare_edit(self: &Rc<Self>) {
        self.reset_compare();
        self.release_baseline();
        let paths = self.paths.borrow().clone();
        let instruction = self.instruction.text().to_string();
        self.prepare_bundle(Request::PrepareEdit { paths, instruction }, true);
    }

    fn prepare(self: &Rc<Self>) {
        let Some(revision) = self.revision.get() else {
            return;
        };
        let indices: Vec<u32> = self
            .checks
            .borrow()
            .iter()
            .filter(|(_, check)| check.is_active())
            .map(|(index, _)| *index)
            .collect();
        let instruction = self.instruction.text().to_string();
        if indices.is_empty() || instruction.trim().is_empty() {
            return;
        }
        self.invalidate_bundle();
        let request = Request::PrepareReview {
            revision,
            indices,
            instruction,
        };
        self.prepare_bundle(request, false);
    }

    fn prepare_bundle(self: &Rc<Self>, request: Request, editing: bool) {
        self.send(Op::Prepare, request, move |this, reply| match reply {
            Reply::ReviewBundle {
                revision: r,
                bytes,
                sha256,
                text,
            } => {
                if editing {
                    this.baseline.set(Some(r));
                }
                this.bundle.set(Some(Bundle {
                    revision: r,
                    sha256,
                }));
                this.bundle_info.set_text(&format!(
                    "리비전 {r} · {bytes}바이트 · SHA-256 {}",
                    hex(&sha256)
                ));
                this.bundle_view.buffer().set_text(&text);
                this.set_status(if editing {
                    "목록의 파일 전체가 포함됩니다. 수정안 생성 후 별도 승인해야 원본이 바뀝니다."
                } else {
                    "준비한 검토 자료의 원문을 확인하세요."
                });
            }
            _ => this.unexpected(),
        });
    }

    fn offer(self: &Rc<Self>) {
        if !self.local {
            return;
        }
        let Some(bundle) = self.bundle.get() else {
            return;
        };
        self.discard_offer();
        let request = Request::OfferTurn {
            revision: bundle.revision,
            sha256: bundle.sha256,
        };
        self.send(Op::Offer, request, move |this, reply| match reply {
            Reply::TurnOffer {
                session,
                phrase,
                destination,
                revision,
                sha256,
            } => {
                if revision != bundle.revision || sha256 != bundle.sha256 {
                    forget(
                        &this.client,
                        Request::DecideTurn {
                            session,
                            input: String::new(),
                        },
                    );
                    this.set_status("호스트 응답이 검토 자료와 일치하지 않아 거부했습니다.");
                    return;
                }
                let issued = glib::DateTime::now_local()
                    .and_then(|t| t.format("%H:%M:%S"))
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                this.offer_info.set_text(&format!(
                    "대상: {destination}\n세션: {session}\n리비전 {revision} · SHA-256 {}\n\
                     발급 {issued} · 30초 안에 확인 문구를 입력하고 승인하세요.",
                    hex(&sha256)
                ));
                this.phrase_label.set_text(&format!("확인 문구: {phrase}"));
                this.phrase.set_text("");
                *this.offer.borrow_mut() = Some(session);
                this.offer_box.set_visible(true);
                this.set_status("승인 대기: 문구를 직접 입력하고 승인을 누르거나 거부하세요.");
            }
            _ => this.unexpected(),
        });
    }

    fn decide(self: &Rc<Self>) {
        let input = self.phrase.text().to_string();
        if input.is_empty() {
            return;
        }
        let session = self.offer.borrow_mut().take();
        let Some(session) = session else {
            return;
        };
        self.offer_box.set_visible(false);
        self.phrase.set_text("");
        self.send(
            Op::Decide,
            Request::DecideTurn { session, input },
            |this, reply| match reply {
                Reply::Turn(_) => {
                    this.bundle.set(None);
                    this.baseline.set(None);
                    this.revision.set(None);
                    this.set_status("검토 요청 접수 · 검토 결과 탭에서 상태를 확인하세요.");
                }
                _ => this.unexpected(),
            },
        );
    }

    pub(super) fn pending(&self) -> bool {
        self.pending.get().is_some() || self.offer.borrow().is_some()
    }

    fn sync(&self) {
        let busy = self.pending.get().is_some();
        let (count, addable) = {
            let paths = self.paths.borrow();
            let current = self.current.borrow();
            let fresh = current.as_ref().is_some_and(|c| !paths.contains(c));
            (paths.len(), fresh && paths.len() < MAX_REVIEW_FILES)
        };
        let any_checked = self.checks.borrow().iter().any(|(_, c)| c.is_active());
        let offered = self.offer.borrow().is_some();
        let usable = self.bundle.get().is_some();

        self.add.set_sensitive(!busy && addable);
        self.path_box.set_sensitive(!busy);
        self.clear.set_sensitive(!busy && count > 0);
        self.record.set_sensitive(!busy && count > 0);
        self.compare
            .set_sensitive(!busy && self.baseline.get().is_some());
        self.file_box.set_sensitive(!busy);
        self.instruction.set_sensitive(!busy);
        self.edit.set_sensitive(
            self.local && !busy && count > 0 && !self.instruction.text().trim().is_empty(),
        );
        self.prepare.set_sensitive(
            !busy
                && self.revision.get().is_some()
                && any_checked
                && !self.instruction.text().trim().is_empty(),
        );
        self.offer_button
            .set_sensitive(self.local && !busy && !offered && usable);
        self.phrase.set_sensitive(!busy && offered);
        self.approve
            .set_sensitive(!busy && offered && !self.phrase.text().is_empty());
        self.reject.set_sensitive(!busy && offered);
    }
}
