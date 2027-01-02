use super::*;
use crate::engine::{MemoryPolicy, project_fs::ProjectFsTool};
use anda_core::{AgentContext, AgentOutput, BoxPinFut, CompletionRequest, ToolCall};
use anda_engine::{
    engine::EngineBuilder,
    extension::fs::{EditFileTool, ReadFileTool, SearchContentTool, WriteFileTool},
    model::{CompletionFeaturesDyn, Model},
};
use std::{
    collections::BTreeSet,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

/// A recorded model turn exercises the public runner, dispatch and worker pipes.
struct FixtureModel(parking_lot::Mutex<Option<ToolCall>>);
impl CompletionFeaturesDyn for FixtureModel {
    fn model_name(&self) -> String {
        "code-mode-fixture".into()
    }
    fn completion(&self, _: CompletionRequest) -> BoxPinFut<Result<AgentOutput, BoxError>> {
        let tool_calls = self.0.lock().take().into_iter().collect();
        Box::pin(async move {
            Ok(AgentOutput {
                tool_calls,
                content: "fixture".into(),
                ..Default::default()
            })
        })
    }
}
struct CronRuns(Arc<AtomicUsize>);
impl Tool<BaseCtx> for CronRuns {
    type Args = Value;
    type Output = Value;
    fn name(&self) -> String {
        "list_cron_runs".into()
    }
    fn description(&self) -> String {
        "Recorded cron runs".into()
    }
    fn definition(&self) -> FunctionDefinition {
        FunctionDefinition {
            name: self.name(),
            description: self.description(),
            parameters: schema(
                json!({"job_id":{"type":"integer"},"limit":{"type":"integer"},"cursor":{"type":["string","null"]}}),
            ),
            strict: Some(true),
        }
    }
    async fn call(
        &self,
        _: BaseCtx,
        args: Value,
        _: Vec<Resource>,
    ) -> Result<ToolOutput<Value>, BoxError> {
        assert_eq!(args, json!({"job_id":42,"limit":20,"cursor":null}));
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::new(
            json!({"result":[{"error":"a"},{},{"error":"b"}]}),
        ))
    }
}
struct Fixture {
    mode: CodeMode,
    grants: CliWorkspaceGrants,
    ctx: AgentCtx,
    model: Arc<FixtureModel>,
    calls: Arc<AtomicUsize>,
}

struct RecordedSend;
impl Tool<BaseCtx> for RecordedSend {
    type Args = Value;
    type Output = Value;
    fn name(&self) -> String {
        "send_im_message".into()
    }
    fn description(&self) -> String {
        "Record a send after the normal IM approval.".into()
    }
    fn definition(&self) -> FunctionDefinition {
        FunctionDefinition {
            name: self.name(),
            description: self.description(),
            parameters: schema(json!({"recipient":{"type":"string"}})),
            strict: Some(true),
        }
    }
    async fn call(
        &self,
        ctx: BaseCtx,
        args: Value,
        _: Vec<Resource>,
    ) -> Result<ToolOutput<Value>, BoxError> {
        let target = args["recipient"].as_str().unwrap();
        crate::engine::approve_im_send(&ctx, "lark", target, None, "fixture", &[]).await?;
        Ok(ToolOutput::new(json!({"result":{"sent":target}})))
    }
}

struct PartialPatch;
impl Tool<BaseCtx> for PartialPatch {
    type Args = Value;
    type Output = Value;
    fn name(&self) -> String {
        anda_engine::extension::fs::ApplyPatchTool::NAME.into()
    }
    fn description(&self) -> String {
        "Patch fixture".into()
    }
    fn definition(&self) -> FunctionDefinition {
        FunctionDefinition {
            name: self.name(),
            description: self.description(),
            parameters: schema(json!({"patch":{"type":"string"}})),
            strict: Some(true),
        }
    }
    async fn call(
        &self,
        _: BaseCtx,
        _: Value,
        _: Vec<Resource>,
    ) -> Result<ToolOutput<Value>, BoxError> {
        Ok(ToolOutput {
            is_error: Some(true),
            ..ToolOutput::new(json!({
                "changes":[{"path":"first","applied":true},{"path":"second","applied":false}],
                "diff":"preview", "error":"second file changed"
            }))
        })
    }
}

impl Fixture {
    async fn open(home: &Path) -> Self {
        let owner = Principal::anonymous();
        let grants = CliWorkspaceGrants::new(owner);
        let mode = new_code_mode(
            home.into(),
            home.into(),
            vec![home.into()],
            owner,
            grants.clone(),
            [1; 48],
        )
        .with_effects(Arc::new(|name, _| match name {
            "read_file" | "search_content" => ToolEffect::ReadOnly,
            _ => ToolEffect::Undeclared,
        }));
        let model = Arc::new(FixtureModel(Default::default()));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut builder = EngineBuilder::new()
            .with_model(Model::new(model.clone()))
            .register_tool(Arc::new(ProjectFsTool::<ReadFileTool>::new(
                vec![home.into()],
                grants.clone(),
            )))
            .unwrap()
            .register_tool(Arc::new(SearchContentTool::new(home.into())))
            .unwrap()
            .register_tool(Arc::new(EditFileTool::new(home.into())))
            .unwrap()
            .register_tool(Arc::new(WriteFileTool::new(home.into())))
            .unwrap()
            .register_tool(Arc::new(CronRuns(calls.clone())))
            .unwrap()
            .register_tool(Arc::new(RecordedSend))
            .unwrap()
            .register_tool(Arc::new(PartialPatch))
            .unwrap();
        for name in [EXEC, REGISTER, LIST] {
            let tool = mode.tool(name);
            crate::util::json_schema::assert_openai_strict_parameters(
                &tool.definition().parameters,
            );
            builder = builder.register_tool(Arc::new(tool)).unwrap();
        }
        let ctx = builder.mock_ctx();
        mode.attach(&ctx, ctx.meta()).await;
        Self {
            mode,
            grants,
            ctx,
            model,
            calls,
        }
    }
    async fn call(&self, name: &str, args: Value, allowed: Option<&[&str]>) -> ToolOutput<Value> {
        *self.model.0.lock() = Some(ToolCall {
            name: name.into(),
            args,
            call_id: Some("fixture-call".into()),
            remote_id: None,
            result: None,
        });
        let mut runner = self
            .ctx
            .clone()
            .completion_iter(
                CompletionRequest {
                    prompt: "run recorded call".into(),
                    tools: self.ctx.definitions(Some(&[TOOLS_CALL_NAME.into()])).await,
                    ..Default::default()
                },
                Vec::new(),
            )
            .with_allowed_callables(
                allowed.map(|names| names.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>()),
            );
        runner.next().await.unwrap().unwrap();
        runner.next().await.unwrap().unwrap().tool_calls[0]
            .result
            .take()
            .unwrap()
    }
}

