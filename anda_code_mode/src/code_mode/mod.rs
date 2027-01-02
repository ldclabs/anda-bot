//! Python composition and an owner/workspace-scoped library of named tools.
pub mod library;
mod math;
mod native_csv;
mod native_ext;
mod native_hash;
mod native_json;
mod run;
mod sandbox;
#[cfg(windows)]
pub mod windows_profile;
pub mod worker;

use anda_core::{
    BoxError, BoxFut, FunctionDefinition, Principal, RequestMeta, Resource, StateFeatures, Tool,
    ToolEffect, ToolGroupInfo, ToolInput, ToolOutput, ToolProvider,
};
use anda_engine::context::{
    AgentCtx, BaseCtx, RequestCatalog, RequestToolCatalog, TOOLS_CALL_NAME, TOOLS_GROUPS_NAME,
    TOOLS_SEARCH_NAME, TOOLS_SELECT_NAME,
};
use anda_engine::engine::EngineRef;
use library::{Declaration, Library};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::sync::{Mutex, Semaphore};

pub const EXEC: &str = "code_exec";
pub const REGISTER: &str = "code_register";
pub const LIST: &str = "code_list";
pub use run::{CallSite, FinishedRuns, RecoveryHold};

/// Per-script execution budgets enforced by the worker and host runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeModeLimits {
    pub cpu_seconds: u64,
    pub max_calls: usize,
    pub max_output_bytes: usize,
    pub max_stdout_bytes: usize,
    pub max_bulk_read_bytes: usize,
}

impl Default for CodeModeLimits {
    fn default() -> Self {
        Self {
            cpu_seconds: worker::CPU_SECONDS,
            max_calls: 128,
            max_output_bytes: worker::OUTPUT_LIMIT,
            max_stdout_bytes: worker::STDOUT_LIMIT,
            max_bulk_read_bytes: 4 * 1024 * 1024,
        }
    }
}

impl CodeModeLimits {
    pub(crate) fn as_json(self) -> Value {
        json!({
            "cpu_seconds": self.cpu_seconds,
            "max_calls": self.max_calls,
            "max_output_bytes": self.max_output_bytes,
            "max_stdout_bytes": self.max_stdout_bytes,
        })
    }
}

/// Host policy and workspace callbacks supplied by the embedding application.
pub trait CodeModeHooks: Send + Sync + 'static {
    fn live_request_meta(&self, ctx: &BaseCtx) -> RequestMeta;
    fn is_external_user(&self, ctx: &BaseCtx) -> bool;
    fn may_persist_receipts(&self, ctx: &BaseCtx) -> bool;
    fn is_tool_visible(&self, ctx: &BaseCtx, name: &str) -> bool;
    fn is_tool_deferred(&self, ctx: &BaseCtx, name: &str) -> bool;
    fn proxied_tool_name(&self, name: &str, args: &Value) -> Option<String>;
    fn resolve_workspace<'a>(
        &'a self,
        ctx: &'a BaseCtx,
        meta: &'a RequestMeta,
        default_workspace: &'a Path,
    ) -> BoxFut<'a, Result<PathBuf, BoxError>>;
    fn approve_script_change<'a>(
        &'a self,
        ctx: &'a BaseCtx,
        name: &'a str,
        action: &'a str,
        revision: Option<&'a str>,
        source: Option<&'a str>,
    ) -> BoxFut<'a, Result<(), BoxError>>;

    /// Optional host-specific Python return-shape hint for [`RequestCatalog::interface`].
    fn tool_output_hint(&self, name: &str) -> Option<&'static str> {
        let _ = name;
        None
    }

    /// Optional compact target label persisted on mutating run receipts.
    fn receipt_target(&self, tool: &str, args: &Value) -> Option<String> {
        let _ = (tool, args);
        None
    }

    /// Optional structured error code classification for host tool errors.
    fn classify_dispatch_error(&self, err: &BoxError) -> Option<&'static str> {
        let _ = err;
        None
    }

    /// Optional single-frame file read backing Python `open()` and `pathlib.Path`
    /// under the host's workspace and secret-protection rules. Returning `None`
    /// falls back to line-paged `read_file` tool calls.
    fn read_file_for_open<'a>(
        &'a self,
        ctx: &'a BaseCtx,
        path: &'a str,
        for_append: bool,
        max_bytes: usize,
    ) -> BoxFut<'a, Option<Result<Value, BoxError>>> {
        let _ = (ctx, path, for_append, max_bytes);
        Box::pin(async { None })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Failure {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub data: Value,
}
impl Failure {
    fn new(code: &str, msg: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: msg.into(),
            data: Value::Null,
        }
    }
    fn io(e: impl std::fmt::Display) -> Self {
        Self::new("storage_error", e.to_string())
    }
    fn output(self) -> ToolOutput<Value> {
        ToolOutput {
            output: json!({"error":self}),
            is_error: Some(true),
            ..Default::default()
        }
    }
}
impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Self {
        Self::io(e)
    }
}
impl From<serde_json::Error> for Failure {
    fn from(e: serde_json::Error) -> Self {
        Self::new("invalid_arguments", e.to_string())
    }
}

