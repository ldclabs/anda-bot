use super::{
    CodeMode, CodeModeHooks, CodeModeLimits, Failure, ToolEffects, route,
    worker::{
        ARG, CHECK_ONLY_ENV, CPU_LIMIT_ENV, CPU_SECONDS, FRAME_LIMIT, READY_SIGNAL_ENV,
        SOURCE_LIMIT,
    },
};
use crate::write_file_atomically;
use anda_core::{
    BoxError, ContentPart, Message, Principal, RequestMeta, Resource, StateFeatures, ToolEffect,
    ToolOutput, Usage,
};
use anda_engine::{
    context::{BaseCtx, CallableDispatch},
    memory::Conversation,
};
use futures::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{ChildStdin, ChildStdout, Command},
    sync::{Mutex, OwnedSemaphorePermit, oneshot},
};
use tokio_util::sync::CancellationToken;

const STANDBY_CAPACITY: usize = 4;
const MUTATING_LANES: usize = 4;
const READ_ONLY_LANES: usize = 32;
const HOST_ERROR_MESSAGE_LIMIT: usize = 4096;
const HOST_PREVIEW_LIMIT: usize = 8 * 1024;
const HOST_ERROR_DATA_LIMIT: usize = 512 * 1024;

#[derive(Default)]
struct CountingWriter(usize);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_byte_len(value: &Value) -> Result<usize, Failure> {
    let mut counter = CountingWriter::default();
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}

fn clamp_utf8(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        (text, false)
    } else {
        (&text[..text.floor_char_boundary(max_bytes)], true)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Receipt {
    child_id: u32,
    tool: String,
    status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    /// The tool declares that this call changes nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    read_only: bool,
}
/// A run's journal is this record on the first line and then a line for each
/// new state of a [`Receipt`].
#[derive(Clone, Serialize, Deserialize)]
struct Record {
    run_id: String,
    conversation_id: u64,
    caller: String,
    route: Value,
    outer_call_id: Option<String>,
    calls: Vec<Receipt>,
    revision: Option<String>,
}
impl Record {
    fn parse(journal: &[u8]) -> serde_json::Result<Self> {
        let mut lines = journal.split(|byte| *byte == b'\n');
        let mut record: Self = serde_json::from_slice(lines.next().unwrap_or_default())?;
        // Only a crash leaves a partial line. It was not on disk yet, so the
        // call it announces did not start.
        for receipt in lines.filter_map(|line| serde_json::from_slice::<Receipt>(line).ok()) {
            match record
                .calls
                .iter_mut()
                .find(|call| call.child_id == receipt.child_id)
            {
                Some(call) => *call = receipt,
                None => record.calls.push(receipt),
            }
        }
        Ok(record)
    }
    fn reconcile(&mut self) {
        for call in &mut self.calls {
            match call.status.as_str() {
                "dispatching" if !call.read_only => call.status = "outcome_unknown".into(),
                "dispatching" | "prepared" => call.status = "cancelled".into(),
                _ => {}
            }
        }
    }
    fn summary(&self) -> Value {
        let mut counts = BTreeMap::new();
        for call in &self.calls {
            *counts.entry(call.status.as_str()).or_insert(0u32) += 1;
        }
        const MAX_SHOWN: usize = 48;
        let mut calls: Vec<_> = self.calls.iter().collect();
        calls.sort_by_key(|c| match c.status.as_str() {
            "outcome_unknown" | "dispatching" => 0,
            "completed" => 1,
            _ => 2,
        });
        let omitted = calls.len().saturating_sub(MAX_SHOWN);
        calls.truncate(MAX_SHOWN);
        let receipts: Vec<_> = calls
            .iter()
            .map(|c| json!({"child_id":c.child_id,"tool":c.tool,"status":c.status,"target":c.target}))
            .collect();
        json!({"run_id":self.run_id,"counts":counts,"receipts":receipts,"omitted":omitted})
    }
    /// After [`Self::reconcile`], calls that only read, never ran, were
    /// refused or failed leave nothing for the user to check.
    fn needs_reconciling(&self) -> bool {
        self.calls
            .iter()
            .any(|c| !c.read_only && matches!(c.status.as_str(), "completed" | "outcome_unknown"))
    }
}

/// The engine answers a stopped or cancelled call with its own error, which
/// says nothing about the children. Only the run's own output settles them.
fn settles(output: &Value, run_id: &str) -> bool {
    output.get("result").is_some() || output["error"]["data"]["run_id"] == run_id
}

fn interrupted_note(summaries: &[Value]) -> String {
    format!(
        "Interrupted Code Mode operations. Report completed calls and reconcile unknown outcomes with the user before starting new actions. {}",
        Value::from(summaries.to_vec())
    )
}

struct Journal {
    path: Option<PathBuf>,
    max_calls: usize,
    record: Mutex<RecordState>,
}
struct RecordState {
    record: Record,
    /// The journal, once a call that may change something was prepared.
    log: Option<tokio::fs::File>,
    dir_synced: bool,
    pending_lines: Vec<u8>,
}
impl Journal {
    /// Queues and flushes receipt updates, coalescing buffered lines written by
    /// sibling tasks in the same batch before syncing to disk.
    async fn append(
        &self,
        state: &mut RecordState,
        receipts: &[Receipt],
        sync: bool,
    ) -> Result<(), Failure> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let parent = path
            .parent()
            .expect("run records have a conversation directory");
        if state.log.is_none() {
            tokio::fs::create_dir_all(parent).await?;
            let record = Record {
                calls: Vec::new(),
                ..state.record.clone()
            };
            write_file_atomically(path, &serde_json::to_vec(&record)?, sync)
                .await
                .map_err(Failure::io)?;
            state.log = Some(
                tokio::fs::OpenOptions::new()
                    .append(true)
                    .open(path)
                    .await?,
            );
        }
        for receipt in receipts {
            state.pending_lines.push(b'\n');
            serde_json::to_writer(&mut state.pending_lines, receipt)?;
        }
        if !state.pending_lines.is_empty() {
            let log = state.log.as_mut().expect("the journal was opened above");
            log.write_all(&state.pending_lines).await?;
            state.pending_lines.clear();
            log.flush().await?;
            if sync {
                log.sync_data().await?;
                if !state.dir_synced {
                    #[cfg(unix)]
                    tokio::fs::File::open(parent).await?.sync_all().await?;
                    state.dir_synced = true;
                }
            }
        }
        Ok(())
    }

    async fn start_batch(
        &self,
        calls: &[(String, Value)],
        effects: &ToolEffects,
        hooks: &dyn CodeModeHooks,
        allow_pre_mark: bool,
    ) -> Result<(Vec<(u32, bool)>, bool), Failure> {
        let mut state = self.record.lock().await;
        if state.record.calls.len() + calls.len() > self.max_calls {
            return Err(Failure::new(
                "resource_limit",
                format!(
                    "a script may make {} tool calls; this one did not run",
                    self.max_calls
                ),
            ));
        }
        let mut ids = Vec::with_capacity(calls.len());
        let start_idx = state.record.calls.len();
        let mut non_ro_count = 0usize;
        for (name, args) in calls {
            let id = state.record.calls.len() as u32 + 1;
            let read_only = effects(name, args) == ToolEffect::ReadOnly;
            if !read_only {
                non_ro_count += 1;
            }
            let target = if read_only {
                None
            } else {
                hooks.receipt_target(name, args)
            };
            state.record.calls.push(Receipt {
                child_id: id,
                tool: name.clone(),
                status: "prepared".into(),
                target,
                read_only,
            });
            ids.push((id, read_only));
        }
        // Group-commit `dispatching` in one write + `fdatasync` for small
        // batches (up to MUTATING_LANES) where every call acquires an execution
        // lane immediately, avoiding a redundant `"prepared"` write. An
        // interactive approval card still transitions its receipt back to
        // `"prepared"` and `CallSite::resume()` re-marks `"dispatching"`.
        let pre_marked = allow_pre_mark && non_ro_count > 1 && non_ro_count <= MUTATING_LANES;
        let mut to_write = Vec::with_capacity(non_ro_count);
        for call in &mut state.record.calls[start_idx..] {
            if call.read_only {
                continue;
            }
            if pre_marked {
                call.status = "dispatching".into();
            }
            to_write.push(call.clone());
        }
        if !to_write.is_empty() {
            self.append(&mut state, &to_write, pre_marked).await?;
        }
        Ok((ids, pre_marked))
    }

    async fn status(&self, id: u32, status: &str, sync: bool) -> Result<(), Failure> {
        let mut state = self.record.lock().await;
        let Some(call) = state.record.calls.get_mut(id.saturating_sub(1) as usize) else {
            return Ok(());
        };
        call.status = status.into();
        if call.read_only {
            return Ok(());
        }
        let receipt = call.clone();
        self.append(&mut state, &[receipt], sync).await
    }

    async fn close(&self) {
        self.record.lock().await.log = None;
    }
}