#[tokio::test]
async fn code_mode_uses_structured_search_and_versioned_file_edits() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sample.txt");
    tokio::fs::write(&file, "old\nold\n").await.unwrap();
    let bot = Fixture::open(dir.path()).await;
    let code = r#"hit = tools.search_content(pattern="old", path="sample.txt")["matches"][0]
path = hit["path"]
read = tools.read_file(path=path, limit=1)
try:
    tools.edit_file(path=path, old_string=hit["text"], new_string="new")
except ToolError:
    edited = tools.edit_file(path=path, old_string=hit["text"], new_string="new",
                             expected_sha256=read["sha256"], replace_all=True)
    return [hit["line"], read["next_start_line"], edited["replacements"],
            edited["sha256"] != read["sha256"]]"#;
    let result = bot.call(EXEC, json!({"code": code}), None).await;
    assert_eq!(
        result.output["result"]["value"],
        json!([1, 2, 2, true]),
        "{result:?}"
    );
    assert_eq!(tokio::fs::read_to_string(file).await.unwrap(), "new\nnew\n");
}

#[tokio::test]
async fn code_mode_reports_only_unapplied_paths_for_a_targeted_retry() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let code = r#"try:
    tools.apply_patch(patch="fixture")
except ToolError as error:
    return [item['path'] for item in error.data['changes'] if not item['applied']]"#;
    let result = bot.call(EXEC, json!({"code":code}), None).await;
    assert_eq!(
        result.output["result"]["value"],
        json!(["second"]),
        "{result:?}"
    );
    assert_eq!(result.tools_usage["apply_patch"].requests, 1);
    let result = bot
        .call(EXEC, json!({"code":"tools.tools_groups(query='')"}), None)
        .await;
    assert_eq!(result.output["error"]["code"], "scope_denied");
    assert!(
        result.output["error"]["message"]
            .as_str()
            .unwrap()
            .contains("outside code_exec")
    );
}

const SOURCE: &str = "def cron_failure_count(job_id: int, recent: int = 20) -> int:\n    \"\"\"Count recent failed cron runs.\"\"\"\n    page = tools.list_cron_runs(job_id=job_id, cursor=None, limit=recent)\n    return sum('error' in run for run in page['result'])";
fn save(source: &str, revision: Option<&str>) -> Value {
    json!({"action":"save","name":null,"expected_revision":revision,"source":source})
}

#[tokio::test]
async fn code_mode_register_restart_and_reuse_through_runner() {
    let tmp = tempfile::tempdir().unwrap();
    let first = Fixture::open(tmp.path()).await;
    let created = first.call(REGISTER, save(SOURCE, None), None).await;
    assert_eq!(
        created.output["result"]["status"], "created",
        "{:?}",
        created.output
    );
    assert_eq!(first.calls.load(Ordering::SeqCst), 0);
    drop(first);
    let bot = Fixture::open(tmp.path()).await;
    let name = "script__cron_failure_count";
    let listed = bot
        .call(
            LIST,
            json!({"query":name,"cursor":null,"limit":null,"include_source":true}),
            None,
        )
        .await;
    assert_eq!(listed.output["result"][0]["source"], SOURCE);
    let def = bot
        .ctx
        .definitions(Some(&[name.into()]))
        .await
        .pop()
        .unwrap();
    let found = bot
        .call(TOOLS_SEARCH_NAME, json!({"query":name,"limit":1}), None)
        .await;
    assert_eq!(found.output["tools"][0]["name"], name);
    let selected = bot
        .call(TOOLS_SELECT_NAME, json!({"tools":[name]}), None)
        .await;
    assert_eq!(selected.output["tools"][0]["name"], name);
    assert!(
        selected.output["python_interfaces"][name]
            .as_str()
            .unwrap()
            .contains("recent")
    );
    crate::util::json_schema::assert_openai_strict_parameters(&def.parameters);
    let out = bot
        .call(
            TOOLS_CALL_NAME,
            json!({"name":name,"arguments":{"job_id":42,"recent":20}}),
            None,
        )
        .await;
    assert_eq!(out.output, json!({"result":2}), "{out:?}");
    let out = bot
        .call(
            EXEC,
            json!({"code":"return tools.script__cron_failure_count(job_id=42)"}),
            None,
        )
        .await;
    assert_eq!(out.output["result"]["value"], 2, "{out:?}");
    assert_eq!(out.tools_usage["list_cron_runs"].requests, 1);
    let denied = bot
        .call(name, json!({"job_id":42,"recent":20}), Some(&[name]))
        .await;
    assert_eq!(denied.output["error"]["code"], "scope_denied", "{denied:?}");
    assert_eq!(bot.calls.load(Ordering::SeqCst), 2);
    let nested = bot
        .call(
            EXEC,
            json!({"code": "return tools.tools_call(name='list_cron_runs', arguments={})"}),
            None,
        )
        .await;
    assert_eq!(nested.output["error"]["code"], "scope_denied");
    bot.ctx
        .base
        .set_state(MemoryPolicy::new(crate::engine::MemoryMode::NoStore));
    assert!(!bot.mode.visible(&bot.ctx.base, REGISTER));
    let denied=bot.call(EXEC,json!({"code":"return tools.code_register(action='remove', name='script__cron_failure_count', source=None, expected_revision='x')"}),None).await;
    assert_eq!(denied.output["error"]["code"], "scope_denied");
    let search_denied = bot
        .call(
            EXEC,
            json!({"code":"return tools.tools_search(query='cron')"}),
            None,
        )
        .await;
    assert_eq!(search_denied.output["error"]["code"], "scope_denied");
}

