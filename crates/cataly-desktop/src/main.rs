//! Linux draft: GTK renders the file selected by the user. No OMP transport,
//! grant decisions, project traversal or session storage lives here.
mod apply;
mod link;
mod recovery;
mod review;
mod turns;
mod viewer;

use cataly_protocol::{Fault, MAX_JOBS, Reply, Request};
use futures_util::lock::Mutex;
use gtk::{gio, glib, prelude::*};
use link::{Client, Link, Local};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
};
use viewer::Viewer;

struct Browser {
    link: Client,
    review: Rc<review::Review>,
    sidebar: gtk::Box,
    files: gtk::ListBox,
    root: gtk::Label,
    status: gtk::Label,
    viewer: Viewer,
    cursor: std::cell::Cell<u64>,
    previous: gtk::Button,
    next: gtk::Button,
}

impl Browser {
    fn request(self: &Rc<Self>, request: Request) {
        if self.link.closing() || !self.link.writable() {
            return;
        }
        let opening = matches!(request, Request::Open { .. });
        let recovery = matches!(request, Request::RecoverReview { .. });
        self.sidebar.set_sensitive(false);
        self.previous.set_visible(false);
        self.next.set_visible(false);
        let this = self.clone();
        glib::spawn_future_local(async move {
            let Ok(reply) = this.link.call(request).await else {
                this.status
                    .set_label("파일 호스트 연결 끊김 · 창을 다시 열어 주세요");
                return;
            };
            if !this.link.writable() {
                return;
            }
            this.sidebar.set_sensitive(true);
            match reply {
                Reply::Listing {
                    root,
                    dir,
                    entries,
                    partial,
                } => {
                    this.viewer.clear();
                    if opening {
                        this.review.opened();
                    }
                    this.root.set_label(&root);
                    this.root.set_tooltip_text(Some(&root));
                    while let Some(row) = this.files.first_child() {
                        this.files.remove(&row);
                    }
                    if let Some(parent) = std::path::Path::new(&dir).parent() {
                        this.row("상위 폴더", parent.to_string_lossy().into_owned(), true);
                    }
                    for entry in entries {
                        let path = if dir.is_empty() {
                            entry.name.clone()
                        } else {
                            format!("{dir}/{}", entry.name)
                        };
                        this.row(&entry.name, path, entry.directory);
                    }
                    this.status.set_label(if partial {
                        "일부 항목 제외 · 최대 256개"
                    } else {
                        "파일을 선택하세요"
                    });
                }
                Reply::Preview {
                    path,
                    text,
                    cursor,
                    offset,
                    total,
                } => {
                    this.cursor.set(cursor);
                    let end = offset + text.len() as u64;
                    this.previous.set_visible(offset > 0);
                    this.next.set_visible(end < total);
                    this.viewer.show(&path, &text);
                    if recovery {
                        this.status.set_label("저장된 검토 응답 · 읽기 전용");
                        return;
                    }
                    this.review.selected(&path);
                    if offset > 0 || end < total {
                        this.status.set_label(&format!(
                            "일부 보기 · {}–{} / {} 바이트",
                            offset + 1,
                            end,
                            total
                        ));
                    } else {
                        this.status.set_label("로컬 미리보기 · 읽기 전용");
                    }
                }
                Reply::Error(fault) => {
                    this.viewer.clear();
                    this.status.set_label(match fault {
                        Fault::Busy if recovery => "미결 요청 · 이미 실행됐을 수 있습니다",
                        Fault::NotSent if recovery => "전송하지 않은 검토입니다",
                        Fault::Unsupported if recovery => "검토 원문을 저장하지 않았습니다",
                        Fault::Changed | Fault::Protocol if recovery => {
                            "기록이 손상되었거나 검토와 일치하지 않습니다"
                        }
                        _ if recovery => "검토 결과를 확인할 수 없습니다 · 재전송하지 않습니다",
                        Fault::NotText => "UTF-8 텍스트만 지원합니다",
                        Fault::TooLarge => "한 줄 4 KiB 초과 · 표시 중단",
                        Fault::Changed => "경로 또는 내용이 변경됐습니다",
                        Fault::Unsupported => "지원하지 않는 파일 형식 또는 시스템",
                        _ => "파일 또는 폴더를 열 수 없습니다",
                    });
                }
                _ => this.status.set_label("잘못된 호스트 응답"),
            }
        });
    }