#[derive(Default)]
struct Accounting {
    usage: Usage,
    tools: HashMap<String, Usage>,
    artifacts: Vec<Resource>,
}

struct Pipes {
    input: ChildStdin,
    output: ChildStdout,
    exit: oneshot::Receiver<ExitStatus>,
    cpu_seconds: u64,
    aborted: Option<Failure>,
}
impl Pipes {
    async fn send(&mut self, frame: &[u8]) -> Result<(), Failure> {
        if let Some(err) = &self.aborted {
            return Err(err.clone());
        }
        if frame.len() > FRAME_LIMIT {
            return Err(Failure::new("resource_limit", "worker frame exceeds 8 MiB"));
        }
        let sent = async {
            self.input.write_u8(super::worker::VERSION).await?;
            self.input.write_u32(frame.len() as u32).await?;
            self.input.write_all(frame).await?;
            self.input.flush().await
        };
        match sent.await {
            Ok(()) => Ok(()),
            Err(err) => Err(self.exited(err).await),
        }
    }
    async fn read(&mut self) -> Result<Value, Failure> {
        let mut header = [0; 5];
        if let Err(err) = self.output.read_exact(&mut header).await {
            return Err(self.exited(err).await);
        }
        if header[0] != super::worker::VERSION {
            return Err(Failure::new(
                "protocol_error",
                "unsupported Code Mode protocol version",
            ));
        }
        let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
        if len > FRAME_LIMIT {
            return Err(Failure::new("resource_limit", "worker frame exceeds 8 MiB"));
        }
        let mut bytes = vec![0; len];
        if let Err(err) = self.output.read_exact(&mut bytes).await {
            return Err(self.exited(err).await);
        }
        Ok(serde_json::from_slice(&bytes)?)
    }
    async fn exited(&mut self, err: std::io::Error) -> Failure {
        let status = tokio::time::timeout(Duration::from_secs(2), &mut self.exit)
            .await
            .ok()
            .and_then(Result::ok);
        match status {
            Some(status) => exit_failure(status, self.cpu_seconds),
            None => Failure::new("worker_exited", format!("worker closed its pipe: {err}")),
        }
    }
}

fn exit_failure(status: ExitStatus, cpu_seconds: u64) -> Failure {
    #[cfg(unix)]
    let (cpu, memory) = {
        use std::os::unix::process::ExitStatusExt;
        let signal = status.signal();
        (signal == Some(libc::SIGXCPU), signal == Some(libc::SIGABRT))
    };
    #[cfg(windows)]
    let (cpu, memory) = (
        status.code() == Some(1816),
        status.code() == Some(0xC000_0409_u32 as i32),
    );
    let lost = "What it printed is lost. Calls that completed took effect";
    if cpu {
        Failure::new(
            "resource_limit",
            format!("the script used up its {cpu_seconds} s of CPU time. {lost}"),
        )
    } else if memory {
        Failure::new(
            "resource_limit",
            format!("the script used up its 256 MiB of memory. {lost}"),
        )
    } else {
        Failure::new(
            "worker_exited",
            format!("the worker stopped ({status}). {lost}"),
        )
    }
}

fn results_frame(items: &[Value]) -> Result<Vec<u8>, Failure> {
    let budget = FRAME_LIMIT - 512 * (items.len() + 1);
    let mut frame = br#"{"op":"results","items":["#.to_vec();
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            frame.push(b',');
        }
        let start = frame.len();
        serde_json::to_writer(&mut frame, item)?;
        let bytes = frame.len() - start;
        if frame.len() > budget {
            frame.truncate(start);
            let error = Failure::new(
                "resource_limit",
                format!(
                    "the call ran, but its {bytes}-byte result does not fit in the 8 MiB that one call or parallel() batch may return. Ask for less or use smaller batches"
                ),
            );
            serde_json::to_writer(&mut frame, &json!({"error":error}))?;
        }
    }
    frame.extend_from_slice(b"]}");
    Ok(frame)
}

#[derive(Clone)]
struct WorkerRun {
    id: String,
    agent: String,
    owner: Principal,
    route: Value,
    hooks: Arc<dyn CodeModeHooks>,
    limits: CodeModeLimits,
    mutating_lanes: Arc<tokio::sync::Semaphore>,
    read_lanes: Arc<tokio::sync::Semaphore>,
    pipes: Arc<Mutex<Pipes>>,
    journal: Arc<Journal>,
    effects: ToolEffects,
    accounting: Arc<Mutex<Accounting>>,
}
#[derive(Clone)]
pub struct CallSite {
    run: WorkerRun,
    /// Read the existing contents from the same roots as write_file.
    pub read_for_append: bool,
    open_read: bool,
    read_only: bool,
    pre_marked_dispatching: bool,
    pub batch_id: Option<String>,
    pub child_id: u32,
    siblings: Arc<Mutex<()>>,
    permit: Arc<parking_lot::Mutex<Option<OwnedSemaphorePermit>>>,
    stack: Vec<String>,
}
impl CallSite {
    pub fn is_direct(&self, ctx: &BaseCtx) -> bool {
        self.run.agent == ctx.agent
    }