#[tokio::test]
async fn code_mode_workspace_binding_uses_the_request_workspace_and_saved_grant() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let workspace = dir.path().join("channel-workspace");
    tokio::fs::create_dir(&workspace).await.unwrap();
    let default = bot.mode.library(&bot.ctx.base).unwrap();
    let mut meta = bot.ctx.meta().clone();
    meta.extra.insert(keys::SOURCE.into(), json!("wechat:test"));
    meta.extra.insert(keys::WORKSPACE.into(), json!(workspace));
    bot.ctx
        .base
        .set_state(super::super::SessionRequestMeta::new(meta.clone()));
    bot.mode.attach(&bot.ctx, &meta).await;
    let channel = bot.mode.library(&bot.ctx.base).unwrap();
    assert!(!Arc::ptr_eq(&default, &channel));

    meta.extra.insert(
        keys::SOURCE.into(),
        json!(format!("cli:{}", workspace.display())),
    );
    bot.ctx
        .base
        .set_state(super::super::SessionRequestMeta::new(meta.clone()));
    bot.ctx.base.set_state(crate::cron::CronWorkspaceGrant {
        path: workspace.canonicalize().unwrap(),
        caller: *bot.ctx.caller(),
    });
    bot.mode.attach(&bot.ctx, &meta).await;
    assert!(Arc::ptr_eq(
        &channel,
        &bot.mode.library(&bot.ctx.base).unwrap()
    ));
}

#[tokio::test]
async fn code_mode_nested_protocol_failure_cannot_be_mistaken_for_the_parent_result() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let source = "def invalid_call():\n    \"\"\"Call a tool.\"\"\"\n    try:\n        tools['']()\n    except ToolError:\n        return 'caught'";
    let created = bot.call(REGISTER, save(source, None), None).await;
    assert_eq!(created.output["result"]["status"], "created", "{created:?}");
    let output = bot
        .call(
            EXEC,
            json!({"code":"return tools.script__invalid_call()"}),
            None,
        )
        .await;
    assert_eq!(
        output.output["error"]["code"], "invalid_arguments",
        "{output:?}"
    );
}

#[tokio::test]
async fn code_mode_batch_prepares_all_approvals_and_sends_only_selected_items() {
    use crate::engine::{ActionEvent, ActionRuntime, ActionSession, SessionRequestMeta};
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let mut meta = bot.ctx.meta().clone();
    meta.extra
        .insert("approval_mode".into(), json!("request_approval"));
    bot.ctx.base.set_state(SessionRequestMeta::new(meta));
    let runtime = Arc::new(ActionRuntime::new());
    let (tx, mut events) = tokio::sync::mpsc::channel(32);
    let caller = bot.ctx.caller().to_text();
    bot.ctx.base.set_state(ActionSession::new(
        runtime.clone(),
        tx,
        caller.clone(),
        "test-session".into(),
        Arc::new(std::sync::atomic::AtomicU64::new(42)),
        Arc::default(),
        dir.path().into(),
    ));
    let answer = async {
        let mut items = Vec::new();
        while items.len() < 6 {
            if let Some(ActionEvent::Add(message)) = events.recv().await
                && let anda_core::ContentPart::Action { payload, .. } = &message.content[0]
            {
                items.push(payload.clone());
            }
        }
        for card in &items {
            assert_eq!(card["batch_id"], items[0]["batch_id"]);
            assert!(card["parent_run_id"].is_string());
            let approved = matches!(card["child_id"].as_u64(), Some(1 | 3));
            let args =
                serde_json::from_value(json!({"action_id":card["id"],"approve":approved})).unwrap();
            runtime.respond(&caller, 42, args).await.unwrap();
        }
    };
    let code = "results = parallel([('send_im_message', {'recipient':str(i)}) for i in range(6)])\nreturn [v.code if isinstance(v, ToolError) else v['result']['sent'] for v in results]";
    let (output, ()) = tokio::time::timeout(std::time::Duration::from_secs(22), async {
        tokio::join!(bot.call(EXEC, json!({"code":code}), None), answer)
    })
    .await
    .expect("all six cards must be visible before confirmation");
    assert_eq!(
        output.output["result"]["value"],
        json!([
            "0",
            "approval_denied",
            "2",
            "approval_denied",
            "approval_denied",
            "approval_denied"
        ]),
        "{output:?}"
    );
}

#[tokio::test]
async fn code_mode_recovery_reconciles_before_dispatch_and_waits_for_user() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let records = bot.mode.home().join("runs/42");
    tokio::fs::create_dir_all(&records).await.unwrap();
    let meta = bot.ctx.meta();
    let receipt = |id, status| json!({"child_id":id,"tool":"send_im_message","status":status,"argument_digest":"fixture"});
    let record = json!({"run_id":"example","conversation_id":42,"caller":bot.ctx.caller().to_text(),"route":route(meta),"outer_call_id":"c","revision":null,
        "calls":[receipt(1,"prepared"),receipt(2,"dispatching"),receipt(3,"completed")]});
    let receipt = records.join("example.json");
    tokio::fs::write(&receipt, serde_json::to_vec(&record).unwrap())
        .await
        .unwrap();
    let conversation = anda_engine::memory::Conversation {
        _id: 42,
        ..Default::default()
    };
    for _ in 0..2 {
        assert!(
            bot.mode
                .prepare_recovery(&bot.ctx.base, meta, &conversation)
                .await
        );
        let hold = bot.ctx.base.get_state::<RecoveryHold>().unwrap();
        let summary = hold.pending_report().unwrap();
        for state in ["cancelled", "outcome_unknown", "completed"] {
            assert!(summary.contains(state));
        }
        assert!(!bot.mode.executable(&bot.ctx.base, "send_im_message"));
    }
    let done = bot.ctx.base.get_state::<FinishedRuns>().unwrap();
    done.acknowledge(&[], false).await;
    assert!(receipt.is_file());
    assert!(
        bot.mode
            .recovery(&bot.ctx.base, meta, 99, &[])
            .await
            .unwrap()
            .is_none()
    );
    let hold = bot.ctx.base.get_state::<RecoveryHold>().unwrap();
    hold.user_replied();
    assert!(!bot.mode.executable(&bot.ctx.base, "send_im_message"));
    hold.report_delivered();
    hold.user_replied();
    assert!(bot.mode.executable(&bot.ctx.base, "send_im_message"));
    done.acknowledge(&[], true).await;
    assert!(!receipt.exists());
}

