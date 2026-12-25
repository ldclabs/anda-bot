//! In-process execution receipts. These cannot be forged through request metadata.

use anda_core::{AgentOutput, Principal};
use parking_lot::Mutex;
use std::{path::PathBuf, sync::Arc};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::types::CronJobResult;

#[derive(Clone)]
pub(crate) struct AgentSubmission {
    /// Taken at most once; an empty slot means the agent claimed the receipt.
    receipt: Arc<Mutex<Option<AgentReceipt>>>,
    cancel: CancellationToken,
}

impl AgentSubmission {
    pub fn new() -> (Self, oneshot::Receiver<CronJobResult>) {
        let (sender, receiver) = oneshot::channel();
        let cancel = CancellationToken::new();
        (
            Self {
                receipt: Arc::new(Mutex::new(Some(AgentReceipt {
                    sender: Some(sender),
                    cancel: cancel.clone(),
                    cancellation_task: None,
                }))),
                cancel,
            },
            receiver,
        )
    }

    pub fn take(&self) -> Option<AgentReceipt> {
        self.receipt.lock().take()
    }

    pub fn was_claimed(&self) -> bool {
        self.receipt.lock().is_none()
    }

    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancel.clone()
    }
}

pub(crate) struct AgentReceipt {
    sender: Option<oneshot::Sender<CronJobResult>>,
    cancel: CancellationToken,
    cancellation_task: Option<tokio::task::JoinHandle<()>>,
}

impl AgentReceipt {
    pub fn on_cancel(&mut self, stop: impl Future<Output = ()> + Send + 'static) {
        if let Some(task) = self.cancellation_task.take() {
            task.abort();
        }
        let cancel = self.cancel.clone();
        self.cancellation_task = Some(tokio::spawn(async move {
            cancel.cancelled().await;
            stop.await;
        }));
    }

    pub fn finish(mut self, result: CronJobResult) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(result);
        }
    }
}

impl Drop for AgentReceipt {
    fn drop(&mut self) {
        if let Some(task) = self.cancellation_task.take() {
            task.abort();
        }
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(CronJobResult {
                error: Some("Scheduled agent execution stopped before completion".into()),
                ..Default::default()
            });
        }
    }
}

/// Receipts move with inputs into the runner; dropping queued or active work
/// resolves its waiter even on cancellation, an early return, or unwinding.
/// `K` tells the runs apart that share a session, each with its last result.
#[derive(Default)]
pub(crate) struct AgentReceipts<K> {
    pending: Vec<(K, AgentReceipt, CronJobResult)>,
}

impl<K: Copy + PartialEq> AgentReceipts<K> {
    pub fn push(&mut self, run: K, receipt: Option<AgentReceipt>) {
        self.pending
            .extend(receipt.map(|receipt| (run, receipt, CronJobResult::default())));
    }

    /// Notes what a turn of `run` answered.
    pub fn record(&mut self, run: K, output: &AgentOutput) {
        for (of, _, result) in &mut self.pending {
            if *of == run {
                *result = CronJobResult {
                    conversation_id: output.conversation,
                    result: Some(output.content.clone()),
                    error: output.failed_reason.clone(),
                };
            }
        }
    }

    pub fn finish(&mut self, done: impl Fn(K) -> bool) {
        for (_, receipt, result) in self.pending.extract_if(.., |(run, _, _)| done(*run)) {
            receipt.finish(result);
        }
    }

    pub fn fail(&mut self, failed: impl Fn(K) -> bool, reason: &str) {
        for (run, _, result) in &mut self.pending {
            if failed(*run) {
                result.error = Some(reason.into());
            }
        }
        self.finish(failed);
    }
}

/// Only the scheduler installs this state, from a directory validated and
/// persisted when the owner created or moved the job. It is never decoded from
/// API request metadata.
#[derive(Clone, Debug)]
pub(crate) struct CronWorkspaceGrant {
    pub caller: Principal,
    pub path: PathBuf,
}