    pub fn root_id(&self) -> &str {
        &self.run.id
    }
    pub fn release(&self) {
        self.permit.lock().take();
    }
    pub async fn resume(&self, ctx: &BaseCtx) -> Result<(), BoxError> {
        let lanes = if self.read_only {
            &self.run.read_lanes
        } else {
            &self.run.mutating_lanes
        };
        let permit = lanes.clone().acquire_owned().await?;
        if self.run.owner != *ctx.caller()
            || self.run.route != route(&self.run.hooks.live_request_meta(ctx))
        {
            return Err("script request identity or route changed".into());
        }
        *self.permit.lock() = Some(permit);
        // `resume()` is called after an interactive wait that transitioned the
        // receipt back to `"prepared"`, so always record `"dispatching"` again
        // even when the initial batch was pre-marked.
        self.mark("dispatching").await?;
        Ok(())
    }
    async fn resume_initial(&self, ctx: &BaseCtx) -> Result<(), BoxError> {
        let lanes = if self.read_only {
            &self.run.read_lanes
        } else {
            &self.run.mutating_lanes
        };
        let permit = lanes.clone().acquire_owned().await?;
        if self.run.owner != *ctx.caller()
            || self.run.route != route(&self.run.hooks.live_request_meta(ctx))
        {
            return Err("script request identity or route changed".into());
        }
        *self.permit.lock() = Some(permit);
        if !self.pre_marked_dispatching {
            self.mark("dispatching").await?;
        }
        Ok(())
    }
    pub async fn mark(&self, status: &str) -> Result<(), BoxError> {
        self.run
            .journal
            .status(self.child_id, status, status == "dispatching")
            .await
            .map_err(|e| e.message.into())
    }
}

impl CodeMode {
    /// Check the actual worker image and OS policy before advertising tools.
    pub async fn verify_platform(&self) -> Result<(), BoxError> {
        let sentinel = tempfile::NamedTempFile::new()?;
        let cancel = CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        let permit = self.slots.clone().acquire_owned().await?;
        let worker_exe = self.standby.worker_exe().cloned();
        let empty_dir = self.standby.empty_dir().to_path_buf();
        let cpu_seconds = self.limits.cpu_seconds;
        let check = async {
            let (mut pipes, _) = spawn_raw(
                worker_exe,
                empty_dir,
                cpu_seconds,
                SpawnMode::CheckIsolation,
                Some(permit),
                cancel,
            )
            .await?;
            pipes
                .send(&serde_json::to_vec(
                    &json!({"op":"check_isolation","file":sentinel.path()}),
                )?)
                .await?;
            let result = pipes.read().await?;
            if result["op"] == "failed" {
                return Err(Failure::new(
                    "isolation_failed",
                    result["message"]
                        .as_str()
                        .unwrap_or("worker sandbox unavailable"),
                ));
            }
            if result != json!({"op":"isolated"}) {
                return Err(Failure::new(
                    "isolation_failed",
                    "worker could access a host resource",
                ));
            }
            Ok(())
        };
        tokio::time::timeout(Duration::from_secs(15), check)
            .await?
            .map_err(|e| format!("Code Mode isolation check failed: {}", e.message))?;
        self.standby.replenish_in_background();
        Ok(())
    }

    pub(super) async fn run(
        &self,
        ctx: &BaseCtx,
        mut request: Value,
    ) -> Result<ToolOutput<Value>, Failure> {
        let source = request["source"].as_str().unwrap_or_default();
        if source.trim().is_empty() || source.len() > SOURCE_LIMIT {
            return Err(Failure::new(
                "invalid_source",
                "provide 1..65536 bytes of Python",
            ));
        }
        request["limits"] = self.limits.as_json();
        let dispatch = ctx.get_state::<CallableDispatch>().ok_or_else(|| {
            Failure::new(
                "scope_denied",
                "Code Mode requires an active agent tool turn",
            )
        })?;
        let site = ctx.get_state::<CallSite>();
        if let Some(site) = &site {
            site.release();
        }
        let name = request["name"].as_str().map(str::to_owned);
        if let Some(site) = &site
            && site.is_direct(ctx)
            && site.run.owner == *ctx.caller()
            && request["op"] != "exec"
        {
            if name.as_ref().is_some_and(|n| site.stack.contains(n)) {
                let mut chain = site.stack.clone();
                chain.extend(name.clone());
                return Err(Failure {
                    code: "script_cycle".into(),
                    message: "recursive saved script call".into(),
                    data: json!({"call_chain":chain}),
                });
            }
            let _lane = site.siblings.lock().await;
            let mut stack = site.stack.clone();
            stack.extend(name);
            let result = Box::pin(site.run.evaluate(ctx, &dispatch, request, stack)).await?;
            return Ok(ToolOutput::new(json!({"result":result})));
        }
        let slot = if site.is_none() {
            tokio::time::timeout(self.slot_wait, self.slots.clone().acquire_owned())
                .await
                .ok()
                .and_then(Result::ok)
        } else {
            self.slots.clone().try_acquire_owned().ok()
        };
        let permit = slot.ok_or_else(|| Failure {
            code: "resource_limit".into(),
            message: "Code Mode workers are busy".into(),
            data: json!({"reason":"worker_busy"}),
        })?;
        let run_ctx = ctx.cancellable_child();
        let cancel = run_ctx.cancellation_token();
        let _guard = cancel.clone().drop_guard();
        let meta = self.hooks.live_request_meta(ctx);
        let conv = meta.get_extra_as::<u64>("conversation").unwrap_or_default();
        let id = ic_auth_types::Xid::new().to_string();
        let path = (request["op"] != "inspect" && conv > 0 && self.hooks.may_persist_receipts(ctx))
            .then(|| {
                self.home
                    .join("runs")
                    .join(conv.to_string())
                    .join(format!("{id}.json"))
            });
        let journal = site
            .as_ref()
            .map(|s| s.run.journal.clone())
            .unwrap_or_else(|| {
                Arc::new(Journal {
                    path,
                    max_calls: self.limits.max_calls,
                    record: Mutex::new(RecordState {
                        record: Record {
                            run_id: id.clone(),
                            conversation_id: conv,
                            caller: ctx.caller().to_text(),
                            route: route(&meta),
                            outer_call_id: dispatch.call_id.clone(),
                            calls: Vec::new(),
                            revision: request["revision"].as_str().map(str::to_owned),
                        },
                        log: None,
                        dir_synced: false,
                        pending_lines: Vec::new(),
                    }),
                })
            });
        let pipes = self.standby.acquire(permit, cancel.clone()).await?;
        let (mutating_lanes, read_lanes) = match &site {
            Some(s) => (s.run.mutating_lanes.clone(), s.run.read_lanes.clone()),
            None => (
                Arc::new(tokio::sync::Semaphore::new(MUTATING_LANES)),
                Arc::new(tokio::sync::Semaphore::new(READ_ONLY_LANES)),
            ),
        };
        let root_id = site.as_ref().map(|s| s.run.id.clone()).unwrap_or(id);
        let run = WorkerRun {
            id: root_id,
            agent: ctx.agent.clone(),
            owner: *ctx.caller(),
            route: route(&meta),
            hooks: self.hooks.clone(),
            limits: self.limits,
            mutating_lanes,
            read_lanes,
            pipes: Arc::new(Mutex::new(pipes)),
            journal,
            effects: self.effects.clone(),
            accounting: Default::default(),
        };
        let owned = ctx
            .get_state::<FinishedRuns>()
            .filter(|done| *done.agent == ctx.agent);
        if site.is_none()
            && let (Some(done), Some(path)) = (&owned, &run.journal.path)
        {
            done.track(path.clone(), RunCompletion::Running);
        }
        let result = tokio::select! {
            _=cancel.cancelled()=>Err(Failure::new("cancelled","script cancelled")),
            res=tokio::time::timeout(Duration::from_secs(20*60),Box::pin(run.evaluate(&run_ctx,&dispatch,request,name.into_iter().collect())))=>res.unwrap_or_else(|_|Err(Failure::new("resource_limit","script wall time exceeded"))),
        };
        let mut output = match result {
            Ok(value) => ToolOutput::new(json!({"result":value})),
            Err(mut e) => {
                let mut state = run.journal.record.lock().await;
                if site.is_none() {
                    state.record.reconcile();
                }
                let mut data = state.record.summary();
                if let Value::Object(details) = e.data {
                    for (key, value) in details {
                        data[key] = value;
                    }
                }
                e.data = data;
                e.output()
            }
        };
        let accounting = std::mem::take(&mut *run.accounting.lock().await);
        output.usage = accounting.usage;
        output.tools_usage = accounting.tools;
        output.artifacts = accounting.artifacts;
        if site.is_none() {
            run.journal.close().await;
        }
        if site.is_none()
            && let Some(path) = &run.journal.path
        {
            match &owned {
                Some(done) => done.returned(path, dispatch.call_id.clone()),
                None => remove_receipt(path.clone()).await,
            }
        }
        Ok(output)
    }