#[tokio::test]
async fn code_mode_recovery_keeps_receipts_answered_only_by_a_stop() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let records = bot.mode.home().join("runs/42");
    tokio::fs::create_dir_all(&records).await.unwrap();
    let meta = bot.ctx.meta();
    let record = json!({"run_id":"example","conversation_id":42,"caller":bot.ctx.caller().to_text(),"route":route(meta),"outer_call_id":"c","revision":null,
        "calls":[{"child_id":1,"tool":"send_im_message","status":"dispatching","argument_digest":"fixture"}]});
    let receipt = records.join("example.json");
    tokio::fs::write(&receipt, serde_json::to_vec(&record).unwrap())
        .await
        .unwrap();
    let answered = |output| {
        vec![anda_core::Message {
            role: "tool".into(),
            content: vec![anda_core::ContentPart::ToolOutput {
                name: EXEC.into(),
                output,
                is_error: Some(true),
                call_id: Some("c".into()),
                remote_id: None,
            }],
            ..Default::default()
        }]
    };
    // The engine closes a stopped call with its own error.
    let stopped = answered(json!({"error":"tool call stopped","reason":"stopped by user"}));
    let summary = bot
        .mode
        .recovery(&bot.ctx.base, meta, 42, &stopped)
        .await
        .unwrap()
        .expect("a stop leaves the children unreported");
    assert!(summary.contains("outcome_unknown"), "{summary}");
    assert!(receipt.is_file());
    let own = answered(
        json!({"error":{"code":"cancelled","message":"script cancelled","data":{"run_id":"example"}}}),
    );
    assert!(
        bot.mode
            .recovery(&bot.ctx.base, meta, 42, &own)
            .await
            .unwrap()
            .is_none()
    );
    assert!(!receipt.exists());
}

#[tokio::test]
async fn code_mode_recovery_retires_runs_with_nothing_to_reconcile() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let records = bot.mode.home().join("runs/42");
    tokio::fs::create_dir_all(&records).await.unwrap();
    let meta = bot.ctx.meta();
    let receipt = |id, status| json!({"child_id":id,"tool":"send_im_message","status":status,"argument_digest":"fixture"});
    // A call waiting for approval is prepared; refused and failed calls did nothing to check.
    let record = json!({"run_id":"idle","conversation_id":42,"caller":bot.ctx.caller().to_text(),"route":route(meta),"outer_call_id":"c","revision":null,
        "calls":[receipt(1,"prepared"),receipt(2,"denied"),receipt(3,"failed")]});
    let path = records.join("idle.json");
    tokio::fs::write(&path, serde_json::to_vec(&record).unwrap())
        .await
        .unwrap();
    assert!(
        bot.mode
            .recovery(&bot.ctx.base, meta, 42, &[])
            .await
            .unwrap()
            .is_none()
    );
    assert!(!path.exists());
    assert!(bot.mode.executable(&bot.ctx.base, "send_im_message"));
}

#[tokio::test]
async fn code_mode_subagent_runs_close_their_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let mut meta = bot.ctx.meta().clone();
    meta.extra.insert(keys::CONVERSATION.into(), json!(42));
    bot.ctx
        .base
        .set_state(super::super::SessionRequestMeta::new(meta));
    // Another agent owns the conversation, so this run's output never reaches its history.
    let done = FinishedRuns::new("conversation-owner");
    bot.ctx.base.set_state(done.clone());
    let output = bot
        .call(
            EXEC,
            json!({"code":"return tools.list_cron_runs(job_id=42, limit=20, cursor=None)['result'][0]"}),
            None,
        )
        .await;
    assert_eq!(
        output.output["result"]["value"],
        json!({"error":"a"}),
        "{output:?}"
    );
    assert_eq!(bot.calls.load(Ordering::SeqCst), 1);
    let runs = bot.mode.home().join("runs/42");
    assert!(!runs.exists());
    done.acknowledge(&[], true).await;
}

#[tokio::test]
async fn code_mode_stop_reports_the_calls_of_a_dropped_run() {
    use crate::engine::{ActionEvent, ActionRuntime, ActionSession};
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let (tx, mut events) = tokio::sync::mpsc::channel(8);
    bot.ctx.base.set_state(ActionSession::new(
        Arc::new(ActionRuntime::new()),
        tx,
        bot.ctx.caller().to_text(),
        "fixture".into(),
        Arc::new(std::sync::atomic::AtomicU64::new(42)),
        Arc::default(),
        dir.path().into(),
    ));
    let mut meta = bot.ctx.meta().clone();
    meta.extra.insert(keys::CONVERSATION.into(), json!(42));
    bot.ctx
        .base
        .set_state(super::super::SessionRequestMeta::new(meta));
    let done = FinishedRuns::new(&bot.ctx.base.agent);
    bot.ctx.base.set_state(done.clone());
    {
        let call = bot.call(
            EXEC,
            json!({"code":"tools.list_cron_runs(job_id=42, limit=20, cursor=None)\nreturn tools.send_im_message(recipient='fixture')"}),
            None,
        );
        tokio::pin!(call);
        tokio::select! {
            result=&mut call => panic!("expected approval, received {result:?}"),
            event=tokio::time::timeout(std::time::Duration::from_secs(15),events.recv())=>{
                assert!(matches!(event.unwrap(), Some(ActionEvent::Add(_))));
            }
        }
    }
    // A stop dropped the run while the send waited for approval.
    let note = done
        .report_interrupted(&[])
        .await
        .expect("the run already listed cron runs");
    for part in ["completed", "cancelled", "list_cron_runs"] {
        assert!(note.contains(part), "{note}");
    }
    assert!(done.report_interrupted(&[]).await.is_none());
    let runs = bot.mode.home().join("runs/42");
    // The receipt stays until the user replies after the report.
    done.acknowledge(&[], false).await;
    assert!(std::fs::read_dir(&runs).unwrap().next().is_some());
    done.acknowledge(&[], true).await;
    assert!(!runs.exists());
}

