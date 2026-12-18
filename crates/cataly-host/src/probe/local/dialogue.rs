//! A live conversation owns one confined OMP process. Nothing is replayed to
//! a replacement process: any lost turn ends this conversation.
use super::history::MAX_TURNS;
use super::{
    Completion, Failure, Pipes, START, TURN, Target, Worker, answer, body, desk, policy, supervise,
    verify_live,
};
use crate::probe::receipt::storage::Pending;
use std::{
    fs::File,
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};
use tokio::{
    sync::{Notify, mpsc::Receiver},
    task::JoinHandle,
    time::{sleep, timeout},
};

const IDLE: Duration = Duration::from_secs(300);

pub(super) struct Input {
    pub(super) id: String,
    pub(super) digest: [u8; 32],
    pub(super) resume: Option<Box<super::history::Continuation>>,
    pub(super) text: String,
    pub(super) job: Arc<desk::Job>,
    pub(super) receipt: Pending,
    pub(super) tty: File,
    pub(super) expires: Instant,
}

impl Input {
    pub(super) fn verify_live(&self) -> Result<(), Failure> {
        verify_live(&self.job, &self.receipt, &self.tty)?;
        self.job.policy.verify().map_err(|_| Failure::Denied)
    }

    pub(super) fn verify(&self) -> Result<(), Failure> {
        self.verify_live()?;
        if Instant::now() >= self.expires {
            return Err(Failure::Denied);
        }
        Ok(())
    }

    fn complete(self, result: Result<String, Failure>) -> JoinHandle<()> {
        tokio::task::spawn_blocking(move || self.job.chat_complete(result, self.receipt))
    }
}

// Stop issuing offers as soon as the session future exits or is cancelled,
// before the supervisor starts reaping children. The outer owner still needs
// the receiver to settle any approval that won the race with closure.
struct Admission<'a>(&'a mut Receiver<Input>);

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl Target {
    pub(super) async fn dialogue(
        &self,
        id: &str,
        mut queue: Receiver<Input>,
        stop: &Notify,
    ) -> Result<(), Failure> {
        // A signal can drop the isolated future even during journal fsync.
        // Keep both the receipt and any in-flight write under the owner's fence.
        let mut first = queue.try_recv().map_err(|_| Failure::Denied)?;
        let resume = first.resume.take();
        let operation = match resume.as_deref() {
            Some(plan) => super::Operation::Resume(plan),
            None if first.job.draft != 0 => super::Operation::Draft,
            None => super::Operation::Normal,
        };
        let mut current = Some(first);
        let mut publishing = None;
        let mut result = async {
            let first = current.as_ref().ok_or(Failure::Protocol)?;
            if self.archive.is_some() && first.id != id {
                return Err(Failure::Denied);
            }
            first.verify()?;
            let permit = tokio::select! {
                biased;
                _ = stop.notified() => return Err(Failure::Cancellation),
                _ = first.job.cancel.notified() => return Err(Failure::Cancellation),
                _ = first.job.policy.revoked() => return Err(Failure::Cancellation),
                permit = self.launch(first.expires, Some(&first.job)) => permit?,
            };
            first.verify()?;
            self.isolated(id, operation, permit, async |child, worker, permit| {
                let admission = Admission(&mut queue);
                let mut permit = Some(permit);
                let mut pipes = Pipes::take(child)?;
                let mut history = body::History::default();
                for index in 0..MAX_TURNS {
                    let input = current.as_ref().ok_or(Failure::Protocol)?;
                    if !pipes.line.is_empty() {
                        drain_idle(&mut pipes, input, stop).await?;
                    }
                    let started = AtomicBool::new(false);
                    let turn = async {
                        let rpc = async {
                            if let Some(permit) = permit.take() {
                                pipes
                                    .configure(
                                        resume.as_ref().map_or(id, |plan| plan.id.as_str()),
                                        worker.route,
                                        permit,
                                    )
                                    .await?;
                            }
                            if input.job.draft != 0 {
                                return super::draft::run(&mut pipes, input, worker, &started)
                                    .await;
                            }
                            pipes
                                .prompt(
                                    if worker.route.history.is_some() {
                                        Completion::Review(child)
                                    } else {
                                        Completion::Chat(&input.id)
                                    },
                                    &input.text,
                                    &started,
                                    Some(&input.job),
                                    || input.verify(),
                                )
                                .await
                        };
                        let transfer =
                            worker.forward(&input.text, &started, Some(&mut history), |bytes| {
                                input.verify()?;
                                input.job.attempt(bytes)
                            });
                        if input.job.draft != 0 {
                            // The tool has its own decision clock. A completed HTTP
                            // response cannot shorten it to the RPC drain window.
                            let (draft, ()) = tokio::try_join!(rpc, transfer)?;
                            Ok(draft)
                        } else {
                            Worker::complete(worker.listener, rpc, transfer, super::DRAIN).await
                        }
                    };
                    let budget = if index == 0 {
                        START + TURN + cataly_protocol::APPROVAL_WINDOW * input.job.draft
                    } else {
                        TURN
                    };
                    let answer = tokio::select! {
                        biased;
                        _ = stop.notified() => return Err(Failure::Cancellation),
                        _ = input.job.cancel.notified() => return Err(Failure::Cancellation),
                        _ = input.job.policy.revoked() => return Err(Failure::Cancellation),
                        result = timeout(budget, turn) => result.map_err(|_| Failure::Deadline)??,
                    };
                    let next_policy = if self.archive.is_some()
                        || input.job.draft != 0
                        || input.job.delegated
                        || index + 1 == MAX_TURNS
                    {
                        // Stop admitting continuations before publishing the last success.
                        admission.0.close();
                        if let Some(dir) = &self.archive {
                            input.job.policy.verify().map_err(|_| Failure::Denied)?;
                            worker.retain(
                                dir,
                                &input.job,
                                &input.receipt,
                                id,
                                input.digest,
                                &answer,
                            );
                        }
                        None
                    } else {
                        history.answered(&answer);
                        Some(Arc::clone(&input.job.policy))
                    };
                    let input = current.take().ok_or(Failure::Protocol)?;
                    let published = publishing.insert(input.complete(Ok(answer))).await;
                    publishing = None;
                    published.map_err(|_| Failure::Cleanup)?;
                    let Some(policy) = next_policy else {
                        break;
                    };
                    current = next(&mut pipes, worker, admission.0, stop, &policy).await?;
                    if current.is_none() {
                        break;
                    }
                }
                Ok(())
            })
            .await
        }
        .await;
        queue.close();
        if let Some(write) = publishing
            && write.await.is_err()
        {
            result = Err(Failure::Cleanup);
        }
        let mut result = match (current, result) {
            (Some(input), Err(error)) => {
                let cleanup_failed = error == Failure::Cleanup;
                if input.complete(Err(error)).await.is_err() || cleanup_failed {
                    Err(Failure::Cleanup)
                } else {
                    Ok(())
                }
            }
            (_, result) => result,
        };
        // A sender can win the race with idle expiry or process death. Its
        // approval was never consumed by OMP and must not be resubmitted.
        while let Some(input) = queue.recv().await {
            if input.complete(Err(Failure::Denied)).await.is_err() {
                result = Err(Failure::Cleanup);
            }
        }
        result
    }
}