/// What a call to the named tool declares it does to state.
pub type ToolEffects = Arc<dyn Fn(&str, &Value) -> ToolEffect + Send + Sync>;

/// Effects as the engine's registered tools and providers declare them.
pub fn engine_effects(engine: Arc<EngineRef>, owner: Principal) -> ToolEffects {
    let cached: OnceLock<AgentCtx> = OnceLock::new();
    Arc::new(move |name, args| {
        if let Some(ctx) = cached.get() {
            return ctx.tool_effect(name, args);
        }
        let Some(ctx) = engine.get().and_then(|engine| {
            let agent = engine.default_agent();
            engine
                .ctx_with(owner, &agent, &agent, RequestMeta::default())
                .ok()
        }) else {
            return ToolEffect::Undeclared;
        };
        let effect = ctx.tool_effect(name, args);
        let _ = cached.set(ctx);
        effect
    })
}

#[derive(Clone)]
pub struct CodeMode {
    home: PathBuf,
    hooks: Arc<dyn CodeModeHooks>,
    workspace: PathBuf,
    owner: Principal,
    libraries: Arc<Mutex<HashMap<String, Arc<Library>>>>,
    pub slots: Arc<Semaphore>,
    slot_wait: Duration,
    limits: CodeModeLimits,
    standby: Arc<run::StandbyWorker>,
    effects: ToolEffects,
}

#[derive(Clone)]
struct Binding {
    route: Value,
    library: Arc<Library>,
}

pub fn route(meta: &RequestMeta) -> Value {
    json!([
        meta.get_extra_as::<String>("source"),
        meta.get_extra_as::<String>("reply_target"),
        meta.get_extra_as::<String>("thread"),
        meta.get_extra_as::<String>("workspace"),
        meta.get_extra_as::<bool>("external_user").unwrap_or(false)
    ])
}

/// Workers for all conversations together. One that waits for an approval
/// keeps its worker but takes little memory and no CPU.
pub fn worker_slots() -> usize {
    std::thread::available_parallelism().map_or(4, |cores| cores.get().clamp(4, 8))
}