    fn row(self: &Rc<Self>, name: &str, path: String, directory: bool) {
        let button = gtk::Button::new();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.append(&gtk::Image::from_icon_name(if directory {
            "folder-symbolic"
        } else {
            "text-x-generic-symbolic"
        }));
        let label = gtk::Label::new(Some(name));
        label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        row.append(&label);
        button.set_child(Some(&row));
        button.set_tooltip_text(Some(&path));
        button.add_css_class("flat");
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            if let Some(browser) = weak.upgrade() {
                browser.request(if directory {
                    Request::List { dir: path.clone() }
                } else {
                    Request::Preview { path: path.clone() }
                });
            }
        });
        self.files.append(&button);
    }
}

async fn diagnose(
    window: &gtk::ApplicationWindow,
    client: &Client,
    engine: PathBuf,
    cancel: bool,
) -> Result<Reply, ()> {
    let path = engine.clone();
    let (link, reply) = gio::spawn_blocking(move || {
        let mut link = Link::start(Some(&path))?;
        let response = link.call(if cancel {
            Request::PrepareCancel
        } else {
            Request::Check
        })?;
        Ok::<_, std::io::Error>((link, response))
    })
    .await
    .map_err(|_| ())?
    .map_err(|_| ())?;
    let Reply::Confirm { session, phrase } = reply else {
        return Ok(reply);
    };
    if !cancel || !window.is_visible() || client.closing() || !client.writable() {
        return Err(());
    }
    let dialog = gtk::Window::builder()
        .title("취소 진단 · 일회 실행")
        .transient_for(window)
        .modal(true)
        .destroy_with_parent(true)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    dialog.set_child(Some(&content));
    let label = gtk::Label::new(Some(&format!(
        "{engine:?}\n임시 세션 {session}\nsleep 2 실행 후 즉시 abort_bash 요청\n30초 안에 다음 문구를 입력하세요: {phrase}"
    )));
    label.set_wrap(true);
    label.set_max_width_chars(55);
    content.append(&label);
    let entry = gtk::Entry::new();
    entry.set_max_length(64);
    content.append(&entry);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let deny = gtk::Button::with_label("거절");
    let approve = gtk::Button::with_label("이번 한 번 실행");
    actions.append(&deny);
    actions.append(&approve);
    content.append(&actions);
    let (tx, rx) = futures_channel::oneshot::channel();
    let tx = Rc::new(RefCell::new(Some(tx)));
    approve.connect_clicked(glib::clone!(
        #[strong]
        tx,
        move |_| {
            if let Some(sender) = tx.take() {
                let _ = sender.send(entry.text().to_string());
            }
        }
    ));
    deny.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        move |_| dialog.close()
    ));
    dialog.connect_close_request(move |_| {
        tx.take();
        glib::Propagation::Proceed
    });
    dialog.present();
    deny.grab_focus();
    let decision = glib::future_with_timeout(std::time::Duration::from_secs(30), rx).await;
    if dialog.is_visible() {
        dialog.close();
    }
    let Ok(Ok(input)) = decision else {
        return Ok(Reply::Error(Fault::NotSent));
    };
    if !window.is_visible() || client.closing() || !client.writable() {
        return Ok(Reply::Error(Fault::NotSent));
    }
    let mut link = link;
    gio::spawn_blocking(move || link.call(Request::Decide { input }))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

fn recovery_panel() -> (gtk::ScrolledWindow, gtk::TextBuffer) {
    let view = gtk::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .wrap_mode(gtk::WrapMode::WordChar)
        .left_margin(12)
        .right_margin(12)
        .top_margin(12)
        .bottom_margin(12)
        .build();
    view.update_property(&[gtk::accessible::Property::Label("시작 시점 복구 상태")]);
    let scroll = gtk::ScrolledWindow::builder().child(&view).build();
    (scroll, view.buffer())
}

