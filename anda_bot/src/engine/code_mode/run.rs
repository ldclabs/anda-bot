use super::{
    CodeMode, Failure, ToolEffects, route,
    worker::{ARG, CPU_SECONDS, FRAME_LIMIT, OUTPUT_LIMIT, SOURCE_LIMIT, STDOUT_LIMIT},
};
use crate::{
    engine::{action::live_request_meta, agent::memory_policy::MemoryPolicy},
    util::{
        fs::write_file_atomically,
        request_meta::{keys, request_meta_extra_as},
    },
};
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
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{ChildStdin, ChildStdout, Command},
    sync::{Mutex, OwnedSemaphorePermit, oneshot},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Serialize, Deserialize)]
struct Receipt {
    child_id: u32,
    tool: String,
    status: String,
    argument_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    /// The tool declares that this call changes nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    read_only: bool,
}
/// A run's journal is this record on the first line and then a line for each
/// new state of a [`Receipt`]. Earlier releases rewrote the record, with every
/// receipt in it, instead.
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

/// A root run waits this long for a worker. A nested run fails at once,
/// because its own ancestors may hold every worker.
#[cfg(not(test))]
const SLOT_WAIT: Duration = Duration::from_secs(30);
#[cfg(test)]
const SLOT_WAIT: Duration = Duration::from_millis(300);

struct Journal {
    path: Option<PathBuf>,
    record: Mutex<RecordState>,
    digest_key: [u8; 48],
}
struct RecordState {
    record: Record,
    /// The journal, once a call that may change something was prepared.
    log: Option<tokio::fs::File>,
    synced: bool,
}
impl Journal {
    /// Appends the receipts' states. A stop or restart finds them from here
    /// on; `sync` makes them survive a power loss as well.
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
            // Renamed into place, a journal always has its record.
            write_file_atomically(path, &serde_json::to_vec(&record)?, false)
                .await
                .map_err(Failure::io)?;
            state.log = Some(
                tokio::fs::OpenOptions::new()
                    .append(true)
                    .open(path)
                    .await?,
            );
        }
        let log = state.log.as_mut().expect("the journal was opened above");
        let mut lines = Vec::new();
        for receipt in receipts {
            // A line break first keeps a line that failed halfway apart.
            lines.push(b'\n');
            serde_json::to_writer(&mut lines, receipt)?;
        }
        log.write_all(&lines).await?;
        log.flush().await?;
        if sync {
            log.sync_data().await?;
            if !state.synced {
                // The directory entry of a new file is separate.
                #[cfg(unix)]
                tokio::fs::File::open(parent).await?.sync_all().await?;
                state.synced = true;
            }
        }
        Ok(())
    }
    async fn start_batch(
        &self,
        calls: &[(String, Value)],
        effects: &ToolEffects,
    ) -> Result<Vec<u32>, Failure> {
        let mut state = self.record.lock().await;
        if state.record.calls.len() + calls.len() > 128 {
            return Err(Failure::new(
                "resource_limit",
                "a script may make 128 tool calls; this one did not run",
            ));
        }
        let mut ids = Vec::with_capacity(calls.len());
        for (name, args) in calls {
            let id = state.record.calls.len() as u32 + 1;
            let mut canonical = args.clone();
            canonical.sort_all_objects();
            let mut bytes = self.digest_key.to_vec();
            serde_json::to_writer(&mut bytes, &(name, canonical))?;
            let argument_digest = crate::engine::app_protocol::hash(&bytes);
            let target = if name.eq_ignore_ascii_case("send_im_message") {
                let mut bytes = self.digest_key.to_vec();
                serde_json::to_writer(
                    &mut bytes,
                    &(&args["channel"], &args["recipient"], &args["thread"]),
                )?;
                Some(crate::engine::app_protocol::hash(&bytes)[..16].to_owned())
            } else {
                None
            };
            state.record.calls.push(Receipt {
                child_id: id,
                tool: name.clone(),
                status: "prepared".into(),
                argument_digest,
                target,
                read_only: effects(name, args) == ToolEffect::ReadOnly,
            });
            ids.push(id);
        }
        let prepared: Vec<_> = state.record.calls[state.record.calls.len() - calls.len()..]
            .iter()
            .filter(|call| !call.read_only)
            .cloned()
            .collect();
        if !prepared.is_empty() {
            self.append(&mut state, &prepared, false).await?;
        }
        Ok(ids)
    }
    async fn status(&self, id: u32, status: &str) -> Result<(), Failure> {
        let mut state = self.record.lock().await;
        let Some(call) = state.record.calls.get_mut(id.saturating_sub(1) as usize) else {
            return Ok(());
        };
        call.status = status.into();
        // A call that changes nothing needs no receipt.
        if call.read_only {
            return Ok(());
        }
        let receipt = call.clone();
        // The intent is on disk before the tool runs. Losing the outcome only
        // turns it into an unknown one.
        self.append(&mut state, &[receipt], status == "dispatching")
            .await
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
    /// Why the worker closed its pipe.
    async fn exited(&mut self, err: std::io::Error) -> Failure {
        let status = tokio::time::timeout(Duration::from_secs(2), &mut self.exit)
            .await
            .ok()
            .and_then(Result::ok);
        match status {
            Some(status) => exit_failure(status),
            None => Failure::new("worker_exited", format!("worker closed its pipe: {err}")),
        }
    }
}

