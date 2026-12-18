use cataly_protocol::{RecordKind, RecordState, RecoveryRecord};
use gtk::prelude::*;

fn kind_label(k: RecordKind) -> &'static str {
    match k {
        RecordKind::Review => "검토",
        RecordKind::Apply => "적용",
        RecordKind::Check => "점검",
    }
}

use std::fmt::Write;

pub(super) fn show(panel: &gtk::TextBuffer, records: &[RecoveryRecord]) {
    let mut out = String::from("앱 시작 시점 · 읽기 전용 · 자동 재실행 없음\n");
    let count = records.iter().filter(|r| r.state.unresolved()).count();
    let _ = writeln!(out, "확인 필요: {count}건 / 전체 {}건\n", records.len());
    if records.is_empty() {
        out.push_str("기록 없음 · 작업이 실행되지 않았다는 증거는 아닙니다.\n");
    }
    for r in records {
        use RecordState::*;
        let _ = write!(out, "{} · {} · ", r.session, kind_label(r.kind));
        match r.state {
            Pending => out.push_str("미결 · 실행 여부 확인 필요"),
            Busy => out.push_str("조회 시 잠금 상태 · 결과 미확인"),
            Unknown => out.push_str("결과 불명 · 이미 실행됐을 수 있음"),
            StorageFailed => out.push_str("저장 실패"),
            CleanupFailed => out.push_str("정리 실패"),
            Confirmed => out.push_str("응답 확인"),
            ConfirmedStorageFailed => out.push_str("응답 확인 · 원문 저장 실패"),
            NotSent => out.push_str("전송 안 됨"),
            Rejected => out.push_str("거부됨"),
            Failed => out.push_str("적용 실패 · 일부 파일은 변경됐을 수 있음"),
            Applied => out.push_str("적용됨"),
            Exited(code) => {
                let _ = write!(out, "종료 코드 {code}");
            }
        }
        if r.archived {
            out.push_str(" · 보관 기록 있음 (원문 미검사)");
        } else if r.kind == RecordKind::Review && r.state != ConfirmedStorageFailed {
            out.push_str(" · 원문 보관 미확인");
        }
        out.push('\n');
    }
    panel.set_text(&out);
}