fn show_recovery(panel: &gtk::TextBuffer, reply: std::io::Result<Reply>) {
    match reply {
        Ok(Reply::Recovery(records)) => recovery::show(panel, &records),
        Ok(Reply::Error(Fault::Storage)) => {
            panel.set_text("저장소를 읽을 수 없어 이전 작업 상태를 알 수 없습니다.");
        }
        _ => panel.set_text("복구 기록을 확인할 수 없어 이전 작업 상태를 알 수 없습니다."),
    }
}

fn records_only(records: PathBuf) -> glib::ExitCode {
    let app = gtk::Application::builder()
        .application_id("app.cataly.Desktop.Recovery")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(move |app| {
        if let Some(window) = app.active_window() {
            window.present();
            return;
        }
        let (view, panel) = recovery_panel();
        panel.set_text("시작 시점 복구 상태 확인 중…");
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title("복구 상태 · Cataly Desktop")
            .default_width(800)
            .default_height(560)
            .child(&view)
            .build();
        window.present();
        let records = records.clone();
        glib::spawn_future_local(async move {
            let reply = gio::spawn_blocking(move || Link::recovery(&records))
                .await
                .unwrap_or_else(|_| Err(std::io::ErrorKind::BrokenPipe.into()));
            show_recovery(&panel, reply);
        });
    });
    app.run_with_args(&["cataly-desktop"])
}

fn startup_recovery(
    window: &gtk::ApplicationWindow,
    pages: &gtk::Notebook,
    client: Client,
    no_project: bool,
) {
    // The snapshot may arrive after the user has already started working.
    // Observe input only until that reply; never intercept or redirect it.
    let input = no_project.then(|| {
        let untouched = Rc::new(Cell::new(true));
        let events = gtk::EventControllerLegacy::new();
        events.set_propagation_phase(gtk::PropagationPhase::Capture);
        events.connect_event(glib::clone!(
            #[strong]
            untouched,
            move |_, event| {
                use gtk::gdk::EventType;
                if matches!(
                    event.event_type(),
                    EventType::KeyPress
                        | EventType::ButtonPress
                        | EventType::TouchBegin
                        | EventType::Scroll
                ) {
                    untouched.set(false);
                }
                glib::Propagation::Proceed
            }
        ));
        window.add_controller(events.clone());
        (events, untouched)
    });
    let window = window.downgrade();
    let pages = pages.downgrade();
    glib::spawn_future_local(async move {
        let reply = client.call(Request::Recovery).await;
        let (Some(window), Some(pages)) = (window.upgrade(), pages.upgrade()) else {
            return;
        };
        let untouched = input.is_some_and(|(events, untouched)| {
            window.remove_controller(&events);
            untouched.get()
        });
        let unresolved = match &reply {
            Ok(Reply::Recovery(records)) if records.is_empty() => return,
            Ok(Reply::Recovery(records)) => records.iter().any(|record| record.state.unresolved()),
            _ => false,
        };
        let (view, panel) = recovery_panel();
        show_recovery(&panel, reply);
        let index = pages.append_page(&view, Some(&gtk::Label::new(Some("복구 상태"))));
        if unresolved && untouched && !client.closing() && pages.current_page() == Some(0) {
            pages.set_current_page(Some(index));
        }
    });
}

struct Desktop {
    engine: Option<PathBuf>,
    feed: Option<Rc<turns::Feed>>,
    retain: bool,
    // A pending OpenWindow or two simultaneous close prompts must not both
    // make a decision about which window is the last.
    transition: Mutex<()>,
}

impl Desktop {
    fn start(
        engine: Option<PathBuf>,
        local: Option<&Local>,
    ) -> std::io::Result<(Rc<Self>, Client)> {
        let (client, hints) = Client::project(local)?;
        let feed = hints
            .map(|hints| turns::Feed::new(client.clone(), hints))
            .transpose()
            .map_err(std::io::Error::other)?;
        let desktop = Rc::new(Self {
            engine,
            feed,
            retain: local.is_some_and(|config| config.keep_history),
            transition: Mutex::new(()),
        });
        Ok((desktop, client))
    }