    pub async fn prepare_recovery(
        &self,
        ctx: &BaseCtx,
        meta: &RequestMeta,
        conversation: &Conversation,
    ) -> bool {
        ctx.set_state(FinishedRuns::new(&ctx.agent));
        let recorded: Vec<Message> = conversation
            .messages
            .iter()
            .filter_map(|message| Message::deserialize(message).ok())
            .collect();
        let note = match self.recovery(ctx, meta, conversation._id, &recorded).await {
            Ok(summary) => summary,
            Err(err) => {
                log::warn!(conversation=conversation._id; "Code Mode receipts could not be read: {err}");
                Some("Code Mode receipts could not be read. Ask the user to check the outcome before starting new operations.".into())
            }
        };
        if let Some(note) = note {
            ctx.set_state(RecoveryHold::new(note));
            true
        } else {
            false
        }
    }

    pub async fn recovery(
        &self,
        ctx: &BaseCtx,
        meta: &RequestMeta,
        conv: u64,
        history: &[Message],
    ) -> Result<Option<String>, BoxError> {
        if !self.hooks.may_persist_receipts(ctx) {
            let is_script = |name: &str| name == super::EXEC || name.starts_with("script__");
            let mut pending = std::collections::BTreeSet::new();
            for part in history.iter().flat_map(|m| &m.content) {
                match part {
                    ContentPart::ToolCall {
                        name,
                        call_id,
                        args,
                        ..
                    } if is_script(name)
                        || self
                            .hooks
                            .proxied_tool_name(name, args)
                            .is_some_and(|n| is_script(&n.to_ascii_lowercase())) =>
                    {
                        pending.insert((name, call_id));
                    }
                    ContentPart::ToolOutput { name, call_id, .. } => {
                        pending.remove(&(name, call_id));
                    }
                    _ => {}
                }
            }
            if pending.is_empty() {
                return Ok(None);
            }
            return Ok(Some("This conversation does not retain Code Mode receipts. Ask the user to reconcile any interrupted operations before continuing.".into()));
        }
        let path = self.home.join("runs").join(conv.to_string());
        let mut entries = match tokio::fs::read_dir(&path).await {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut summaries = Vec::new();
        while let Some(e) = entries.next_entry().await? {
            let entry_path = e.path();
            if entry_path.extension().is_none_or(|v| v != "json") || !e.file_type().await?.is_file()
            {
                continue;
            }
            let bytes = match tokio::fs::read(&entry_path).await {
                Ok(b) => b,
                Err(err) => {
                    log::warn!(
                        "ignoring unreadable Code Mode receipt {}: {err}",
                        entry_path.display()
                    );
                    continue;
                }
            };
            let mut rec = match Record::parse(&bytes) {
                Ok(rec) => rec,
                Err(err) => {
                    log::warn!(
                        "retiring corrupt Code Mode receipt {}: {err}",
                        entry_path.display()
                    );
                    summaries.push(json!({
                        "run_id": run_id(&entry_path),
                        "status": "corrupt_receipt",
                    }));
                    if let Some(done) = ctx.get_state::<FinishedRuns>() {
                        done.track(entry_path, RunCompletion::UserReply);
                    } else {
                        remove_receipt(entry_path).await;
                    }
                    if summaries.len() >= 16 {
                        break;
                    }
                    continue;
                }
            };
            if rec.conversation_id != conv
                || rec.caller != ctx.caller().to_text()
                || rec.route != route(meta)
            {
                continue;
            }
            if rec.outer_call_id.as_ref().is_some_and(|id| {
                history.iter().flat_map(|m| &m.content).any(|p| {
                    matches!(p, ContentPart::ToolOutput { call_id: Some(call), output, .. }
                        if call == id && settles(output, &rec.run_id))
                })
            }) {
                remove_receipt(entry_path).await;
                continue;
            }
            rec.reconcile();
            if !rec.needs_reconciling() {
                remove_receipt(entry_path).await;
                continue;
            }
            summaries.push(rec.summary());
            if let Some(done) = ctx.get_state::<FinishedRuns>() {
                done.track(entry_path, RunCompletion::UserReply);
            }
            if summaries.len() >= 16 {
                break;
            }
        }
        if summaries.is_empty() {
            let _ = tokio::fs::remove_dir(&path).await;
            return Ok(None);
        }
        Ok(Some(interrupted_note(&summaries)))
    }
}

/// Runs the conversation writer retires once their result is durable. Only
/// the agent that owns the conversation writes results to its history.
#[derive(Clone)]
pub struct FinishedRuns {
    agent: Arc<str>,
    runs: Arc<parking_lot::Mutex<Vec<FinishedRun>>>,
}
struct FinishedRun {
    path: PathBuf,
    completion: RunCompletion,
}
enum RunCompletion {
    Running,
    ToolResult(Option<String>),
    UserReply,
}
impl FinishedRuns {
    pub fn new(agent: &str) -> Self {
        Self {
            agent: agent.into(),
            runs: Default::default(),
        }
    }
    fn track(&self, path: PathBuf, completion: RunCompletion) {
        self.runs.lock().push(FinishedRun { path, completion });
    }
    pub fn running(&self, path: PathBuf) {
        self.track(path, RunCompletion::Running);
    }
    pub fn tracked_len(&self) -> usize {
        self.runs.lock().len()
    }
    fn returned(&self, path: &Path, call_id: Option<String>) {
        let mut runs = self.runs.lock();
        let completion = RunCompletion::ToolResult(call_id);
        match runs.iter_mut().find(|run| run.path == path) {
            Some(run) => run.completion = completion,
            None => runs.push(FinishedRun {
                path: path.to_owned(),
                completion,
            }),
        }
    }
    pub async fn report_interrupted(&self, history: &[Message]) -> Option<String> {
        let recorded = |id: &str, path: &Path| {
            history.iter().flat_map(|m| &m.content).any(|p| {
                matches!(p, ContentPart::ToolOutput { call_id: Some(call), output, .. }
                    if call == id && settles(output, run_id(path)))
            })
        };
        let dropped: Vec<_> = self
            .runs
            .lock()
            .extract_if(.., |run| match &run.completion {
                RunCompletion::Running => true,
                RunCompletion::ToolResult(Some(id)) => !recorded(id, &run.path),
                _ => false,
            })
            .map(|run| run.path)
            .collect();
        let mut summaries = Vec::new();
        for path in dropped {
            let Some(mut rec) = tokio::fs::read(&path)
                .await
                .ok()
                .and_then(|bytes| Record::parse(&bytes).ok())
            else {
                continue;
            };
            rec.reconcile();
            if rec.needs_reconciling() {
                summaries.push(rec.summary());
                self.track(path, RunCompletion::UserReply);
            } else {
                remove_receipt(path).await;
            }
        }
        (!summaries.is_empty()).then(|| interrupted_note(&summaries))
    }
    pub async fn acknowledge(&self, messages: &[Value], user_replied: bool) {
        let paths: Vec<_> = self
            .runs
            .lock()
            .extract_if(.., |run| match &run.completion {
                RunCompletion::Running => false,
                RunCompletion::UserReply => user_replied,
                RunCompletion::ToolResult(None) => true,
                RunCompletion::ToolResult(Some(id)) => messages
                    .iter()
                    .filter_map(|m| m["content"].as_array())
                    .flatten()
                    .any(|p| {
                        p["type"] == "ToolOutput"
                            && p["callId"].as_str() == Some(id)
                            && settles(&p["output"], run_id(&run.path))
                    }),
            })
            .map(|run| run.path)
            .collect();
        for p in paths {
            remove_receipt(p).await;
        }
    }
}

fn run_id(path: &Path) -> &str {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
}

async fn remove_receipt(path: PathBuf) {
    if let Err(err) = tokio::fs::remove_file(&path).await
        && err.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("retiring Code Mode run: {err}");
    }
    if let Some(parent) = path.parent() {
        let _ = tokio::fs::remove_dir(parent).await;
    }
}