#[tokio::test]
async fn code_mode_read_only_calls_leave_no_receipts() {
    let dir = tempfile::tempdir().unwrap();
    tokio::fs::write(dir.path().join("sample.txt"), "old\n")
        .await
        .unwrap();
    let bot = Fixture::open(dir.path()).await;
    let mut meta = bot.ctx.meta().clone();
    meta.extra.insert(keys::CONVERSATION.into(), json!(42));
    bot.ctx
        .base
        .set_state(super::super::SessionRequestMeta::new(meta));
    let done = FinishedRuns::new(&bot.ctx.base.agent);
    bot.ctx.base.set_state(done.clone());
    let runs = bot.mode.home().join("runs/42");

    let read = "tools.read_file(path='sample.txt')\n";
    let output = bot
        .call(EXEC, json!({"code":format!("{read}return 1")}), None)
        .await;
    assert_eq!(output.output["result"]["value"], 1, "{output:?}");
    assert!(!runs.exists());
    // A stop that discards the result has nothing to ask the user about.
    assert!(done.report_interrupted(&[]).await.is_none());

    // One call that may change something keeps the receipts of its run.
    let code = format!("{read}tools.list_cron_runs(job_id=42, limit=20, cursor=None)\nreturn 1");
    bot.call(EXEC, json!({"code":code}), None).await;
    let note = done.report_interrupted(&[]).await.unwrap();
    assert!(note.contains("list_cron_runs"), "{note}");
    done.acknowledge(&[], true).await;
}

#[tokio::test]
async fn code_mode_stop_reports_results_the_engine_discarded() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let mut meta = bot.ctx.meta().clone();
    meta.extra.insert(keys::CONVERSATION.into(), json!(42));
    bot.ctx
        .base
        .set_state(super::super::SessionRequestMeta::new(meta));
    let done = FinishedRuns::new(&bot.ctx.base.agent);
    bot.ctx.base.set_state(done.clone());
    let output = bot
        .call(
            EXEC,
            json!({"code":"tools.list_cron_runs(job_id=42, limit=20, cursor=None)\nreturn 1"}),
            None,
        )
        .await;
    assert_eq!(output.output["result"]["value"], 1, "{output:?}");
    let answered = |output| {
        vec![anda_core::Message {
            role: "tool".into(),
            content: vec![anda_core::ContentPart::ToolOutput {
                name: EXEC.into(),
                output,
                is_error: None,
                call_id: Some("fixture-call".into()),
                remote_id: None,
            }],
            ..Default::default()
        }]
    };
    // A recorded result already tells the model what the run did.
    assert!(
        done.report_interrupted(&answered(output.output))
            .await
            .is_none()
    );
    // A stop that comes before the engine records it closes the call with
    // its own error.
    let stopped = answered(json!({"error":"tool call stopped"}));
    let note = done
        .report_interrupted(&stopped)
        .await
        .expect("the discarded result listed cron runs");
    assert!(note.contains("completed"), "{note}");
    let runs = bot.mode.home().join("runs/42");
    done.acknowledge(&[], false).await;
    assert!(std::fs::read_dir(&runs).unwrap().next().is_some());
    done.acknowledge(&[], true).await;
    assert!(!runs.exists());
}

#[tokio::test]
async fn code_mode_admission_and_oversized_results_preserve_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let slots = worker_slots() as u32;
    let occupied = bot
        .mode
        .slots
        .clone()
        .acquire_many_owned(slots)
        .await
        .unwrap();
    let busy = bot.call(EXEC, json!({"code":"return 1"}), None).await;
    assert_eq!(busy.output["error"]["data"]["reason"], "worker_busy");
    // A root run waits for a worker that frees up in time.
    let freed = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        drop(occupied);
    });
    let waited = bot.call(EXEC, json!({"code":"return 1"}), None).await;
    assert_eq!(waited.output["result"]["value"], 1, "{waited:?}");
    freed.await.unwrap();
    let mut meta = bot.ctx.meta().clone();
    meta.extra.insert(keys::CONVERSATION.into(), json!(42));
    let done = FinishedRuns::new(&bot.ctx.base.agent);
    bot.ctx.base.set_state(done.clone());
    bot.ctx
        .base
        .set_state(super::super::SessionRequestMeta::new(meta));
    let output=bot.call(EXEC,json!({"code":"tools.list_cron_runs(job_id=42, limit=20, cursor=None)\nprint('listed')\nreturn 'x' * 50000"}),None).await;
    let error = &output.output["error"];
    assert_eq!(error["code"], "resource_limit", "{output:?}");
    assert_eq!(error["data"]["counts"]["completed"], 1);
    assert_eq!(error["data"]["receipts"][0]["tool"], "list_cron_runs");
    assert_eq!(error["data"]["output_shape"]["bytes"], 50002);
    assert_eq!(error["data"]["preview"], "x".repeat(8192));
    assert_eq!(error["data"]["stdout"], "listed\n");
    assert_eq!(bot.calls.load(Ordering::SeqCst), 1);
    let path = bot.mode.home().join("runs/42");
    done.acknowledge(&[], false).await;
    assert!(std::fs::read_dir(&path).unwrap().next().is_some());
    let stored = serde_json::to_value(anda_core::Message {
        role: "tool".into(),
        content: vec![anda_core::ContentPart::ToolOutput {
            name: EXEC.into(),
            output: output.output,
            is_error: output.is_error,
            call_id: Some("fixture-call".into()),
            remote_id: None,
        }],
        ..Default::default()
    })
    .unwrap();
    done.acknowledge(&[stored], false).await;
    assert!(!path.exists());
}