    async fn confirm_close(
        &self,
        window: &gtk::ApplicationWindow,
        browser: &Browser,
        jobs: &turns::Turns,
    ) -> Result<bool, &'static str> {
        let pending = browser.review.pending();
        if !pending && !jobs.active() {
            return Ok(true);
        }
        let last = browser.link.last_window();
        let sessions = if last && self.retain && !pending {
            jobs.background_candidates()
        } else {
            Vec::new()
        };
        let mut detail = String::from("이 창의 미승인 요청은 폐기합니다. ");
        let mut buttons = vec!["돌아가기"];
        if last {
            detail.push_str("전송한 요청을 중지해도 서버에서 이미 처리했을 수 있습니다.");
            buttons.push("중지하고 닫기");
        } else {
            detail.push_str(
                "전송한 요청은 중지하지 않습니다. 다른 창에서 상태를 확인할 수 있습니다.",
            );
            buttons.push("이 창만 닫기");
        }
        if !sessions.is_empty() {
            detail.push_str("\n다음 응답만 기존 기한까지 수신하고 기록할 수 있습니다. 새 요청은 보내지 않습니다.\n");
            detail.push_str(&sessions.join("\n"));
            buttons.push("표시된 응답만 계속 받기");
        }
        let prompt = gtk::AlertDialog::builder()
            .message("진행 중인 검토가 있습니다")
            .detail(&detail)
            .buttons(buttons)
            .cancel_button(0)
            .default_button(0)
            .build();
        match prompt.choose_future(Some(window)).await {
            Ok(1) => Ok(true),
            Ok(2) if !sessions.is_empty() => {
                match browser.link.call(Request::DetachTurns { sessions }).await {
                    Ok(Reply::Detached) => Ok(true),
                    _ => Err("계속 수신 여부를 확인하지 못했습니다. 검토 상태를 확인하세요."),
                }
            }
            _ => Ok(false),
        }
    }

    async fn close(
        &self,
        window: &gtk::ApplicationWindow,
        browser: &Browser,
        jobs: Option<&turns::Turns>,
    ) -> Result<bool, &'static str> {
        let _guard = self.transition.lock().await;
        if let Some(jobs) = jobs
            && !self.confirm_close(window, browser, jobs).await?
        {
            return Ok(false);
        }
        if !browser.link.close_window().await {
            return Err("창의 프로젝트 종료를 확인하지 못했습니다. 창을 유지합니다.");
        }
        window.destroy();
        Ok(true)
    }
}