const HOLD_PENDING_REPORT: u8 = 0;
const HOLD_WAITING_FOR_REPLY: u8 = 1;
const HOLD_RELEASED: u8 = 2;

#[derive(Clone)]
pub struct RecoveryHold(Arc<RecoveryReport>);

struct RecoveryReport {
    note: String,
    status: std::sync::atomic::AtomicU8,
}

impl RecoveryHold {
    pub fn new(note: String) -> Self {
        Self(Arc::new(RecoveryReport {
            note,
            status: std::sync::atomic::AtomicU8::new(HOLD_PENDING_REPORT),
        }))
    }
    pub fn pending_report(&self) -> Option<&str> {
        (self.0.status.load(Ordering::Acquire) == HOLD_PENDING_REPORT).then_some(&self.0.note)
    }
    pub fn waiting(&self) -> bool {
        self.0.status.load(Ordering::Acquire) != HOLD_RELEASED
    }
    pub fn report_delivered(&self) {
        let _ = self.0.status.compare_exchange(
            HOLD_PENDING_REPORT,
            HOLD_WAITING_FOR_REPLY,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
    pub fn user_replied(&self) {
        let _ = self.0.status.compare_exchange(
            HOLD_WAITING_FOR_REPLY,
            HOLD_RELEASED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

struct ParkedWorker {
    pipes: Pipes,
    cancel: CancellationToken,
    permit_tx: oneshot::Sender<OwnedSemaphorePermit>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpawnMode {
    Normal,
    Standby,
    CheckIsolation,
}

pub(super) struct StandbyWorker {
    worker_exe: Option<PathBuf>,
    empty_dir: PathBuf,
    cpu_seconds: u64,
    parked: parking_lot::Mutex<VecDeque<ParkedWorker>>,
    spawning: AtomicUsize,
}

impl Drop for StandbyWorker {
    fn drop(&mut self) {
        for worker in self.parked.get_mut().drain(..) {
            worker.cancel.cancel();
        }
    }
}

impl StandbyWorker {
    pub(super) fn new(worker_exe: Option<PathBuf>, empty_dir: PathBuf, cpu_seconds: u64) -> Self {
        Self {
            worker_exe,
            empty_dir,
            cpu_seconds,
            parked: parking_lot::Mutex::new(VecDeque::with_capacity(STANDBY_CAPACITY)),
            spawning: AtomicUsize::new(0),
        }
    }

    pub(super) fn worker_exe(&self) -> Option<&PathBuf> {
        self.worker_exe.as_ref()
    }

    pub(super) fn empty_dir(&self) -> &Path {
        &self.empty_dir
    }

    pub(super) fn replenish_in_background(self: &Arc<Self>) {
        let target = STANDBY_CAPACITY.min(super::worker_slots());
        loop {
            let parked_len = self.parked.lock().len();
            let inflight = self.spawning.load(Ordering::Acquire);
            if parked_len + inflight >= target {
                return;
            }
            if self
                .spawning
                .compare_exchange(inflight, inflight + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }
            let pool = self.clone();
            tokio::spawn(async move {
                let cancel = CancellationToken::new();
                let spawned = spawn_raw(
                    pool.worker_exe.clone(),
                    pool.empty_dir.clone(),
                    pool.cpu_seconds,
                    SpawnMode::Standby,
                    None,
                    cancel.clone(),
                )
                .await;
                let ready = match spawned {
                    Ok((mut pipes, Some(permit_tx))) => {
                        match tokio::time::timeout(Duration::from_secs(15), pipes.read()).await {
                            Ok(Ok(msg)) if msg["op"] == "ready" => Some((pipes, permit_tx)),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                pool.spawning.fetch_sub(1, Ordering::AcqRel);
                if let Some((pipes, permit_tx)) = ready {
                    let mut guard = pool.parked.lock();
                    if guard.len() < target {
                        guard.push_back(ParkedWorker {
                            pipes,
                            cancel,
                            permit_tx,
                        });
                        return;
                    }
                }
                cancel.cancel();
            });
        }
    }

    async fn acquire(
        self: &Arc<Self>,
        permit: OwnedSemaphorePermit,
        run_cancel: CancellationToken,
    ) -> Result<Pipes, Failure> {
        let mut permit = Some(permit);
        loop {
            let taken = self.parked.lock().pop_front();
            let Some(mut worker) = taken else {
                break;
            };
            if matches!(
                worker.pipes.exit.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ) {
                if let Some(p) = permit.take()
                    && let Err(returned) = worker.permit_tx.send(p)
                {
                    permit = Some(returned);
                    worker.cancel.cancel();
                    continue;
                }
                let worker_cancel = worker.cancel;
                tokio::spawn(async move {
                    run_cancel.cancelled().await;
                    worker_cancel.cancel();
                });
                self.replenish_in_background();
                return Ok(worker.pipes);
            }
            worker.cancel.cancel();
        }
        self.replenish_in_background();
        let (pipes, _) = spawn_raw(
            self.worker_exe.clone(),
            self.empty_dir.clone(),
            self.cpu_seconds,
            SpawnMode::Normal,
            permit,
            run_cancel,
        )
        .await?;
        Ok(pipes)
    }
}

async fn spawn_raw(
    worker_exe: Option<PathBuf>,
    empty_dir: PathBuf,
    cpu_seconds: u64,
    mode: SpawnMode,
    permit: Option<OwnedSemaphorePermit>,
    cancel: CancellationToken,
) -> Result<(Pipes, Option<oneshot::Sender<OwnedSemaphorePermit>>), Failure> {
    tokio::fs::create_dir_all(&empty_dir).await?;
    let executable = match worker_exe {
        Some(path) => path,
        None => std::env::current_exe()?,
    };
    let mut cmd = Command::new(executable);
    cmd.arg(ARG)
        .env_clear()
        // mimalloc normally reserves a 1 GiB arena before Rust main. Direct
        // mappings keep each guest allocation inside the OS address-space limit.
        .env(super::worker::ALLOCATOR_OPTION, "1")
        .current_dir(&empty_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if cpu_seconds != CPU_SECONDS {
        cmd.env(CPU_LIMIT_ENV, cpu_seconds.to_string());
    }
    match mode {
        SpawnMode::Standby => {
            cmd.env(READY_SIGNAL_ENV, "1");
        }
        SpawnMode::CheckIsolation => {
            cmd.env(CHECK_ONLY_ENV, "1");
        }
        SpawnMode::Normal => {}
    }
    #[cfg(windows)]
    let profile = {
        let profile = super::windows_profile::Profile::acquire_async()
            .await
            .map_err(Failure::io)?;
        profile.configure(cmd.as_std_mut());
        profile
    };
    let mut child = cmd.spawn()?;
    let (exited, exit) = oneshot::channel();
    let (permit_tx, permit_rx) = if permit.is_none() {
        let (tx, rx) = oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let pipes = Pipes {
        input: child.stdin.take().unwrap(),
        output: child.stdout.take().unwrap(),
        exit,
        cpu_seconds,
        aborted: None,
    };
    tokio::spawn(async move {
        let mut _permit = permit;
        let mut permit_rx = permit_rx;
        #[cfg(windows)]
        let _profile = profile;
        tokio::select! {
            status = child.wait() => {
                if let Ok(status) = status {
                    let _ = exited.send(status);
                }
            }
            _ = cancel.cancelled() => {
                // Claim any permit handed off right before cancellation so the
                // slot stays reserved until the child has actually been reaped.
                if _permit.is_none()
                    && let Some(rx) = permit_rx.as_mut()
                {
                    _permit = rx.try_recv().ok();
                }
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
    });
    Ok((pipes, permit_tx))
}

fn bounded_worker_failure(reply: &mut Value, max_stdout_bytes: usize) -> Failure {
    let mut data = serde_json::Map::new();
    let mut stdout_clamped = false;
    for (key, name) in [
        ("line", "line"),
        ("stdout", "stdout"),
        ("stdout_truncated", "stdout_truncated"),
        ("output_shape", "output_shape"),
        ("preview", "preview"),
        ("data", "details"),
    ] {
        match reply[key].take() {
            Value::Null | Value::Bool(false) => {}
            Value::String(text) if text.is_empty() => {}
            Value::String(text) if key == "stdout" => {
                let (clamped, did_clamp) = clamp_utf8(&text, max_stdout_bytes);
                stdout_clamped |= did_clamp;
                data.insert(name.into(), clamped.into());
            }
            Value::String(text) if key == "preview" => {
                let (clamped, _) = clamp_utf8(&text, HOST_PREVIEW_LIMIT);
                data.insert(name.into(), clamped.into());
            }
            value if key == "data" => match json_byte_len(&value) {
                Ok(len) if len <= HOST_ERROR_DATA_LIMIT => {
                    data.insert(name.into(), value);
                }
                Ok(len) => {
                    data.insert(name.into(), json!({"truncated": true, "bytes": len}));
                }
                Err(_) => {}
            },
            value => {
                data.insert(name.into(), value);
            }
        }
    }
    if stdout_clamped {
        data.insert("stdout_truncated".into(), true.into());
    }
    let code = reply["code"]
        .as_str()
        .map(|s| clamp_utf8(s, 64).0)
        .unwrap_or("script_error");
    let raw_msg = reply["message"].as_str().unwrap_or("worker failed");
    let (message, _) = clamp_utf8(raw_msg, HOST_ERROR_MESSAGE_LIMIT);
    Failure {
        code: code.into(),
        message: message.into(),
        data: data.into(),
    }
}

impl WorkerRun {
    async fn evaluate(
        &self,
        ctx: &BaseCtx,
        dispatch: &CallableDispatch,
        request: Value,
        stack: Vec<String>,
    ) -> Result<Value, Failure> {
        let inspect = request["op"] == "inspect";
        let mut reply = match self.exchange(ctx, dispatch, request, stack).await {
            Ok(reply) => reply,
            Err(err) => {
                self.pipes.lock().await.aborted = Some(err.clone());
                return Err(err);
            }
        };
        if reply["op"] == "failed" {
            return Err(bounded_worker_failure(
                &mut reply,
                self.limits.max_stdout_bytes,
            ));
        }
        if !inspect {
            let value = &reply["value"];
            let bytes = json_byte_len(&value["value"])?;
            if bytes > self.limits.max_output_bytes
                || value["stdout"]
                    .as_str()
                    .is_some_and(|s| s.len() > self.limits.max_stdout_bytes)
            {
                return Err(Failure {
                    code: "resource_limit".into(),
                    message: "worker result exceeds its output budget".into(),
                    data: json!({"output_shape":{"bytes":bytes}}),
                });
            }
        }
        Ok(reply["value"].take())
    }

    async fn exchange(
        &self,
        ctx: &BaseCtx,
        dispatch: &CallableDispatch,
        request: Value,
        stack: Vec<String>,
    ) -> Result<Value, Failure> {
        let inspect = request["op"] == "inspect";
        self.pipes
            .lock()
            .await
            .send(&serde_json::to_vec(&request)?)
            .await?;
        loop {
            let message = self.pipes.lock().await.read().await?;
            match message["op"].as_str() {
                Some("done" | "failed") => return Ok(message),
                Some("calls") if !inspect => {
                    let calls: Vec<(String, Value)> =
                        serde_json::from_value(message["calls"].clone())?;
                    if calls.len() > self.limits.max_calls {
                        return Err(Failure::new(
                            "resource_limit",
                            "batch exceeds root call budget",
                        ));
                    }
                    let batch = message["batch"].as_bool() == Some(true);
                    let open_read = message["open_read"].as_bool() == Some(true);
                    if !batch && calls.len() != 1 {
                        return Err(Failure::new("invalid_arguments", "invalid sequential call"));
                    }
                    let batch_id = batch.then(|| ic_auth_types::Xid::new().to_string());
                    let siblings = Arc::new(Mutex::new(()));
                    let mut jobs = Vec::with_capacity(calls.len());
                    if calls
                        .iter()
                        .any(|(name, args)| name.is_empty() || name.len() > 64 || !args.is_object())
                    {
                        return Err(Failure::new(
                            "invalid_arguments",
                            "every call needs a tool name and a named argument object",
                        ));
                    }
                    let (ids, pre_marked) = match self
                        .journal
                        .start_batch(&calls, &self.effects, self.hooks.as_ref(), batch)
                        .await
                    {
                        Ok(res) => res,
                        Err(err) if err.code == "resource_limit" => {
                            let refused = vec![json!({"error":err}); calls.len()];
                            let reply = results_frame(&refused)?;
                            self.pipes.lock().await.send(&reply).await?;
                            continue;
                        }
                        Err(err) => return Err(err),
                    };
                    for ((name, args), (id, read_only)) in calls.into_iter().zip(ids) {
                        let is_read_file = name.eq_ignore_ascii_case("read_file");
                        let site = CallSite {
                            run: self.clone(),
                            read_for_append: is_read_file && message["for_append"] == true,
                            open_read: is_read_file && open_read,
                            read_only,
                            pre_marked_dispatching: pre_marked && !read_only,
                            batch_id: batch_id.clone(),
                            child_id: id,
                            siblings: siblings.clone(),
                            permit: Default::default(),
                            stack: stack.clone(),
                        };
                        jobs.push(self.child(ctx, dispatch, name, args, site));
                    }
                    let items: Vec<_> = stream::iter(jobs)
                        .buffered(self.limits.max_calls)
                        .collect()
                        .await;
                    let reply = results_frame(&items)?;
                    self.pipes.lock().await.send(&reply).await?;
                }
                _ => {
                    return Err(Failure::new(
                        "protocol_error",
                        "unexpected worker operation",
                    ));
                }
            }
        }
    }

    async fn child(
        &self,
        ctx: &BaseCtx,
        dispatch: &CallableDispatch,
        name: String,
        args: Value,
        site: CallSite,
    ) -> Value {
        let id = site.child_id;
        let result = self.dispatch_child(ctx, dispatch, &name, args, site).await;
        let status = match &result {
            Ok(_) => "completed",
            Err(e)
                if matches!(
                    e.code.as_str(),
                    "scope_denied" | "approval_denied" | "approval_required" | "external_user"
                ) =>
            {
                "denied"
            }
            Err(_) => "failed",
        };
        if let Err(e) = self.journal.status(id, status, false).await {
            return json!({"error":e});
        }
        match result {
            Ok(v) => json!({"value":v}),
            Err(e) => json!({"error":e}),
        }
    }

    fn classify_err(&self, err: &BoxError) -> Failure {
        let message = err.to_string();
        let code = self.hooks.classify_dispatch_error(err).unwrap_or_else(|| {
            if message.contains("action denied:")
                || (message.contains("approval for the") && message.contains("expired:"))
            {
                "approval_denied"
            } else if message.contains("approval_required")
                || message.contains("nobody can")
                || message.contains("requires user approval")
            {
                "approval_required"
            } else if message.contains("external users may only") {
                "scope_denied"
            } else {
                "tool_error"
            }
        });
        Failure::new(code, message)
    }

    async fn dispatch_child(
        &self,
        ctx: &BaseCtx,
        dispatch: &CallableDispatch,
        name: &str,
        args: Value,
        site: CallSite,
    ) -> Result<Value, Failure> {
        let name = name.to_ascii_lowercase();
        if !super::script_callable(&name) {
            return Err(Failure::new(
                "scope_denied",
                format!(
                    "Call {name} outside code_exec. In Python, invoke the target directly with tools[name](**kwargs)."
                ),
            ));
        }
        if !dispatch.permits(ctx, &name) {
            return Err(Failure::new(
                "scope_denied",
                format!(
                    "{name} is not available to this script. If tools_search lists it, load it with tools_select first."
                ),
            ));
        }
        let child = ctx.with_caller(*ctx.caller());
        site.resume_initial(&child)
            .await
            .map_err(|err| Failure::new("scope_denied", err.to_string()))?;
        child.set_state(site.clone());

        if site.open_read
            && let Some(path) = args.get("path").and_then(Value::as_str)
            && let Some(fast_res) = self
                .hooks
                .read_file_for_open(
                    &child,
                    path,
                    site.read_for_append,
                    self.limits.max_bulk_read_bytes,
                )
                .await
        {
            site.release();
            let payload = fast_res.map_err(|err| self.classify_err(&err))?;
            let mut accounting = self.accounting.lock().await;
            let usage = Usage {
                requests: 1,
                ..Default::default()
            };
            accounting.tools.entry(name).or_default().accumulate(&usage);
            return Ok(payload);
        }

        let result = Box::pin(dispatch.call(&child, name.clone(), args)).await;
        site.release();
        let mut output = result.map_err(|err| self.classify_err(&err))?;
        {
            let mut accounting = self.accounting.lock().await;
            accounting.usage.accumulate(&output.usage);
            let mut usage = output.usage.clone();
            usage.requests = 1;
            accounting
                .tools
                .entry(name.clone())
                .or_default()
                .accumulate(&usage);
            for (tool, usage) in &output.tools_usage {
                accounting
                    .tools
                    .entry(tool.clone())
                    .or_default()
                    .accumulate(usage);
            }
            accounting.artifacts.append(&mut output.artifacts);
        }
        let error = &output.output["error"];
        if output.is_error == Some(true) || !error.is_null() {
            let mut data =
                json!({"details":error.get("data"),"partial_result":output.output.get("result")});
            for (key, value) in [
                ("hint", error.get("hint").or(output.output.get("hint"))),
                ("parameters", output.output.get("parameters")),
            ] {
                if let Some(value) = value {
                    data[key] = value.clone();
                }
            }
            if name == anda_engine::extension::fs::ApplyPatchTool::NAME
                && let Some(changes) = output.output.get("changes")
            {
                data["changes"] = changes.clone();
            }
            return Err(Failure {
                code: error["code"].as_str().unwrap_or("tool_error").into(),
                message: error["message"]
                    .as_str()
                    .or_else(|| error.as_str())
                    .or_else(|| output.output.as_str())
                    .unwrap_or("tool failed")
                    .into(),
                data,
            });
        }
        if name.starts_with("script__") {
            Ok(output.output["result"].take())
        } else {
            Ok(output.output)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyHooks;
    impl CodeModeHooks for DummyHooks {
        fn live_request_meta(&self, _: &BaseCtx) -> RequestMeta {
            RequestMeta::default()
        }
        fn is_external_user(&self, _: &BaseCtx) -> bool {
            false
        }
        fn may_persist_receipts(&self, _: &BaseCtx) -> bool {
            true
        }
        fn is_tool_visible(&self, _: &BaseCtx, _: &str) -> bool {
            true
        }
        fn is_tool_deferred(&self, _: &BaseCtx, _: &str) -> bool {
            false
        }
        fn proxied_tool_name(&self, _: &str, _: &Value) -> Option<String> {
            None
        }
        fn resolve_workspace<'a>(
            &'a self,
            _: &'a BaseCtx,
            _: &'a RequestMeta,
            default_workspace: &'a Path,
        ) -> anda_core::BoxFut<'a, Result<PathBuf, BoxError>> {
            Box::pin(async move { Ok(default_workspace.to_path_buf()) })
        }
        fn approve_script_change<'a>(
            &'a self,
            _: &'a BaseCtx,
            _: &'a str,
            _: &'a str,
            _: Option<&'a str>,
            _: Option<&'a str>,
        ) -> anda_core::BoxFut<'a, Result<(), BoxError>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[test]
    fn a_result_over_the_batch_limit_fails_alone() {
        let large = "x".repeat(5 * 1024 * 1024);
        let items = [
            json!({"value":large}),
            json!({"value":large}),
            json!({"value":"small"}),
        ];
        let frame = results_frame(&items).unwrap();
        assert!(frame.len() <= FRAME_LIMIT);
        let frame: Value = serde_json::from_slice(&frame).unwrap();
        assert_eq!(frame["items"][0], items[0]);
        assert_eq!(frame["items"][1]["error"]["code"], "resource_limit");
        assert_eq!(frame["items"][2], items[2]);
    }

    #[tokio::test]
    async fn a_journal_keeps_the_last_state_of_each_call() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("42/run.json");
        let journal = Journal {
            path: Some(path.clone()),
            max_calls: 128,
            record: Mutex::new(RecordState {
                record: Record {
                    run_id: "run".into(),
                    conversation_id: 42,
                    caller: "owner".into(),
                    route: Value::Null,
                    outer_call_id: None,
                    calls: Vec::new(),
                    revision: None,
                },
                log: None,
                dir_synced: false,
                pending_lines: Vec::new(),
            }),
        };
        let effects: ToolEffects = Arc::new(|name, _| match name {
            "read" => ToolEffect::ReadOnly,
            _ => ToolEffect::Undeclared,
        });
        let hooks = DummyHooks;
        let call = |name: &str| (name.to_string(), json!({"id":1}));
        journal
            .start_batch(&[call("read")], &effects, &hooks, false)
            .await
            .unwrap();
        journal.status(1, "completed", false).await.unwrap();
        assert!(!path.exists());

        let (ids, pre_marked) = journal
            .start_batch(
                &[call("send"), call("read"), call("save")],
                &effects,
                &hooks,
                false,
            )
            .await
            .unwrap();
        assert!(!pre_marked);
        let ids: Vec<u32> = ids.into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, [2, 3, 4]);
        for (id, status) in [(2, "dispatching"), (2, "completed"), (4, "dispatching")] {
            journal
                .status(id, status, status == "dispatching")
                .await
                .unwrap();
        }
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(b"\n{\"child_id\":4,\"tool\":\"sa");
        let mut record = Record::parse(&bytes).unwrap();
        record.reconcile();
        let states: Vec<_> = record
            .calls
            .iter()
            .map(|call| (call.child_id, call.tool.as_str(), call.status.as_str()))
            .collect();
        assert_eq!(
            states,
            [(2, "send", "completed"), (4, "save", "outcome_unknown")]
        );
    }

    #[tokio::test]
    async fn pre_marked_batch_persists_dispatching_in_one_write_and_tracks_approval_resume() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("99/run.json");
        let journal = Arc::new(Journal {
            path: Some(path.clone()),
            max_calls: 128,
            record: Mutex::new(RecordState {
                record: Record {
                    run_id: "run".into(),
                    conversation_id: 99,
                    caller: "owner".into(),
                    route: Value::Null,
                    outer_call_id: None,
                    calls: Vec::new(),
                    revision: None,
                },
                log: None,
                dir_synced: false,
                pending_lines: Vec::new(),
            }),
        });
        let effects: ToolEffects = Arc::new(|_, _| ToolEffect::Mutating);
        let hooks = DummyHooks;
        let call = |name: &str| (name.to_string(), json!({"id":1}));
        let (ids, pre_marked) = journal
            .start_batch(&[call("send"), call("save")], &effects, &hooks, true)
            .await
            .unwrap();
        assert!(pre_marked);
        assert_eq!(ids, [(1, false), (2, false)]);
        // Both calls started directly in `"dispatching"` without an extra `"prepared"` write.
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 3, "{text}");
        assert!(!text.contains("\"prepared\""), "{text}");

        // Simulate interactive approval card reverting child 2 to `"prepared"` and then resuming.
        journal.status(2, "prepared", false).await.unwrap();
        journal.status(2, "dispatching", true).await.unwrap();
        let mut record = Record::parse(&std::fs::read(&path).unwrap()).unwrap();
        record.reconcile();
        assert!(record.needs_reconciling());
        assert_eq!(record.calls[1].status, "outcome_unknown");
    }

    #[test]
    fn bounded_worker_failure_clamps_oversized_fields() {
        let mut reply = json!({
            "op": "failed",
            "code": "script_error",
            "message": "m".repeat(10_000),
            "stdout": "s".repeat(10_000),
            "preview": "p".repeat(20_000),
            "data": {"blob": "d".repeat(600_000)},
        });
        let failure = bounded_worker_failure(&mut reply, 4096);
        assert_eq!(failure.message.len(), HOST_ERROR_MESSAGE_LIMIT);
        assert_eq!(failure.data["stdout"].as_str().unwrap().len(), 4096);
        assert_eq!(failure.data["stdout_truncated"], true);
        assert_eq!(
            failure.data["preview"].as_str().unwrap().len(),
            HOST_PREVIEW_LIMIT
        );
        assert_eq!(failure.data["details"]["truncated"], true);
    }
}
