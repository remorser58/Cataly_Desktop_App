//! One OMP owner and one bounded handoff per live conversation. Every message
//! still requires a fresh approval naming the latest confirmed turn.
use super::{Failure, Fault, Job, Offer, Reply, Target, session_id, storage};
use crate::probe::local::dialogue::Input;
use std::{
    fs::File,
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::sync::{Notify, mpsc};

pub(super) enum Start {
    Chat {
        previous: Option<String>,
        message: String,
    },
    Context(super::action::Prepared),
    Saved(String),
    Draft {
        count: u32,
        message: String,
    },
    Resume(Box<super::native::Resume>),
}

pub(super) struct Prompt {
    pub conversation: String,
    pub previous: Option<String>,
    pub text: String,
    pub digest: [u8; 32],
    pub origin: Option<super::action::Origin>,
    pub draft: u32,
    pub resume: Option<(Box<super::super::history::Continuation>, super::Lease)>,
}

pub(super) fn plain(message: &str) -> bool {
    !message.trim().is_empty()
        && !message.contains('\0')
        && message.len() <= 4096
        && !message.trim_start().starts_with(['/', '!'])
}

struct Owner {
    id: String,
    window: u64,
    current: Arc<Mutex<Arc<Job>>>,
    queue: mpsc::Sender<Input>,
    stop: Arc<Notify>,
    worker: super::Task<Result<(), Failure>>,
    closing: bool,
}

impl Owner {
    fn close(&mut self) {
        self.closing = true;
        self.stop.notify_one();
    }

    fn cleanup_failed(self) -> bool {
        matches!(self.worker.join(), Err(_) | Ok(Err(Failure::Cleanup)))
            || match self.current.lock() {
                Ok(job) => job.lock().storage_failed,
                Err(_) => true,
            }
    }
}

// Publish a terminal unknown even if the task exits before its first poll.
// Never fabricate confirmation or repeat a turn whose receipt is pending.
struct Exit(Arc<Mutex<Arc<Job>>>);

impl Drop for Exit {
    fn drop(&mut self) {
        let job = self.0.lock().unwrap_or_else(|e| e.into_inner());
        job.owner_lost();
    }
}

#[derive(Default)]
pub(super) struct Chats {
    owners: Vec<Owner>,
    cleanup_failed: bool,
}

impl Chats {
    pub fn reap(&mut self) {
        let mut i = 0;
        while i < self.owners.len() {
            if self.owners[i].worker.is_finished() {
                self.cleanup_failed |= self.owners.swap_remove(i).cleanup_failed();
            } else {
                i += 1;
            }
        }
    }
    pub fn len(&self) -> usize {
        self.owners.len()
    }
    pub fn healthy(&self) -> bool {
        !self.cleanup_failed
    }
    pub fn stop(&mut self, window: Option<u64>) {
        for owner in &mut self.owners {
            if window.is_none_or(|id| owner.window == id) {
                owner.close();
            }
        }
    }
    pub fn shutdown(mut self) -> bool {
        self.stop(None);
        for owner in self.owners {
            self.cleanup_failed |= owner.cleanup_failed();
        }
        self.cleanup_failed
    }
    pub fn end(&mut self, window: u64, conversation: String) -> Result<Reply, Fault> {
        let owner = self
            .owners
            .iter_mut()
            .find(|o| o.id == conversation && o.window == window)
            .ok_or(Fault::UnknownSession)?;
        owner.close();
        Ok(Reply::ChatClosed { conversation })
    }
    fn owner(&self, window: u64, previous: &str) -> Result<&Owner, Fault> {
        for owner in &self.owners {
            if owner.window != window || owner.closing {
                continue;
            }
            let job = owner.current.lock().map_err(|_| Fault::Cleanup)?;
            if job.session != previous {
                continue;
            }
            job.policy.verify()?;
            let state = job.lock();
            // An earlier queue check could miss closure while waiting for publication.
            if owner.queue.is_closed() {
                continue;
            }
            if !state.turn.success() || state.storage_failed {
                return Err(Fault::Busy);
            }
            return Ok(owner);
        }
        Err(Fault::UnknownSession)
    }
    pub fn validate(&self, window: u64, prompt: &Prompt) -> Result<(), Fault> {
        if let Some(last) = &prompt.previous
            && self.owner(window, last)?.id != prompt.conversation
        {
            return Err(Fault::Changed);
        }
        Ok(())
    }
    pub fn offer(
        &self,
        target: &Target,
        window: u64,
        start: Start,
    ) -> Result<(Offer, Reply), Fault> {
        let saved = matches!(start, Start::Saved(_) | Start::Resume(_));
        let draft = match &start {
            Start::Draft { count, .. } => *count,
            _ => 0,
        };
        let mut resume = None;
        let mut preview_digest = None;
        if target.archive.is_some() != saved {
            return Err(Fault::Unsupported);
        }
        let (previous, text, context) = match start {
            Start::Chat { previous, message } => (previous, message, None),
            Start::Saved(message) | Start::Draft { message, .. } => (None, message, None),
            Start::Resume(p) => {
                preview_digest = Some(p.digest);
                resume = Some((p.source, p.lease));
                (None, p.message, None)
            }
            Start::Context(p) => (None, p.bundle.text, Some((p.origin, p.bundle.digest))),
        };
        if context.is_none() && !plain(&text) {
            return Err(Fault::Denied);
        }
        let (conversation, policy) = if let Some(last) = &previous {
            let owner = self.owner(window, last)?;
            let job = owner.current.lock().map_err(|_| Fault::Cleanup)?;
            (owner.id.clone(), job.policy.clone())
        } else {
            (
                session_id().map_err(|_| Fault::Unavailable)?,
                target.policy()?,
            )
        };
        let session = if saved || draft != 0 {
            conversation.clone()
        } else {
            session_id().map_err(|_| Fault::Unavailable)?
        };
        let (origin, digest) = match context {
            Some((origin, digest)) => (Some(origin), digest),
            None => (None, cataly_protocol::review_digest(text.as_bytes())),
        };
        use cataly_protocol::ContextSource;
        let scope = match origin.as_ref().map(|o| &o.source) {
            None if draft > 1 => {
                "격리된 초안 파일마다 별도 승인 · 하나라도 거절하면 전체 중단 · 결과 재전송 없음"
            }
            None if draft == 1 => {
                "격리된 draft.txt 쓰기만 별도 승인 · 결과를 모델에 다시 전송하지 않음"
            }
            None if resume.is_some() => "기존 OMP 대화 사본에 한 턴 추가 · 새 파일로 평문 저장",
            None if saved => "한 번만 전송 · 질문과 응답을 OMP 원본으로 평문 저장",
            None => "이전 대화 포함",
            Some(ContextSource::Delegate { .. }) => "선택한 응답으로 1회 위임 · 재위임 불가",
            Some(ContextSource::Branch { .. }) => "선택한 분기의 텍스트로 새 대화",
            Some(ContextSource::Check { .. }) => "검사 결과로 새 대화",
        };
        let kind = if draft > 1 {
            "DRAFT-SET"
        } else if draft == 1 {
            "DRAFT"
        } else if resume.is_some() {
            "RESUME"
        } else if saved {
            "SAVE"
        } else if origin.is_some() {
            "CONTEXT"
        } else {
            "CHAT"
        };
        let phrase = format!(
            "{kind}-ONCE {}",
            &session_id().map_err(|_| Fault::Unavailable)?[..8]
        );
        let mut destination = format!(
            "127.0.0.1:{} · {} · 대화 {} · {scope} · 프로젝트 접근 없음",
            target.endpoint.port, target.endpoint.model, conversation
        );
        if draft == 0 {
            destination.push_str(" · 도구 없음");
        }
        if let Some(dir) = &target.archive {
            destination.push_str(&format!(" · 보관 위치 {dir:?}"));
        } else {
            destination.push_str(" · 원문 비저장");
        }
        let reply = Reply::ChatOffer {
            conversation: conversation.clone(),
            session: session.clone(),
            phrase: phrase.clone(),
            destination,
            sha256: preview_digest.unwrap_or(digest),
        };
        Ok((
            Offer {
                session,
                phrase,
                expires: Instant::now() + cataly_protocol::APPROVAL_WINDOW,
                policy,
                prompt: Some(Prompt {
                    conversation,
                    previous,
                    text,
                    digest,
                    origin,
                    draft,
                    resume,
                }),
            },
            reply,
        ))
    }
    pub fn submit(
        &mut self,
        scheduler: &super::Scheduler,
        target: Arc<Target>,
        job: Arc<Job>,
        prompt: Prompt,
        receipt: storage::Pending,
        (tty, expires, resume): (
            File,
            Instant,
            Option<Box<super::super::history::Continuation>>,
        ),
    ) -> Result<(), Fault> {
        let input = Input {
            id: job.session.clone(),
            digest: prompt.digest,
            resume,
            text: prompt.text,
            job,
            receipt,
            tty,
            expires,
        };
        // The receipt is durable but there is no slot to fence admission if
        // handoff fails. Only recovery on a new connection can resolve it.
        self.handoff(
            scheduler,
            target,
            prompt.conversation,
            prompt.previous,
            input,
        )
        .inspect_err(|_| self.cleanup_failed = true)
    }

    fn handoff(
        &mut self,
        scheduler: &super::Scheduler,
        target: Arc<Target>,
        id: String,
        previous: Option<String>,
        input: Input,
    ) -> Result<(), Fault> {
        let window = input.job.window;
        let job = input.job.clone();
        if let Some(last) = previous {
            let owner = self.owner(window, &last)?;
            if owner.id != id {
                return Err(Fault::Changed);
            }
            let mut current = owner.current.lock().map_err(|_| Fault::Cleanup)?;
            owner
                .queue
                .try_send(input)
                .map_err(|_| Fault::Unavailable)?;
            *current = job;
            return Ok(());
        }
        let (queue, receiver) = mpsc::channel(1);
        queue.try_send(input).map_err(|_| Fault::Unavailable)?;
        let current = Arc::new(Mutex::new(job));
        let stop = Arc::new(Notify::new());
        let signal = stop.clone();
        let conversation = id.clone();
        let exit = Exit(current.clone());
        let worker = scheduler.spawn(async move {
            let _exit = exit;
            target.dialogue(&conversation, receiver, &signal).await
        });
        self.owners.push(Owner {
            id,
            window,
            current,
            queue,
            stop,
            worker,
            closing: false,
        });
        Ok(())
    }
}