impl CodeMode {
    pub fn new(
        home: PathBuf,
        workspace: PathBuf,
        owner: Principal,
        hooks: Arc<dyn CodeModeHooks>,
    ) -> Self {
        let code_home = home.join("code_mode");
        let limits = CodeModeLimits::default();
        Self {
            standby: Arc::new(run::StandbyWorker::new(
                None,
                code_home.join("empty"),
                limits.cpu_seconds,
            )),
            home: code_home,
            workspace,
            owner,
            hooks,
            libraries: Default::default(),
            slots: Arc::new(Semaphore::new(worker_slots())),
            slot_wait: Duration::from_secs(30),
            limits,
            effects: Arc::new(|_, _| ToolEffect::Undeclared),
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn limits(&self) -> CodeModeLimits {
        self.limits
    }

    pub fn with_limits(mut self, limits: CodeModeLimits) -> Self {
        let cpu_seconds = limits.cpu_seconds.clamp(1, 300);
        self.limits = CodeModeLimits {
            cpu_seconds,
            max_calls: limits.max_calls.clamp(1, 1024),
            max_output_bytes: limits.max_output_bytes.clamp(1024, worker::FRAME_LIMIT / 2),
            max_stdout_bytes: limits.max_stdout_bytes.clamp(256, 256 * 1024),
            max_bulk_read_bytes: limits.max_bulk_read_bytes.clamp(64 * 1024, 6 * 1024 * 1024),
        };
        self.standby = Arc::new(run::StandbyWorker::new(
            self.standby.worker_exe().cloned(),
            self.home.join("empty"),
            self.limits.cpu_seconds,
        ));
        self
    }

    /// Tells read-only calls apart: they leave no receipts behind.
    pub fn with_effects(mut self, effects: ToolEffects) -> Self {
        self.effects = effects;
        self
    }

    pub fn with_worker_executable(mut self, exe: PathBuf) -> Self {
        self.standby = Arc::new(run::StandbyWorker::new(
            Some(exe),
            self.home.join("empty"),
            self.limits.cpu_seconds,
        ));
        self
    }

    pub fn with_slot_wait(mut self, wait: Duration) -> Self {
        self.slot_wait = wait;
        self
    }

    pub async fn attach(&self, ctx: &AgentCtx, meta: &RequestMeta) {
        ctx.base
            .set_state(RequestToolCatalog(Arc::new(self.clone())));
        let binding = if *ctx.caller() == self.owner
            && !meta.get_extra_as::<bool>("external_user").unwrap_or(false)
        {
            match self.open_library(&ctx.base, meta).await {
                Ok(library) => Some(Binding {
                    library,
                    route: route(meta),
                }),
                Err(err) => {
                    log::warn!("Code Mode script library unavailable: {err}");
                    None
                }
            }
        } else {
            None
        };
        ctx.base.set_state(binding);
    }

    async fn open_library(
        &self,
        ctx: &BaseCtx,
        meta: &RequestMeta,
    ) -> Result<Arc<Library>, BoxError> {
        let workspace = self
            .hooks
            .resolve_workspace(ctx, meta, &self.workspace)
            .await?;
        let path = workspace
            .to_str()
            .ok_or("Code Mode requires a Unicode workspace path")?;
        let key = crate::hash(&serde_json::to_vec(&(self.owner.to_text(), path))?);
        let mut libraries = self.libraries.lock().await;
        let library = if let Some(library) = libraries.get(&key) {
            library.clone()
        } else {
            let library = Arc::new(
                Library::open(self.home.join("v1").join(&key))
                    .await
                    .map_err(|e| e.message)?,
            );
            libraries.insert(key, library.clone());
            library
        };
        Ok(library)
    }

    pub fn library(&self, ctx: &BaseCtx) -> Result<Arc<Library>, Failure> {
        let binding = ctx.get_state::<Option<Binding>>().flatten().filter(|b| {
            *ctx.caller() == self.owner
                && !self.hooks.is_external_user(ctx)
                && b.route == route(&self.hooks.live_request_meta(ctx))
        });
        binding.map(|b| b.library).ok_or_else(|| {
            Failure::new(
                "scope_denied",
                "private script library is unavailable for this request",
            )
        })
    }

    fn permitted(&self, ctx: &BaseCtx, name: &str) -> bool {
        if !self.hooks.is_tool_visible(ctx, name) {
            return false;
        }
        if name == LIST || name == REGISTER {
            return self.library(ctx).is_ok();
        }
        if name.starts_with("script__") {
            return self.library(ctx).is_ok_and(|s| s.get(name).is_some());
        }
        true
    }

    pub fn tool(&self, name: &'static str) -> CodeTool {
        CodeTool {
            mode: self.clone(),
            name,
        }
    }

    pub fn initial_interfaces(
        &self,
        ctx: &BaseCtx,
        mut request: anda_core::CompletionRequest,
    ) -> anda_core::CompletionRequest {
        let mut hints = String::new();
        for def in &request.tools {
            if let Some(hint) = self.interface(ctx, def)
                && hints.len() + hint.len() < 4096
            {
                hints.push('\n');
                hints.push_str(&hint);
            }
        }
        if !hints.is_empty() {
            request
                .instructions
                .push_str("\n\n## Python tool interfaces");
            request.instructions.push_str(&hints);
        }
        request
    }
}

impl RequestCatalog for CodeMode {
    fn provider(&self, ctx: &BaseCtx) -> Option<Arc<dyn ToolProvider<BaseCtx>>> {
        self.library(ctx).ok().map(|library| {
            Arc::new(Scripts {
                mode: self.clone(),
                library,
            }) as _
        })
    }
    fn visible(&self, ctx: &BaseCtx, name: &str) -> bool {
        !self.hooks.is_tool_deferred(ctx, name) && self.permitted(ctx, name)
    }
    fn executable(&self, ctx: &BaseCtx, name: &str) -> bool {
        !ctx.get_state::<RecoveryHold>()
            .is_some_and(|hold| hold.waiting())
            && self.permitted(ctx, name)
    }
    fn revision(&self, ctx: &BaseCtx, name: &str) -> Option<String> {
        if !name.starts_with("script__") {
            return None;
        }
        self.library(ctx)
            .ok()?
            .get(name)
            .map(|s| s.revision.clone())
    }
    fn interface(&self, ctx: &BaseCtx, def: &FunctionDefinition) -> Option<String> {
        if !script_callable(&def.name) {
            return None;
        }
        if def.name.starts_with("script__") {
            return self
                .library(ctx)
                .ok()?
                .get(&def.name)
                .map(|s| format!("tools.{}{}", def.name, s.declaration.signature));
        }
        let output = match def.name.as_str() {
            "read_file" => {
                "out['content'], out['encoding'], out.get('truncated', False), out.get('next_start_line'), out.get('sha256')"
            }
            "search_file" => {
                "out['paths'], out['total_matches'], out.get('next_offset'), out.get('scan_truncated', False)"
            }
            "search_content" => {
                "out['matches'] (path, line, text), out['files_matched'], out.get('truncated', False), out.get('scan_truncated', False)"
            }
            "edit_file" => {
                "dict: out['replacements'], out['total_matches'], out['size'], out.get('sha256'), out.get('diff')"
            }
            "write_file" => "dict: out['size'] (bytes written), out['created'], out.get('sha256')",
            "read_output" => {
                "out['text'], out['total_bytes'], out.get('next_offset'), out.get('matches')"
            }
            "apply_patch" => {
                "out['changes'], out['diff']. On partial failure check ToolError.data['changes'] before retrying"
            }
            REGISTER => "dict with result.name, revision and status",
            LIST => "dict with result (list) and optional next_cursor",
            name => match self.hooks.tool_output_hint(name) {
                Some(hint) => hint,
                None if name.starts_with("mcp_") => {
                    "MCP: out['structured_content'], out['text'], out['resources']"
                }
                None => return None,
            },
        };
        if def.name.contains('-') {
            Some(format!("tools[{:?}](**kwargs) -> {output}", def.name))
        } else {
            Some(format!("tools.{}(**kwargs) -> {output}", def.name))
        }
    }
}

// Scripts dispatch each target directly under its own permissions and accounting.
fn script_callable(name: &str) -> bool {
    !matches!(
        name,
        EXEC | TOOLS_SELECT_NAME | TOOLS_SEARCH_NAME | TOOLS_GROUPS_NAME | TOOLS_CALL_NAME
    )
}

pub struct CodeTool {
    mode: CodeMode,
    name: &'static str,
}
pub fn schema(props: Value) -> Value {
    let required: Vec<_> = props.as_object().unwrap().keys().cloned().collect();
    json!({"type":"object","properties":props,"required":required,"additionalProperties":false})
}
impl Tool<BaseCtx> for CodeTool {
    type Args = Value;
    type Output = Value;
    fn name(&self) -> String {
        self.name.into()
    }
    fn description(&self) -> String {
        match self.name {
            EXEC => {
                let lim = self.mode.limits;
                format!(
                    "Run a Python function body in a fresh sandbox. `return` a value or end with an \
                    expression; it comes back as JSON. Use one script instead of several direct calls \
                    when you do not need to read the intermediate results: paging with cursors, details \
                    for many IDs, joins, filtering, counting, sorting, or one action for many targets. \
                    Return only what the answer needs. Call tools by keyword: tools.name(**kwargs) or \
                    tools['name-with-dash'](**kwargs). A call returns the tool's JSON; a failure raises \
                    ToolError (.code, .message, .data). For independent calls use \
                    parallel([(name, kwargs), ...]): items keep their order, each a value or a ToolError, \
                    and their approvals are asked together. open() and pathlib.Path read files up to \
                    {} MiB as read_file does and save them as write_file does when closed, with the same \
                    access: a chat's project directory is read-only here; read_files(paths, binary=False) \
                    reads multiple files in one concurrent batch. List files with tools.search_file. \
                    Imports: base64, bisect, calendar, collections, copy, csv, datetime, decimal, difflib, \
                    fnmatch, fractions, functools, gzip, hashlib, heapq, hmac, html, io, ipaddress, itertools, \
                    json, math, operator, pathlib, random, re, statistics, string, textwrap, tomllib, typing, \
                    unicodedata, urllib.parse, uuid, zlib and zoneinfo; no network, \
                    processes or os. Local time may be UTC, so pass time zones explicitly (e.g. ZoneInfo); \
                    dates become ISO strings in results and tool arguments. Limits: {} s CPU, {} tool calls, {} KiB \
                    result, {} KiB print output. Call a single tool directly, use shell to run programs \
                    or change project files, and keep original text when the answer depends on reading it.",
                    lim.max_bulk_read_bytes / (1024 * 1024),
                    lim.cpu_seconds,
                    lim.max_calls,
                    lim.max_output_bytes / 1024,
                    lim.max_stdout_bytes / 1024,
                )
            }
            REGISTER => concat!(
                "Save or remove a Python tool for this owner and workspace. Save one annotated ",
                "def with a docstring, name=null and expected_revision=null on creation. Supported ",
                "parameter annotations: str, int, float, bool, Literal[...], list[T]/List[T] and ",
                "T | None / Optional[T]. To update, pass its current revision. To remove, supply its ",
                "exact script__ name and revision, source=null."
            )
            .into(),
            _ => concat!(
                "List saved Python functions. Use an exact published name, no cursor and ",
                "include_source=true to read source. Select a saved function with tools_select to inspect its parameters."
            )
            .into(),
        }
    }
    fn definition(&self) -> FunctionDefinition {
        let nullable = json!({"type":["string","null"]});
        let props = match self.name {
            EXEC => json!({"code":{"type":"string"}}),
            REGISTER => {
                json!({"action":{"type":"string","enum":["save","remove"]},"name":nullable,"source":nullable,"expected_revision":nullable})
            }
            _ => {
                json!({"query":nullable,"cursor":nullable,"limit":{"type":["integer","null"],"description":"Functions per page, 1 to 50. Null selects 20."},"include_source":{"type":"boolean"}})
            }
        };
        FunctionDefinition {
            name: self.name(),
            description: self.description(),
            parameters: schema(props),
            strict: Some(true),
        }
    }
    fn effect(&self, _args: &Value) -> ToolEffect {
        match self.name {
            EXEC | REGISTER => ToolEffect::Mutating,
            _ => ToolEffect::ReadOnly,
        }
    }

    fn group(&self) -> Option<ToolGroupInfo> {
        Some(ToolGroupInfo {
            id: "code_mode".into(),
            title: "Python Code Mode".into(),
            description: "Run, save and list Python tool workflows.".into(),
            instructions: None,
        })
    }
    async fn call(
        &self,
        ctx: BaseCtx,
        args: Value,
        _resources: Vec<Resource>,
    ) -> Result<ToolOutput<Value>, BoxError> {
        let result = self.execute(&ctx, args).await;
        Ok(result.unwrap_or_else(Failure::output))
    }
}
impl CodeTool {
    async fn approve_change(
        &self,
        ctx: &BaseCtx,
        name: &str,
        action: &str,
        revision: Option<&str>,
        source: Option<&str>,
    ) -> Result<(), Failure> {
        self.mode
            .hooks
            .approve_script_change(ctx, name, action, revision, source)
            .await
            .map_err(|err| {
                let message = err.to_string();
                let code = self
                    .mode
                    .hooks
                    .classify_dispatch_error(&err)
                    .unwrap_or_else(|| {
                        if message.starts_with("approval_required") {
                            "approval_required"
                        } else {
                            "approval_denied"
                        }
                    });
                Failure::new(code, message)
            })?;
        if !self.mode.visible(ctx, REGISTER) {
            return Err(Failure::new(
                "scope_denied",
                "script registration scope changed",
            ));
        }
        Ok(())
    }

    async fn execute(&self, ctx: &BaseCtx, args: Value) -> Result<ToolOutput<Value>, Failure> {
        if !self.mode.visible(ctx, self.name) {
            return Err(Failure::new(
                "scope_denied",
                "tool unavailable under current policy",
            ));
        }
        match self.name {
            EXEC => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Input {
                    code: String,
                }
                let input: Input = serde_json::from_value(args)?;
                self.mode
                    .run(ctx, json!({"op":"exec","source":input.code}))
                    .await
            }
            REGISTER => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Input {
                    action: String,
                    name: Option<String>,
                    source: Option<String>,
                    expected_revision: Option<String>,
                }
                let input: Input = serde_json::from_value(args)?;
                let library = self.mode.library(ctx)?;
                let out = match (input.action.as_str(), input.name, input.source) {
                    ("save", None, Some(source)) => {
                        let source = source.replace("\r\n", "\n").replace('\r', "\n");
                        let inspected = self
                            .mode
                            .run(ctx, json!({"op":"inspect","source":source}))
                            .await?;
                        if inspected.is_error == Some(true) {
                            return Ok(inspected);
                        }
                        let decl: Declaration =
                            serde_json::from_value(inspected.output["result"].clone())?;
                        decl.validate()?;
                        if !self.mode.visible(ctx, REGISTER) {
                            return Err(Failure::new(
                                "scope_denied",
                                "script registration scope changed",
                            ));
                        }
                        let expected = input.expected_revision.as_deref();
                        if let Some(answer) = library.check_save(&decl.name, &source, expected)? {
                            return Ok(ToolOutput::new(answer));
                        }
                        self.approve_change(ctx, &decl.name, "save", expected, Some(&source))
                            .await?;
                        tokio::spawn(async move {
                            library
                                .save(source, decl, input.expected_revision.as_deref())
                                .await
                        })
                        .await
                        .map_err(Failure::io)??
                    }
                    ("remove", Some(name), None) => {
                        let revision = input
                            .expected_revision
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                Failure::new("invalid_arguments", "removal requires a revision")
                            })?;
                        if let Some(answer) = library.check_remove(&name, &revision)? {
                            return Ok(ToolOutput::new(answer));
                        }
                        self.approve_change(ctx, &name, "remove", Some(&revision), None)
                            .await?;
                        tokio::spawn(async move { library.remove(&name, &revision).await })
                            .await
                            .map_err(Failure::io)??
                    }
                    _ => {
                        return Err(Failure::new(
                            "invalid_arguments",
                            "save requires source only; remove requires name and revision",
                        ));
                    }
                };
                Ok(ToolOutput::new(out))
            }
            _ => Ok(ToolOutput::new(
                self.mode
                    .library(ctx)?
                    .list(serde_json::from_value(args)?)?,
            )),
        }
    }
}