#[tokio::test]
async fn code_mode_dropping_a_run_expires_its_card_and_reaps_its_worker() {
    use crate::engine::{ActionEvent, ActionRuntime, ActionSession};
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let caller = bot.ctx.caller().to_text();
    let (tx, mut events) = tokio::sync::mpsc::channel(8);
    let runtime = Arc::new(ActionRuntime::new());
    bot.ctx.base.set_state(ActionSession::new(
        runtime.clone(),
        tx,
        caller.clone(),
        "fixture".into(),
        Arc::new(std::sync::atomic::AtomicU64::new(42)),
        Arc::default(),
        dir.path().into(),
    ));
    let id = {
        let call = bot.call(
            EXEC,
            json!({"code":"return tools.send_im_message(recipient='fixture')"}),
            None,
        );
        tokio::pin!(call);
        tokio::select! {
            result=&mut call => panic!("expected approval, received {result:?}"),
            event=tokio::time::timeout(std::time::Duration::from_secs(15),events.recv())=>{
                let Some(ActionEvent::Add(message))=event.unwrap() else{panic!("expected an approval card")};
                let anda_core::ContentPart::Action{payload,..}=&message.content[0] else{panic!("expected an action")};
                payload["id"].as_str().unwrap().to_owned()
            }
        }
    };
    let late = serde_json::from_value(json!({"action_id":id,"approve":true})).unwrap();
    assert!(runtime.respond(&caller, 42, late).await.is_err());
    let permits = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        bot.mode
            .slots
            .clone()
            .acquire_many_owned(worker_slots() as u32),
    )
    .await
    .unwrap()
    .unwrap();
    drop(permits);
}

#[tokio::test]
async fn code_mode_registration_honors_explicit_approval_and_preserves_the_revision() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let mut meta = bot.ctx.meta().clone();
    meta.extra.insert(keys::CONVERSATION.into(), json!(42));
    bot.ctx
        .base
        .set_state(crate::engine::SessionRequestMeta::new(meta));
    let done = FinishedRuns::new(&bot.ctx.base.agent);
    bot.ctx.base.set_state(done.clone());
    let created = bot.call(REGISTER, save(SOURCE, None), None).await;
    assert_eq!(done.tracked_len(), 0);
    let revision = &created.output["result"]["revision"];
    let mut meta = bot.ctx.meta().clone();
    meta.extra.insert(keys::CONVERSATION.into(), json!(42));
    meta.extra
        .insert("approval_mode".into(), json!("request_approval"));
    bot.ctx
        .base
        .set_state(crate::engine::SessionRequestMeta::new(meta));
    // No card receiver can approve a change in this fixture.
    let unchanged = bot.call(REGISTER, save(SOURCE, None), None).await;
    assert_eq!(unchanged.output["result"]["status"], "unchanged");
    let remove = json!({"action":"remove","name":"script__cron_failure_count","source":null,"expected_revision":revision});
    let rejected = bot.call(REGISTER, remove, None).await;
    assert_eq!(rejected.output["error"]["code"], "approval_required");
    assert_eq!(
        bot.mode
            .library(&bot.ctx.base)
            .unwrap()
            .get("script__cron_failure_count")
            .unwrap()
            .revision,
        revision.as_str().unwrap()
    );
}

#[tokio::test]
async fn code_mode_interfaces_describe_builtin_return_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    for (name, expected_fragment) in [
        ("shell", "out.get('stdout')"),
        ("read_file", "out.get('sha256')"),
        ("search_file", "out.get('next_offset')"),
        ("search_content", "out['matches']"),
        ("edit_file", "out['replacements']"),
        ("apply_patch", "ToolError.data['changes']"),
        ("recall_memory", "recalled memory"),
        ("skills_list", "out['skills']"),
        ("skills_read", "out.get('resources', [])"),
        ("mcp_resources", "out.get('contents')"),
        ("synthesize_speech", "out['artifact']"),
        ("transcribe_audio", "out['text']"),
        ("conversations_api", "out['result']"),
    ] {
        let def = FunctionDefinition {
            name: name.to_string(),
            description: String::new(),
            parameters: json!({"type": "object", "properties": {"from": {"type": "string"}}}),
            strict: Some(true),
        };
        let hint = bot
            .mode
            .interface(&bot.ctx.base, &def)
            .expect("builtin tool should produce Python interface hint");
        assert!(hint.contains("(**kwargs)") && !hint.contains("from="));
        assert!(
            hint.contains(expected_fragment),
            "expected {expected_fragment:?} in {hint:?}"
        );
    }

    // Discovery meta-tools must not produce Python callable hints.
    let groups_def = FunctionDefinition {
        name: "tools_groups".to_string(),
        description: String::new(),
        parameters: json!({"type": "object", "properties": {}}),
        strict: Some(true),
    };
    assert!(bot.mode.interface(&bot.ctx.base, &groups_def).is_none());
}

#[tokio::test]
async fn code_mode_reports_wrong_arguments_and_the_output_of_saved_scripts() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let code = "try:\n    tools.read_file(file='a')\nexcept ToolError as error:\n    return sorted(error.data['parameters']['properties'])";
    let output = bot.call(EXEC, json!({"code":code}), None).await;
    assert_eq!(
        output.output["result"]["value"],
        json!(["limit", "path", "start_line"]),
        "{output:?}"
    );

    let source =
        "def greet() -> str:\n    \"\"\"Greet.\"\"\"\n    print('hello')\n    return 'done'";
    bot.call(REGISTER, save(source, None), None).await;
    let direct = bot
        .call(
            TOOLS_CALL_NAME,
            json!({"name":"script__greet","arguments":{}}),
            None,
        )
        .await;
    assert_eq!(
        direct.output,
        json!({"result":"done","stdout":"hello\n"}),
        "{direct:?}"
    );
    // Called by a script, it prints to that script's output.
    let nested = bot
        .call(
            EXEC,
            json!({"code":"print('a')\nvalue = tools.script__greet()\nprint('b')\nreturn value"}),
            None,
        )
        .await;
    assert_eq!(nested.output["result"]["value"], "done", "{nested:?}");
    assert_eq!(nested.output["result"]["stdout"], "a\nhello\nb\n");
}