fn build(app: &gtk::Application, desktop: Rc<Desktop>, link: Client, project: Option<String>) {
    let engine = desktop.engine.as_ref();
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("Cataly Desktop")
        .default_width(980)
        .default_height(620)
        .build();
    let header = gtk::HeaderBar::new();
    window.set_titlebar(Some(&header));
    let new_window = gio::SimpleAction::new("new-window", None);
    new_window.connect_activate(glib::clone!(
        #[weak]
        window,
        #[strong]
        desktop,
        #[strong]
        link,
        move |action, _| {
            if link.closing() || !link.writable() {
                return;
            }
            let Some(app) = window.application() else {
                return;
            };
            action.set_enabled(false);
            let action = action.clone();
            let desktop = desktop.clone();
            let link = link.clone();
            glib::spawn_future_local(async move {
                let _guard = desktop.transition.lock().await;
                match link.open_window().await {
                    Ok(client) => build(&app, desktop.clone(), client, None),
                    Err(fault) if !link.closing() => {
                        let message = match fault {
                            Fault::Capacity | Fault::Busy | Fault::TooLarge => {
                                "다른 창을 닫은 뒤 새 창을 열어 주세요."
                            }
                            _ => "새 창을 열 수 없습니다. 호스트 연결을 확인하세요.",
                        };
                        gtk::AlertDialog::builder()
                            .message(message)
                            .build()
                            .show(Some(&window));
                    }
                    _ => {}
                }
                action.set_enabled(link.writable());
            });
        }
    ));
    window.add_action(&new_window);
    let add = gtk::Button::from_icon_name("window-new-symbolic");
    add.set_tooltip_text(Some("새 창 (Ctrl+N)"));
    add.set_action_name(Some("win.new-window"));
    header.pack_start(&add);
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let status = gtk::Label::new(Some(if engine.is_some() {
        "OMP · 미확인"
    } else {
        "OMP 경로 미지정 · --omp"
    }));
    bar.append(&status);
    for (name, cancel) in [("연결 확인", false), ("취소 진단", true)] {
        let button = gtk::Button::with_label(name);
        button.set_sensitive(engine.is_some());
        button.connect_clicked(glib::clone!(
            #[weak]
            window,
            #[weak]
            bar,
            #[weak]
            status,
            #[strong]
            desktop,
            #[strong]
            link,
            move |_| {
                if link.closing() || !link.writable() {
                    return;
                }
                let Some(engine) = desktop.engine.clone() else {
                    return;
                };
                let link = link.clone();
                bar.set_sensitive(false);
                status.set_label("확인 중…");
                let status = status.clone();
                let bar = bar.clone();
                let window = window.clone();
                glib::spawn_future_local(async move {
                    let result = diagnose(&window, &link, engine, cancel).await;
                    bar.set_sensitive(link.writable());
                    status.set_label(match result {
                        Ok(Reply::Checked) => "OMP 연결 확인 · 세션 종료",
                        Ok(Reply::Cancelled) => "취소 확인 · 세션 종료",
                        Ok(Reply::Error(Fault::Missing)) => "OMP 설치 경로 확인 필요",
                        Ok(Reply::Error(Fault::Isolation)) => "격리 불가 · 실행 차단",
                        Ok(Reply::Error(Fault::NotSent)) => "명령 미전송",
                        Ok(Reply::Incomplete {
                            outcome,
                            storage_failed,
                            cleanup_failed,
                        }) => {
                            use cataly_protocol::CommandOutcome;
                            let evidence = match outcome {
                                CommandOutcome::Cancelled => "명령 취소 확인",
                                CommandOutcome::Succeeded => "취소 전에 명령 완료",
                                CommandOutcome::Failed => "명령 실패",
                                CommandOutcome::Unknown => "명령 결과 불명",
                            };
                            status.set_label(&format!(
                                "{evidence} · 진단 미완료{}{}",
                                if storage_failed {
                                    " · 저장 실패"
                                } else {
                                    ""
                                },
                                if cleanup_failed {
                                    " · 종료 확인 필요"
                                } else {
                                    ""
                                }
                            ));
                            return;
                        }
                        Ok(Reply::Error(Fault::Storage)) => "저장 실패 · 결과 확인 필요",
                        Ok(Reply::Error(Fault::Cleanup)) => "종료 확인 필요",
                        _ => "결과 확인 필요 · 재전송 안 함",
                    });
                });
            }
        ));
        bar.append(&button);
    }
    header.pack_end(&bar);
    let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let open = gtk::Button::with_label("프로젝트 폴더 열기");
    let root = gtk::Label::new(Some("선택한 폴더 없음"));
    root.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    let files = gtk::ListBox::new();
    files.set_selection_mode(gtk::SelectionMode::None);
    let scroll = gtk::ScrolledWindow::builder()
        .child(&files)
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    let status = gtk::Label::new(Some("로컬 파일만 열람합니다"));
    status.set_wrap(true);
    for w in [
        open.upcast_ref::<gtk::Widget>(),
        root.upcast_ref(),
        scroll.upcast_ref(),
        status.upcast_ref(),
    ] {
        sidebar.append(w);
    }
    let recover = gtk::Button::with_label("저장된 검토 열기");
    sidebar.append(&recover);
    let previous = gtk::Button::with_label("이전 구간");
    let next = gtk::Button::with_label("다음 구간");
    for button in [&previous, &next] {
        button.set_visible(false);
        sidebar.append(button);
    }
    let jobs = desktop
        .feed
        .as_deref()
        .map(|feed| turns::Turns::new(link.clone(), feed));
    let browser = Rc::new(Browser {
        review: review::Review::new(link.clone(), jobs.is_some()),
        link,
        sidebar,
        files,
        root,
        status,
        viewer: Viewer::new(),
        cursor: std::cell::Cell::new(0),
        previous,
        next,
    });
    for (button, forward) in [(&browser.previous, false), (&browser.next, true)] {
        button.connect_clicked(glib::clone!(
            #[weak]
            browser,
            move |_| {
                browser.request(Request::Page {
                    cursor: browser.cursor.get(),
                    forward,
                });
            }
        ));
    }
    let pages = gtk::Notebook::new();
    pages.append_page(&browser.viewer.widget, Some(&gtk::Label::new(Some("파일"))));
    pages.append_page(
        &browser.review.widget,
        Some(&gtk::Label::new(Some("변경 검토"))),
    );
    if let Some(jobs) = &jobs {
        pages.append_page(&jobs.widget, Some(&gtk::Label::new(Some("검토 결과"))));
        if browser.link.primary_window() {
            startup_recovery(&window, &pages, browser.link.clone(), project.is_none());
        }
    }
    browser.link.register(glib::clone!(
        #[weak]
        browser,
        #[weak]
        bar,
        #[weak]
        new_window,
        move || {
            new_window.set_enabled(false);
            bar.set_sensitive(false);
            browser.sidebar.set_sensitive(false);
            browser.review.widget.set_sensitive(false);
            browser.status.set_label(if browser.link.restored() {
                "재연결됨 · 검토 결과 조회와 중지만 가능"
            } else {
                "호스트 연결 끊김 · 창을 다시 열어 주세요"
            });
        }
    ));
    window.connect_close_request(glib::clone!(
        #[strong]
        browser,
        move |window| {
            if browser.link.begin_close() {
                window.set_sensitive(false);
                let window = window.clone();
                let desktop = desktop.clone();
                let browser = browser.clone();
                let jobs = jobs.clone();
                glib::spawn_future_local(async move {
                    let result = desktop.close(&window, &browser, jobs.as_deref()).await;
                    if result != Ok(true) {
                        browser.link.cancel_close();
                        window.set_sensitive(true);
                        if let Err(message) = result {
                            gtk::AlertDialog::builder()
                                .message(message)
                                .build()
                                .show(Some(&window));
                        }
                    }
                });
            }
            glib::Propagation::Stop
        }
    ));
    let split = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .start_child(&browser.sidebar)
        .end_child(&pages)
        .position(270)
        .resize_start_child(false)
        .build();
    window.set_child(Some(&split));
    open.connect_clicked(glib::clone!(
        #[weak]
        window,
        #[weak]
        browser,
        move |_| {
            gtk::FileDialog::builder()
                .title("프로젝트 폴더 선택")
                .build()
                .select_folder(Some(&window), gio::Cancellable::NONE, move |result| {
                    if let Ok(file) = result
                        && let Some(path) = file.path()
                        && let Some(path) = path.to_str()
                    {
                        browser.request(Request::Open { path: path.into() });
                    }
                });
        }
    ));
    recover.connect_clicked(glib::clone!(
        #[weak]
        window,
        #[weak]
        browser,
        #[weak]
        pages,
        move |_| {
            gtk::FileDialog::builder()
                .title("검토 영수증 선택 (.review)")
                .build()
                .open(Some(&window), gio::Cancellable::NONE, move |result| {
                    if let Ok(file) = result
                        && let Some(path) = file.path()
                        && let Ok(path) = path.into_os_string().into_string()
                    {
                        pages.set_current_page(Some(0));
                        browser.request(Request::RecoverReview { path });
                    }
                });
        }
    ));
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed(glib::clone!(
        #[strong]
        browser,
        move |_, key, _, state| {
            if pages.current_page() == Some(0)
                && state.contains(gtk::gdk::ModifierType::CONTROL_MASK)
            {
                if key == gtk::gdk::Key::f {
                    browser.viewer.find();
                    return glib::Propagation::Stop;
                }
                if key == gtk::gdk::Key::C && state.contains(gtk::gdk::ModifierType::SHIFT_MASK) {
                    browser.viewer.copy();
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        }
    ));
    window.add_controller(keys);
    window.present();
    if let Some(path) = project {
        browser.request(Request::Open { path });
    }
}

fn main() -> glib::ExitCode {
    let mut args = std::env::args_os().skip(1);
    let argument_count = args.len();
    let mut engine = None;
    let mut project = None;
    let mut local = None;
    let mut keep_history = false;
    let mut jobs = None;
    while let Some(arg) = args.next() {
        if arg == "--records"
            && argument_count == 2
            && let Some(path) = args.next().map(PathBuf::from).filter(|p| p.is_absolute())
        {
            return records_only(path);
        } else if arg == "--omp"
            && engine.is_none()
            && let Some(path) = args.next().map(PathBuf::from).filter(|p| p.is_absolute())
        {
            engine = Some(path);
        } else if arg == "--keep-history" && !keep_history {
            keep_history = true;
        } else if arg == "--jobs" && jobs.is_none() {
            let Some(value) = args
                .next()
                .and_then(|s| s.into_string().ok())
                .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|n| (1..=MAX_JOBS as u32).contains(n))
            else {
                eprintln!("--jobs requires a number in 1..={MAX_JOBS}");
                return glib::ExitCode::FAILURE;
            };
            jobs = Some(value);
        } else if arg == "--local"
            && local.is_none()
            && let Some(guard) = args.next().map(PathBuf::from).filter(|p| p.is_absolute())
            && let Some(port) = args.next().and_then(|s| s.into_string().ok())
            && port != "--records"
            && let Some(model) = args.next().and_then(|s| s.into_string().ok())
            && model != "--records"
            && let Some(records) = args.next().map(PathBuf::from).filter(|p| p.is_absolute())
        {
            local = Some((guard, port, model, records));
        } else if project.is_none()
            && !arg.as_encoded_bytes().starts_with(b"-")
            && let Ok(path) = std::path::absolute(arg)
            && let Ok(path) = path.into_os_string().into_string()
        {
            project = Some(path);
        } else {
            eprintln!(
                "usage: cataly-desktop [--omp /path/to/omp [--local /path/to/sandlock port model /private/records [--jobs 1..={MAX_JOBS}] [--keep-history]]] [folder]\n       cataly-desktop --records /private/records"
            );
            return glib::ExitCode::FAILURE;
        }
    }
    if jobs.is_some() && local.is_none() {
        eprintln!("--jobs requires --local");
        return glib::ExitCode::FAILURE;
    }
    if keep_history && local.is_none() {
        eprintln!("--keep-history requires --local");
        return glib::ExitCode::FAILURE;
    }
    let local = if let Some((guard, port, model, records)) = local {
        let Some(engine) = engine.clone() else {
            eprintln!("--local requires --omp");
            return glib::ExitCode::FAILURE;
        };
        Some(Local {
            guard,
            engine,
            port,
            model,
            records,
            keep_history,
            jobs,
        })
    } else {
        None
    };
    let app = gtk::Application::builder()
        .application_id("app.cataly.Desktop")
        .build();
    app.set_accels_for_action("win.new-window", &["<Control>n"]);
    app.connect_activate(move |app| {
        if let Some(window) = app
            .active_window()
            .or_else(|| app.windows().into_iter().next())
        {
            window.present();
            return;
        }
        match Desktop::start(engine.clone(), local.as_ref()) {
            Ok((desktop, link)) => build(app, desktop, link, project.clone()),
            Err(_) => {
                let window = gtk::ApplicationWindow::builder()
                    .application(app)
                    .title("Cataly Desktop")
                    .child(&gtk::Label::new(Some(if local.is_some() {
                        "호스트를 열지 못해 이전 작업 상태를 알 수 없습니다. cataly-host 실행 파일과 권한을 확인하세요."
                    } else {
                        "cataly-host 실행 파일과 권한을 확인하세요."
                    })))
                    .build();
                window.present();
            }
        }
    });
    app.run_with_args(&["cataly-desktop"])
}