/// A worker that reaches a limit in native code dies without a report.
fn exit_failure(status: ExitStatus) -> Failure {
    #[cfg(unix)]
    let (cpu, memory) = {
        use std::os::unix::process::ExitStatusExt;
        let signal = status.signal();
        (signal == Some(libc::SIGXCPU), signal == Some(libc::SIGABRT))
    };
    // The job object ends the process with ERROR_NOT_ENOUGH_QUOTA. Rust
    // aborts through __fastfail when an allocation fails.
    #[cfg(windows)]
    let (cpu, memory) = (
        status.code() == Some(1816),
        status.code() == Some(0xC000_0409_u32 as i32),
    );
    let lost = "What it printed is lost. Calls that completed took effect";
    if cpu {
        Failure::new(
            "resource_limit",
            format!("the script used up its {CPU_SECONDS} s of CPU time. {lost}"),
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

/// One frame with every result. A result that no longer fits becomes an error
/// of its own, so the script keeps the others.
fn results_frame(items: &[Value]) -> Result<Vec<u8>, Failure> {
    // Leaves room for each item to become such an error.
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
    lanes: Arc<tokio::sync::Semaphore>,
    pipes: Arc<Mutex<Pipes>>,
    journal: Arc<Journal>,
    effects: ToolEffects,
    accounting: Arc<Mutex<Accounting>>,
}
#[derive(Clone)]
pub(crate) struct CallSite {
    run: WorkerRun,
    /// Read the existing contents from the same roots as write_file.
    pub(crate) read_for_append: bool,
    pub(crate) batch_id: Option<String>,
    pub(crate) child_id: u32,
    siblings: Arc<Mutex<()>>,
    permit: Arc<parking_lot::Mutex<Option<OwnedSemaphorePermit>>>,
    stack: Vec<String>,
}
impl CallSite {
    pub(crate) fn is_direct(&self, ctx: &BaseCtx) -> bool {
        self.run.agent == ctx.agent
    }

    pub(crate) fn root_id(&self) -> &str {
        &self.run.id
    }
    pub(crate) fn release(&self) {
        self.permit.lock().take();
    }
    pub(crate) async fn resume(&self, ctx: &BaseCtx) -> Result<(), BoxError> {
        let permit = self.run.lanes.clone().acquire_owned().await?;
        if self.run.owner != *ctx.caller() || self.run.route != route(&live_request_meta(ctx)) {
            return Err("script request identity or route changed".into());
        }
        *self.permit.lock() = Some(permit);
        self.mark("dispatching").await
    }
    pub(crate) async fn mark(&self, status: &str) -> Result<(), BoxError> {
        self.run
            .journal
            .status(self.child_id, status)
            .await
            .map_err(|e| e.message.into())
    }
}

impl CodeMode {
    /// Check the actual worker image and OS policy before advertising tools.
    pub(crate) async fn verify_platform(&self) -> Result<(), BoxError> {
        let sentinel = tempfile::NamedTempFile::new()?;
        let cancel = CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        let permit = self.slots.clone().acquire_owned().await?;
        let check = async {
            let mut pipes = spawn(permit, cancel).await?;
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
        request: Value,
    ) -> Result<ToolOutput<Value>, Failure> {
        let source = request["source"].as_str().unwrap_or_default();
        if source.trim().is_empty() || source.len() > SOURCE_LIMIT {
            return Err(Failure::new(
                "invalid_source",
                "provide 1..65536 bytes of Python",
            ));
        }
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
            tokio::time::timeout(SLOT_WAIT, self.slots.clone().acquire_owned())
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
        let meta = live_request_meta(ctx);
        let conv = request_meta_extra_as::<u64>(&meta, keys::CONVERSATION).unwrap_or_default();
        let id = ic_auth_types::Xid::new().to_string();
        let path =
            (request["op"] != "inspect" && conv > 0 && MemoryPolicy::current(ctx).may_write())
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
                    digest_key: self.digest_key,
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
                        synced: false,
                    }),
                })
            });
        let pipes = self.standby.acquire(permit, cancel.clone()).await?;
        let lanes = site
            .as_ref()
            .map(|s| s.run.lanes.clone())
            .unwrap_or_else(|| Arc::new(tokio::sync::Semaphore::new(4)));
        let root_id = site.as_ref().map(|s| s.run.id.clone()).unwrap_or(id);
        let run = WorkerRun {
            id: root_id,
            agent: ctx.agent.clone(),
            owner: *ctx.caller(),
            route: route(&meta),
            lanes,
            pipes: Arc::new(Mutex::new(pipes)),
            journal,
            effects: self.effects.clone(),
            accounting: Default::default(),
        };
        // The conversation's own run counts as running until it returns, so a
        // stop that drops it can report its receipts.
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
            // Release the append handle before retiring or removing the file.
            run.journal.close().await;
        }
        if site.is_none()
            && let Some(path) = &run.journal.path
        {
            match &owned {
                // The conversation writer retires the journal only after
                // the outer result is durable.
                Some(done) => done.returned(path, dispatch.call_id.clone()),
                // A subagent's result reaches its own runner, never this
                // conversation's history, so its receipts close with the run.
                None => remove_receipt(path.clone()).await,
            }
        }
        Ok(output)
    }

    pub(crate) async fn prepare_recovery(
        &self,
        ctx: &BaseCtx,
        meta: &RequestMeta,
        conversation: &Conversation,
    ) -> bool {
        ctx.set_state(FinishedRuns::new(&ctx.agent));
        // The replay history drops unanswered calls. Read the saved messages
        // so recovery can still match the original call IDs.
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

    pub(super) async fn recovery(
        &self,
        ctx: &BaseCtx,
        meta: &RequestMeta,
        conv: u64,
        history: &[Message],
    ) -> Result<Option<String>, BoxError> {
        if !MemoryPolicy::current(ctx).may_write() {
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
                        || crate::util::proxied_tool_call(name, args)
                            .is_some_and(|call| is_script(&call.name.to_ascii_lowercase())) =>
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
        let mut entries = match tokio::fs::read_dir(path).await {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut summaries = Vec::new();
        while let Some(e) = entries.next_entry().await? {
            if e.path().extension().is_none_or(|v| v != "json") || !e.file_type().await?.is_file() {
                continue;
            }
            let mut rec = Record::parse(&tokio::fs::read(e.path()).await?)?;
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
                remove_receipt(e.path()).await;
                continue;
            }
            rec.reconcile();
            if !rec.needs_reconciling() {
                remove_receipt(e.path()).await;
                continue;
            }
            summaries.push(rec.summary());
            if let Some(done) = ctx.get_state::<FinishedRuns>() {
                done.track(e.path(), RunCompletion::UserReply);
            }
            if summaries.len() >= 16 {
                break;
            }
        }
        if summaries.is_empty() {
            return Ok(None);
        }
        Ok(Some(interrupted_note(&summaries)))
    }
}
/// Runs the conversation writer retires once their result is durable. Only
/// the agent that owns the conversation writes results to its history.
#[derive(Clone)]
pub(crate) struct FinishedRuns {
    agent: Arc<str>,
    runs: Arc<parking_lot::Mutex<Vec<FinishedRun>>>,
}
struct FinishedRun {
    path: PathBuf,
    completion: RunCompletion,
}
enum RunCompletion {
    /// The run has not returned. A stop drops it.
    Running,
    /// The run returned its output for this call.
    ToolResult(Option<String>),
    /// Recovery or a stop reported the run; the user's reply settles it.
    UserReply,
}
impl FinishedRuns {
    pub(crate) fn new(agent: &str) -> Self {
        Self {
            agent: agent.into(),
            runs: Default::default(),
        }
    }
    fn track(&self, path: PathBuf, completion: RunCompletion) {
        self.runs.lock().push(FinishedRun { path, completion });
    }
    #[cfg(test)]
    pub(crate) fn running(&self, path: PathBuf) {
        self.track(path, RunCompletion::Running);
    }
    #[cfg(test)]
    pub(super) fn tracked_len(&self) -> usize {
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
    /// A stop drops running scripts, and the engine discards results it has
    /// not recorded yet. It answers their calls without the children's
    /// outcomes, so this returns a note on the runs that leave the user
    /// something to check.
    pub(crate) async fn report_interrupted(&self, history: &[Message]) -> Option<String> {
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
            // A run that made no tool calls never wrote its journal.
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
    pub(crate) async fn acknowledge(&self, messages: &[Value], user_replied: bool) {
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

/// Root runs name their journal after the run.
fn run_id(path: &Path) -> &str {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
}

async fn remove_receipt(path: PathBuf) {
    if let Err(err) = tokio::fs::remove_file(path).await
        && err.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("retiring Code Mode run: {err}");
    }
}

const HOLD_PENDING_REPORT: u8 = 0;
const HOLD_WAITING_FOR_REPLY: u8 = 1;
const HOLD_RELEASED: u8 = 2;

#[derive(Clone)]
pub(crate) struct RecoveryHold(Arc<RecoveryReport>);

struct RecoveryReport {
    note: String,
    status: std::sync::atomic::AtomicU8,
}

impl RecoveryHold {
    pub(crate) fn new(note: String) -> Self {
        Self(Arc::new(RecoveryReport {
            note,
            status: std::sync::atomic::AtomicU8::new(HOLD_PENDING_REPORT),
        }))
    }
    pub(crate) fn pending_report(&self) -> Option<&str> {
        (self.0.status.load(std::sync::atomic::Ordering::Acquire) == HOLD_PENDING_REPORT)
            .then_some(&self.0.note)
    }
    pub(crate) fn waiting(&self) -> bool {
        self.0.status.load(std::sync::atomic::Ordering::Acquire) != HOLD_RELEASED
    }
    pub(crate) fn report_delivered(&self) {
        let _ = self.0.status.compare_exchange(
            HOLD_PENDING_REPORT,
            HOLD_WAITING_FOR_REPLY,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        );
    }
    pub(crate) fn user_replied(&self) {
        let _ = self.0.status.compare_exchange(
            HOLD_WAITING_FOR_REPLY,
            HOLD_RELEASED,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        );
    }
}

#[derive(Default)]
pub(super) struct StandbyWorker {
    parked: parking_lot::Mutex<Option<(Pipes, CancellationToken)>>,
    spawning: std::sync::atomic::AtomicBool,
}

impl Drop for StandbyWorker {
    fn drop(&mut self) {
        if let Some((_, cancel)) = self.parked.get_mut().take() {
            cancel.cancel();
        }
    }
}

impl StandbyWorker {
    pub(super) fn replenish_in_background(self: &Arc<Self>) {
        if self.parked.lock().is_some()
            || self
                .spawning
                .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        let pool = self.clone();
        tokio::spawn(async move {
            let cancel = CancellationToken::new();
            let spawned = spawn_raw(None, cancel.clone()).await;
            pool.spawning
                .store(false, std::sync::atomic::Ordering::Release);
            if let Ok(pipes) = spawned {
                let mut guard = pool.parked.lock();
                if guard.is_none() {
                    *guard = Some((pipes, cancel));
                } else {
                    cancel.cancel();
                }
            }
        });
    }

    async fn acquire(
        self: &Arc<Self>,
        permit: OwnedSemaphorePermit,
        run_cancel: CancellationToken,
    ) -> Result<Pipes, Failure> {
        let taken = self.parked.lock().take();
        self.replenish_in_background();
        if let Some((mut pipes, worker_cancel)) = taken {
            if matches!(
                pipes.exit.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ) {
                tokio::spawn(async move {
                    let _permit = permit;
                    run_cancel.cancelled().await;
                    worker_cancel.cancel();
                });
                return Ok(pipes);
            }
            worker_cancel.cancel();
        }
        spawn(permit, run_cancel).await
    }
}

async fn spawn(permit: OwnedSemaphorePermit, cancel: CancellationToken) -> Result<Pipes, Failure> {
    spawn_raw(Some(permit), cancel).await
}

async fn spawn_raw(
    permit: Option<OwnedSemaphorePermit>,
    cancel: CancellationToken,
) -> Result<Pipes, Failure> {
    let empty = tempfile::tempdir()?;
    let executable = std::env::current_exe()?;
    // Cargo builds anda alongside the integration tests. Unit test harnesses
    // live in deps/ or, since Cargo 1.100, in build/<package>/<hash>/out/.
    #[cfg(test)]
    let executable = {
        let profile = executable
            .ancestors()
            .find(|dir| dir.ends_with("deps") || dir.ends_with("build"))
            .and_then(|dir| dir.parent())
            .ok_or_else(|| Failure::io("could not locate the Cargo profile directory"))?;
        let name = format!("anda{}", std::env::consts::EXE_SUFFIX);
        let adjacent = profile.join(&name);
        if adjacent.is_file() {
            adjacent
        } else {
            let target = std::env::var_os("CARGO_TARGET_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target"));
            target.join(profile.file_name().unwrap()).join(name)
        }
    };
    let mut cmd = Command::new(executable);
    cmd.arg(ARG)
        .env_clear()
        // mimalloc normally reserves a 1 GiB arena before Rust main. Direct
        // mappings keep each guest allocation inside the OS address-space limit.
        .env(super::worker::ALLOCATOR_OPTION, "1")
        .current_dir(empty.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    let profile = {
        let profile = super::windows_profile::Profile::create().map_err(Failure::io)?;
        profile.configure(cmd.as_std_mut());
        profile
    };
    let mut child = cmd.spawn()?;
    let (exited, exit) = oneshot::channel();
    let pipes = Pipes {
        input: child.stdin.take().unwrap(),
        output: child.stdout.take().unwrap(),
        exit,
        aborted: None,
    };
    tokio::spawn(async move {
        let _empty = empty;
        let _permit = permit;
        #[cfg(windows)]
        let _profile = profile;
        tokio::select! {
            status = child.wait() => {
                if let Ok(status) = status {
                    let _ = exited.send(status);
                }
            }
            _ = cancel.cancelled() => {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
    });
    Ok(pipes)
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
        let reply = match self.exchange(ctx, dispatch, request, stack).await {
            Ok(reply) => reply,
            Err(err) => {
                // A nested invocation shares the pipe with its parent. If
                // the host stopped mid-exchange, the worker is still waiting
                // for a reply to that invocation and cannot resume its parent.
                self.pipes.lock().await.aborted = Some(err.clone());
                return Err(err);
            }
        };
        if reply["op"] == "failed" {
            // What the script got done: its output, the line it stopped at and
            // the beginning of a result over the limit.
            let mut data = serde_json::Map::new();
            for (key, name) in [
                ("line", "line"),
                ("stdout", "stdout"),
                ("stdout_truncated", "stdout_truncated"),
                ("output_shape", "output_shape"),
                ("preview", "preview"),
                ("data", "details"),
            ] {
                match &reply[key] {
                    Value::Null | Value::Bool(false) => {}
                    Value::String(text) if text.is_empty() => {}
                    value => {
                        data.insert(name.into(), value.clone());
                    }
                }
            }
            return Err(Failure {
                code: reply["code"].as_str().unwrap_or("script_error").into(),
                message: reply["message"].as_str().unwrap_or("worker failed").into(),
                data: data.into(),
            });
        }
        let value = &reply["value"];
        if !inspect {
            let bytes = serde_json::to_vec(&value["value"])?.len();
            if bytes > OUTPUT_LIMIT
                || value["stdout"]
                    .as_str()
                    .is_some_and(|s| s.len() > STDOUT_LIMIT)
            {
                return Err(Failure {
                    code: "resource_limit".into(),
                    message: "worker result exceeds its output budget".into(),
                    data: json!({"output_shape":{"bytes":bytes}}),
                });
            }
        }
        Ok(value.clone())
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
                    if calls.len() > 128 {
                        return Err(Failure::new(
                            "resource_limit",
                            "batch exceeds root call budget",
                        ));
                    }
                    let batch = message["batch"].as_bool() == Some(true);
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
                    let ids = match self.journal.start_batch(&calls, &self.effects).await {
                        Ok(ids) => ids,
                        // The script can still return what it has.
                        Err(err) if err.code == "resource_limit" => {
                            let refused = vec![json!({"error":err}); calls.len()];
                            let reply = results_frame(&refused)?;
                            self.pipes.lock().await.send(&reply).await?;
                            continue;
                        }
                        Err(err) => return Err(err),
                    };
                    for ((name, args), id) in calls.into_iter().zip(ids) {
                        let site = CallSite {
                            run: self.clone(),
                            read_for_append: name == "read_file" && message["for_append"] == true,
                            batch_id: batch_id.clone(),
                            child_id: id,
                            siblings: siblings.clone(),
                            permit: Default::default(),
                            stack: stack.clone(),
                        };
                        jobs.push(self.child(ctx, dispatch, name, args, site));
                    }
                    // Poll all approvals. Each call separately takes one of the four
                    // execution permits and releases it while a card is waiting.
                    let items: Vec<_> = stream::iter(jobs).buffered(128).collect().await;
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
        if let Err(e) = self.journal.status(id, status).await {
            return json!({"error":e});
        }
        match result {
            Ok(v) => json!({"value":v}),
            Err(e) => json!({"error":e}),
        }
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
        site.resume(&child)
            .await
            .map_err(|err| Failure::new("scope_denied", err.to_string()))?;
        child.set_state(site.clone());
        let result = Box::pin(dispatch.call(&child, name.clone(), args)).await;
        // Background work may keep a context clone alive after the tool has
        // returned. The execution lane belongs to this dispatch only.
        site.release();
        let mut output = result.map_err(|err| {
            let message = err.to_string();
            let code = if message.contains("action denied:")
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
            };
            Failure::new(code, message)
        })?;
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
            // The engine answers wrong arguments with the tool's `parameters`,
            // or with a hint how to look up a large schema.
            for (key, value) in [
                ("hint", error.get("hint").or(output.output.get("hint"))),
                ("parameters", output.output.get("parameters")),
            ] {
                if let Some(value) = value {
                    data[key] = value.clone();
                }
            }
            // A multi-file patch can fail after earlier writes committed.
            // Preserve each path's applied flag without echoing the full diff.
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
            digest_key: [1; 48],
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
                synced: false,
            }),
        };
        let effects: ToolEffects = Arc::new(|name, _| match name {
            "read" => ToolEffect::ReadOnly,
            _ => ToolEffect::Undeclared,
        });
        let call = |name: &str| (name.to_string(), json!({"id":1}));
        journal
            .start_batch(&[call("read")], &effects)
            .await
            .unwrap();
        journal.status(1, "completed").await.unwrap();
        assert!(!path.exists());

        let ids = journal
            .start_batch(&[call("send"), call("read"), call("save")], &effects)
            .await
            .unwrap();
        assert_eq!(ids, [2, 3, 4]);
        for (id, status) in [(2, "dispatching"), (2, "completed"), (4, "dispatching")] {
            journal.status(id, status).await.unwrap();
        }
        let mut bytes = std::fs::read(&path).unwrap();
        // A power loss can cut the last line short.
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
}