#[tokio::test]
async fn code_mode_calls_beyond_the_budget_fail_one_by_one() {
    let dir = tempfile::tempdir().unwrap();
    tokio::fs::write(dir.path().join("a.txt"), "a")
        .await
        .unwrap();
    let bot = Fixture::open(dir.path()).await;
    let code = "done = 0\nwhile True:\n    try:\n        tools.read_file(path='a.txt')\n        done += 1\n    except ToolError as error:\n        return [done, error.code]";
    let output = bot.call(EXEC, json!({"code":code}), None).await;
    assert_eq!(
        output.output["result"]["value"],
        json!([128, "resource_limit"]),
        "{output:?}"
    );
}

#[tokio::test]
async fn code_mode_names_the_limit_that_ended_a_worker() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let code = "rows = []\nwhile True:\n    rows.append([0] * 10000)";
    let output = bot.call(EXEC, json!({"code":code}), None).await;
    let error = &output.output["error"];
    assert_eq!(error["code"], "resource_limit", "{output:?}");
    assert!(
        error["message"].as_str().unwrap().contains("memory"),
        "{output:?}"
    );
}

#[tokio::test]
async fn code_mode_scripts_read_and_write_workspace_files() {
    let dir = tempfile::tempdir().unwrap();
    let lines: String = (0..30_000).map(|n| format!("line {n}\n")).collect();
    tokio::fs::write(dir.path().join("log.txt"), &lines)
        .await
        .unwrap();
    let bot = Fixture::open(dir.path()).await;
    let code = r#"
with open('log.txt') as log:
    lines = log.readlines()
with open('odd.txt', 'w') as out:
    out.writelines(lines[1::2])
try:
    open('../outside.txt')
except OSError as error:
    refused = type(error).__name__
return [len(lines), lines[-1], len(open('odd.txt').read()), refused]
"#;
    let output = bot.call(EXEC, json!({"code":code}), None).await;
    let odd: String = lines.split_inclusive('\n').skip(1).step_by(2).collect();
    let value = &output.output["result"]["value"];
    assert_eq!(value[0], 30_000, "{output:?}");
    assert_eq!(value[1], "line 29999\n");
    assert_eq!(value[2], odd.len());
    assert!(value[3].is_string());
    let written = tokio::fs::read_to_string(dir.path().join("odd.txt"))
        .await
        .unwrap();
    assert_eq!(written, odd);
    // Whole-file direct open() reads each file in one call (log.txt + odd.txt).
    // The rejected outside read does not count as a successful request.
    assert_eq!(output.tools_usage["read_file"].requests, 2, "{output:?}");
}

#[tokio::test]
async fn code_mode_appends_to_the_workspace_even_when_a_project_file_shadows_it() {
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let project = bot.grants.register(project.path()).await.unwrap();
    let mut meta = bot.ctx.meta().clone();
    meta.extra.insert(
        keys::SOURCE.into(),
        json!(format!("cli:{}", project.display())),
    );
    meta.extra.insert(keys::WORKSPACE.into(), json!(project));
    bot.ctx
        .base
        .set_state(crate::engine::SessionRequestMeta::new(meta));
    let file = dir.path().join("log.txt");
    tokio::fs::write(&file, "workspace").await.unwrap();
    let other = project.join("log.txt");
    tokio::fs::write(&other, "project").await.unwrap();
    let code = "with open('log.txt', 'a') as f:\n    f.write('!')\nreturn open('log.txt').read()";
    let output = bot.call(EXEC, json!({"code":code}), None).await;
    assert_eq!(output.output["result"]["value"], "project", "{output:?}");
    assert_eq!(tokio::fs::read_to_string(file).await.unwrap(), "workspace!");
    assert_eq!(tokio::fs::read_to_string(other).await.unwrap(), "project");
}

#[tokio::test]
async fn code_mode_preserves_paged_files_when_reading_bytes_and_appending() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let path = dir.path().join("log.txt");
    let code = r#"
from pathlib import Path
original = Path('log.txt').read_bytes()
with open('log.txt', 'a') as log:
    log.seek(0)
    log.write('!')
return list(original[-10:])
"#;
    for ending in ["", "\r\n"] {
        let original = format!("{}last{ending}", "a row\r\n".repeat(40_000));
        tokio::fs::write(&path, &original).await.unwrap();
        let output = bot.call(EXEC, json!({"code":code}), None).await;
        assert_eq!(
            output.output["result"]["value"],
            json!(&original.as_bytes()[original.len() - 10..]),
            "{output:?}"
        );
        assert!(tokio::fs::read(&path).await.unwrap() == format!("{original}!").as_bytes());
    }
}

#[tokio::test]
async fn code_mode_direct_open_handles_mixed_newlines_single_line_json_and_binary() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let mixed_path = dir.path().join("mixed.txt");
    let original = format!("{}odd\r\nlast\n", "a row\n".repeat(50_000));
    tokio::fs::write(&mixed_path, &original).await.unwrap();

    // Mixed line endings, >256 KiB single-line compact JSON, and >256 KiB binary
    // files roundtrip and append in single-frame direct reads up to 4 MiB.
    let code = r#"
import json
from pathlib import Path

with open('mixed.txt', 'a') as f:
    f.write('end\n')
lines = open('mixed.txt').readlines()

big_obj = {'payload': 'x' * 300_000, 'items': list(range(50))}
with open('single_line.json', 'w') as out:
    json.dump(big_obj, out)
loaded = json.load(open('single_line.json'))

raw_blob = bytes([i % 251 for i in range(300_000)])
Path('blob.bin').write_bytes(raw_blob)
read_blob = Path('blob.bin').read_bytes()

