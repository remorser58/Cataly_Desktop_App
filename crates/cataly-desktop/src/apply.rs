use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

use cataly_protocol::{ApplyStatus, Reply, Request};
use futures_channel::oneshot;
use gtk::{glib, prelude::*};

fn send<T>(slot: &RefCell<Option<oneshot::Sender<T>>>, value: T) {
    if let Some(sender) = slot.borrow_mut().take() {
        let _ = sender.send(value);
    }
}

fn text_view(text: &str) -> gtk::TextView {
    let view = gtk::TextView::builder()
        .editable(false)
        .monospace(true)
        .build();
    view.buffer().set_text(text);
    view
}

pub(super) fn show(parent: &gtk::Window, client: crate::link::Client, session: String) {
    let window = gtk::Window::builder()
        .title("변경 적용")
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .default_width(860)
        .default_height(660)
        .build();
    let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
    body.set_margin_top(12);
    body.set_margin_bottom(12);
    body.set_margin_start(12);
    body.set_margin_end(12);
    let root_label = gtk::Label::builder()
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .xalign(0.0)
        .selectable(true)
        .wrap(true)
        .build();
    let status = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .label("변경 내역을 읽는 중…")
        .build();
    let files = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let details = gtk::ScrolledWindow::builder()
        .max_content_height(144)
        .propagate_natural_height(true)
        .child(&files)
        .build();
    let diff = text_view("");
    let preview = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&diff)
        .build();
    let offer = gtk::Button::builder()
        .label("선택한 파일 확인")
        .sensitive(false)
        .build();
    let prompt = gtk::Label::builder()
        .xalign(0.0)
        .selectable(true)
        .wrap(true)
        .build();
    prompt.set_visible(false);
    let controls = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let entry = gtk::Entry::builder()
        .max_length(64)
        .placeholder_text("확인 문구")
        .activates_default(false)
        .hexpand(true)
        .build();
    let apply = gtk::Button::builder()
        .label("적용")
        .sensitive(false)
        .build();
    let reject = gtk::Button::with_label("거부");
    controls.append(&entry);
    controls.append(&apply);
    controls.append(&reject);
    controls.set_visible(false);
    body.append(&root_label);
    body.append(&status);
    body.append(&details);
    body.append(&preview);
    body.append(&offer);
    body.append(&prompt);
    body.append(&controls);
    let close = gtk::Button::with_label("닫기");
    close.set_halign(gtk::Align::End);
    close.connect_clicked(glib::clone!(
        #[weak]
        window,
        move |_| window.close()
    ));
    body.append(&close);
    window.set_child(Some(&body));

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed(|_, key, _, _| {
        use gtk::gdk::Key;
        if matches!(key, Key::Return | Key::KP_Enter | Key::ISO_Enter) {
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    window.add_controller(keys);

    let (select_tx, select_rx) = oneshot::channel();
    let (decide_tx, decide_rx) = oneshot::channel();
    let selection = Rc::new(RefCell::new(Some(select_tx)));
    let decision = Rc::new(RefCell::new(Some(decide_tx)));
    let closed = Rc::new(Cell::new(false));
    let cancel = {
        let (closed, selection, decision) = (closed.clone(), selection.clone(), decision.clone());
        move || {
            closed.set(true);
            drop(selection.borrow_mut().take());
            send(&decision, String::new());
        }
    };
    let cancel_close = cancel.clone();
    window.connect_close_request(move |_| {
        cancel_close();
        glib::Propagation::Proceed
    });
    let cancel_hide = cancel.clone();
    window.connect_hide(move |_| cancel_hide());
    window.connect_destroy(move |_| cancel());
    window.present();

    glib::spawn_future_local(async move {
        if client.restored() {
            status.set_text("재연결 후에는 원본에 적용할 수 없습니다.");
            return;
        }
        let reply = client
            .call(Request::ReadEdits {
                session: session.clone(),
            })
            .await;
        if closed.get() {
            return;
        }
        let Ok(Reply::EditPreview {
            session: preview_session,
            root,
            paths,
            sha256,
            text,
            ..
        }) = reply
        else {
            status.set_text("변경 내역을 읽지 못했습니다.");
            return;
        };
        if preview_session != session {
            status.set_text("미리보기 세션이 일치하지 않습니다.");
            return;
        }
        root_label.set_text(&format!("작업 경로  {root:?} · 세션 {session}"));
        diff.buffer().set_text(&text);
        if paths.is_empty() {
            status.set_text("적용할 변경이 없습니다.");
            return;
        }
        status.set_text(
            "적용할 파일을 선택하세요. 탭·CR·제어 문자와 역슬래시는 이스케이프하여 표시합니다.",
        );
        let checks: Vec<_> = paths
            .iter()
            .map(|path| {
                let check = gtk::CheckButton::with_label(&format!("{path:?}"));
                files.append(&check);
                check
            })
            .collect();
        offer.set_sensitive(true);
        offer.connect_clicked(move |button| {
            let indices: Vec<u32> = checks
                .iter()
                .enumerate()
                .filter(|(_, check)| check.is_active())
                .filter_map(|(index, _)| u32::try_from(index).ok())
                .collect();
            if !indices.is_empty() {
                files.set_sensitive(false);
                button.set_visible(false);
                send(&selection, indices);
            }
        });
        let Ok(indices) = select_rx.await else { return };
        if closed.get() {
            return;
        }
        if client.restored() {
            status.set_text("재연결 후에는 원본에 적용할 수 없습니다.");
            return;
        }
        status.set_text("적용 확인을 요청하는 중…");
        let deadline = Instant::now() + Duration::from_secs(30);
        let reply = client
            .call(Request::OfferApply {
                session: session.clone(),
                sha256,
                indices: indices.clone(),
            })
            .await;
        let Ok(Reply::ApplyOffer {
            session: offered_session,
            phrase,
            indices: offered,
            sha256: digest,
        }) = reply
        else {
            if !closed.get() {
                use cataly_protocol::Fault;
                status.set_text(match reply {
                    Ok(Reply::Error(Fault::Changed)) => {
                        "원본이 변경되었습니다. 수정안을 새로 만들어 주세요."
                    }
                    Ok(Reply::Error(Fault::Denied)) => {
                        "파일 소유자·쓰기 권한·링크 수와 상위 폴더의 공유 쓰기 권한을 확인하세요."
                    }
                    Ok(Reply::Error(Fault::Busy)) => "다른 작업이 파일을 사용하고 있습니다.",
                    Ok(Reply::Error(Fault::Storage)) => {
                        "영수증 저장소를 확인하세요. 원본은 변경하지 않았습니다."
                    }
                    _ => "적용할 수 없습니다. 원본은 변경하지 않았습니다.",
                });
            }
            return;
        };
        let valid = offered_session == session
            && offered == indices
            && digest == sha256
            && !phrase.is_empty();
        let mut input = String::new();
        if valid && !closed.get() && Instant::now() < deadline {
            let targets = indices
                .iter()
                .map(|&i| format!("{:?}", paths[i as usize]))
                .collect::<Vec<_>>()
                .join("\n");
            details.set_child(Some(&text_view(&targets)));
            prompt.set_text(&format!("확인 문구  {phrase}"));
            prompt.set_visible(true);
            controls.set_visible(true);
            let weak_apply = apply.downgrade();
            let expected = phrase.clone();
            entry.connect_changed(move |entry| {
                if let Some(button) = weak_apply.upgrade() {
                    button.set_sensitive(entry.text().as_str() == expected.as_str());
                }
            });
            let weak_entry = entry.downgrade();
            let accept = decision.clone();
            apply.connect_clicked(move |_| {
                if let Some(entry) = weak_entry.upgrade() {
                    let text = entry.text();
                    if Instant::now() < deadline && text.as_str() == phrase.as_str() {
                        send(&accept, text.to_string());
                    }
                }
            });
            let deny = decision.clone();
            reject.connect_clicked(move |_| send(&deny, String::new()));
            let weak_status = status.downgrade();
            let tick = move || {
                if decision.borrow().is_none() {
                    return glib::ControlFlow::Break;
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    send(&decision, String::new());
                    return glib::ControlFlow::Break;
                }
                if let Some(status) = weak_status.upgrade() {
                    let seconds = left.as_millis().div_ceil(1000);
                    status.set_text(&format!(
                        "남은 시간 {seconds}초 · 일부 파일만 적용될 수 있습니다."
                    ));
                }
                glib::ControlFlow::Continue
            };
            let _ = tick();
            glib::timeout_add_local(Duration::from_secs(1), tick);
            input = decide_rx.await.unwrap_or_default();
        }
        if closed.get() || Instant::now() >= deadline || client.restored() {
            input.clear();
        }
        controls.set_visible(false);
        prompt.set_visible(false);
        status.set_text(if input.is_empty() {
            "거부 처리 중…"
        } else {
            "적용 결과를 기다리는 중…"
        });
        let denied = input.is_empty();
        let reply = client
            .call(Request::DecideApply {
                session: session.clone(),
                input,
            })
            .await;
        if closed.get() {
            return;
        }
        match reply {
            Ok(Reply::ApplyReport {
                session: reported,
                files,
                storage_failed,
            }) if reported == session => {
                let lines = files
                    .into_iter()
                    .map(|file| {
                        let result = match file.status {
                            ApplyStatus::Applied => "적용됨".into(),
                            ApplyStatus::Failed(fault) => format!("미적용 · {fault:?}"),
                            ApplyStatus::NotApplied => "미적용".into(),
                            ApplyStatus::Uncertain { ref backup } if backup.is_empty() => {
                                "결과 불확실 · 원본 확인 필요".into()
                            }
                            ApplyStatus::Uncertain { backup } => {
                                format!("결과 불확실 · 백업 {backup:?}")
                            }
                        };
                        format!("{:?}  {result}", file.path)
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                details.set_child(Some(&text_view(&lines)));
                status.set_text(if storage_failed {
                    "파일별 결과 · 저장 실패"
                } else {
                    "파일별 결과"
                });
            }
            Ok(Reply::Error(_)) if denied => status.set_text("거부됨 · 원본 유지"),
            Ok(Reply::Error(cataly_protocol::Fault::Changed)) => {
                status.set_text("원본이 변경되어 적용하지 않았습니다.")
            }
            Ok(Reply::Error(fault)) => status.set_text(&format!(
                "적용 확인 필요 · {fault:?} · 다시 보내지 않습니다"
            )),
            Ok(_) => status.set_text("결과 알 수 없음 · 응답 불일치"),
            Err(_) => status.set_text("결과 알 수 없음 · 연결 오류"),
        }
    });
}