struct Scripts {
    mode: CodeMode,
    library: Arc<Library>,
}
impl ToolProvider<BaseCtx> for Scripts {
    fn name(&self) -> String {
        "python_scripts".into()
    }
    fn definitions(&self, names: Option<&[String]>) -> Vec<FunctionDefinition> {
        self.library.definitions(names)
    }
    fn contains_lowercase(&self, name: &str) -> bool {
        self.library.get(name).is_some()
    }
    fn effect(&self, _name: &str, _args: &Value) -> ToolEffect {
        ToolEffect::Mutating
    }
    fn call(
        &self,
        ctx: BaseCtx,
        input: ToolInput<Value>,
    ) -> BoxFut<'_, Result<ToolOutput<Value>, BoxError>> {
        Box::pin(async move {
            let result = async {
                let library = self.mode.library(&ctx)?;
                if !Arc::ptr_eq(&library, &self.library) {
                    return Err(Failure::new("scope_denied", "workspace changed"));
                }
                let script = library
                    .get(&input.name.to_ascii_lowercase())
                    .ok_or_else(|| Failure::new("not_found", "script is no longer registered"))?;
                let python = ctx
                    .get_state::<CallSite>()
                    .is_some_and(|site| site.is_direct(&ctx));
                let args = script.arguments(input.args, python)?;
                let request = json!({"op":"invoke","source":script.source,"name":script.declaration.name,"args":args,"revision":script.revision});
                let mut output = self.mode.run(&ctx, request).await?;
                if output.is_error != Some(true) {
                    let mut run = output.output["result"].take();
                    output.output = json!({"result":run["value"].take()});
                    if run["stdout"].as_str().is_some_and(|text| !text.is_empty()) {
                        output.output["stdout"] = run["stdout"].take();
                        if run["stdout_truncated"] == true {
                            output.output["stdout_truncated"] = true.into();
                        }
                    }
                }
                Ok(output)
            }
            .await;
            Ok(result.unwrap_or_else(Failure::output))
        })
    }
}