return [len(lines), lines[-2:], len(loaded['payload']), loaded['items'][-1], read_blob == raw_blob]
"#;
    let output = bot.call(EXEC, json!({"code": code}), None).await;
    assert_eq!(
        output.output["result"]["value"],
        json!([50_003, ["last\n", "end\n"], 300_000, 49, true]),
        "{output:?}"
    );
    assert_eq!(
        tokio::fs::read(&mixed_path).await.unwrap(),
        format!("{original}end\n").as_bytes()
    );
}

#[tokio::test]
async fn code_mode_refuses_open_above_4_mib_without_partial_append() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let path = dir.path().join("huge.txt");
    let oversized = vec![b'x'; 4 * 1024 * 1024 + 64];
    tokio::fs::write(&path, &oversized).await.unwrap();
    let code = "with open('huge.txt', 'a') as f:\n    f.write('!')";
    let output = bot.call(EXEC, json!({"code": code}), None).await;
    assert!(
        output.output["error"]["message"]
            .as_str()
            .is_some_and(|s| s.contains("exceeds the 4 MiB open() limit")),
        "{output:?}"
    );
    assert_eq!(tokio::fs::read(&path).await.unwrap().len(), oversized.len());
}

#[tokio::test]
async fn code_mode_retires_corrupt_receipts_and_cleans_empty_run_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let conv_dir = bot.mode.home().join("runs").join("77");
    tokio::fs::create_dir_all(&conv_dir).await.unwrap();
    let corrupt_file = conv_dir.join("broken_run.json");
    tokio::fs::write(&corrupt_file, b"").await.unwrap();

    let done = FinishedRuns::new(&bot.ctx.base.agent);
    bot.ctx.base.set_state(done.clone());
    let note = bot
        .mode
        .recovery(&bot.ctx.base, bot.ctx.meta(), 77, &[])
        .await
        .unwrap()
        .expect("corrupt receipt produces a recovery summary");
    assert!(note.contains("corrupt_receipt"), "{note}");
    assert!(corrupt_file.exists());

    // Once the user replies, the corrupt receipt and its empty conversation directory are retired.
    done.acknowledge(&[], true).await;
    assert!(!corrupt_file.exists());
    assert!(!conv_dir.exists());
    let after = bot
        .mode
        .recovery(&bot.ctx.base, bot.ctx.meta(), 77, &[])
        .await
        .unwrap();
    assert!(after.is_none(), "{after:?}");
}

#[tokio::test]
async fn code_mode_registers_strict_literal_enum_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let src = "def pick_mode(mode: Literal['fast', 'full'] = 'fast', tier: Literal[1, 2] | None = None) -> str:\n    \"\"\"Select execution mode.\"\"\"\n    return f'{mode}:{tier}'";
    let created = bot.call(REGISTER, save(src, None), None).await;
    assert_eq!(created.output["result"]["status"], "created", "{created:?}");
    let def = bot
        .ctx
        .definitions(Some(&["script__pick_mode".into()]))
        .await
        .pop()
        .unwrap();
    crate::util::json_schema::assert_openai_strict_parameters(&def.parameters);
    assert_eq!(
        def.parameters["properties"]["mode"]["enum"],
        json!(["fast", "full"])
    );
    assert_eq!(
        def.parameters["properties"]["tier"]["enum"],
        json!([1, 2, null])
    );

    let ok = bot
        .call(
            EXEC,
            json!({"code": "return [tools.script__pick_mode(), tools.script__pick_mode(mode='full', tier=2)]"}),
            None,
        )
        .await;
    assert_eq!(
        ok.output["result"]["value"],
        json!(["fast:None", "full:2"]),
        "{ok:?}"
    );

    let bad = bot
        .call(
            EXEC,
            json!({"code": "return tools.script__pick_mode(mode='invalid')"}),
            None,
        )
        .await;
    assert_eq!(bad.output["error"]["code"], "invalid_arguments", "{bad:?}");
}

#[tokio::test]
async fn code_mode_read_files_reads_multiple_files_concurrently_in_one_batch() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..5 {
        tokio::fs::write(dir.path().join(format!("f{i}.txt")), format!("row {i}\r\n"))
            .await
            .unwrap();
    }
    tokio::fs::write(dir.path().join("bin.dat"), [0u8, 1, 2, 255])
        .await
        .unwrap();
    let bot = Fixture::open(dir.path()).await;
    let code = r#"
texts = read_files([f'f{i}.txt' for i in range(5)])
blobs = read_files(['bin.dat'], binary=True)
return [texts['f0.txt'], texts['f4.txt'], len(texts), list(blobs['bin.dat'])]
"#;
    let output = bot.call(EXEC, json!({"code": code}), None).await;
    assert_eq!(
        output.output["result"]["value"],
        json!(["row 0\n", "row 4\n", 5, [0, 1, 2, 255]]),
        "{output:?}"
    );
    assert_eq!(output.tools_usage["read_file"].requests, 6, "{output:?}");
}

#[tokio::test]
async fn code_mode_register_supports_optional_and_list_strict_schema() {
    let dir = tempfile::tempdir().unwrap();
    let bot = Fixture::open(dir.path()).await;
    let src = "def join_tags(tags: List[str], sep: Optional[str] = None) -> str:\n    \"\"\"Join tag strings.\"\"\"\n    return (sep or ',').join(tags)";
    let created = bot.call(REGISTER, save(src, None), None).await;
    assert_eq!(created.output["result"]["status"], "created", "{created:?}");
    let def = bot
        .ctx
        .definitions(Some(&["script__join_tags".into()]))
        .await
        .pop()
        .unwrap();
    crate::util::json_schema::assert_openai_strict_parameters(&def.parameters);
    let ok = bot
        .call(
            EXEC,
            json!({"code": "return [tools.script__join_tags(tags=['a', 'b']), tools.script__join_tags(tags=['a', 'b'], sep='-')]"}),
            None,
        )
        .await;
    assert_eq!(
        ok.output["result"]["value"],
        json!(["a,b", "a-b"]),
        "{ok:?}"
    );
}