async fn next(
    pipes: &mut Pipes,
    worker: &Worker<'_>,
    queue: &mut Receiver<Input>,
    stop: &Notify,
    policy: &policy::Policy,
) -> Result<Option<Input>, Failure> {
    let idle = sleep(IDLE);
    tokio::pin!(idle);
    loop {
        tokio::select! {
            biased;
            _ = stop.notified() => return Ok(None),
            _ = policy.revoked() => return Ok(None),
            _ = &mut idle => return Ok(None),
            // No discovery, retries or model traffic between approved turns.
            _ = worker.listener.accept() => return Err(Failure::Denied),
            frame = supervise::read_frame(&mut pipes.reader, &mut pipes.line) => {
                if !frame? {
                    return Err(Failure::Exit);
                }
                answer::idle(&pipes.line)?;
                pipes.line.clear();
            }
            input = queue.recv() => return Ok(input),
        }
    }
}

// read_frame may have consumed a prefix before the queue won select. Finish
// it only after the owner has taken responsibility for the next receipt.
async fn drain_idle(pipes: &mut Pipes, input: &Input, stop: &Notify) -> Result<(), Failure> {
    let drain = async {
        if !supervise::read_frame(&mut pipes.reader, &mut pipes.line).await? {
            return Err(Failure::Truncated);
        }
        answer::idle(&pipes.line)
    };
    tokio::select! {
        biased;
        _ = stop.notified() => return Err(Failure::Cancellation),
        _ = input.job.cancel.notified() => return Err(Failure::Cancellation),
        _ = input.job.policy.revoked() => return Err(Failure::Denied),
        frame = timeout(Duration::from_secs(1), drain) => frame.map_err(|_| Failure::Deadline)??,
    }
    pipes.line.clear();
    Ok(())
}
