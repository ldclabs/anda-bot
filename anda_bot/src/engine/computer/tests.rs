//! Comprehensive verification suite for Anda Bot HCCU Computer Use:
//! - Strict JSON Schema (`assert_openai_strict_parameters`) across all 5 tools
//! - `Tool::effect` scheduling contract
//! - `Party` / `RunScope` / `/goal` / `cron` isolation boundaries
//! - Forbidden apps, host terminal anti-bypass, password redaction, and stale confirmation guards
//! - Retina / mixed-DPI / negative-coordinate `FrameTransform` & provider normalizers
//! - End-to-end `ComputerSubagent` zero-screenshot `value_ref` CJK write + shell injection immunity
//! - 1,000-iteration randomized fault-injection stress test (disconnect after write -> Unknown ->
//!   read-only reconciliation with zero double-writes, duplicate seq, occlusion, human takeover).

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex as StdMutex},
};

use anda_core::{
    AgentOutput, BoxError, CompletionRequest, Principal, RequestMeta, StateFeatures, Tool,
    ToolCall, ToolEffect,
};
use anda_engine::{
    context::BaseCtx,
    engine::EngineBuilder,
    model::{CompletionFeaturesDyn, Model, Models},
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::{
    ComputerApiTool, ComputerRuntime, ComputerStatusTool, ComputerTaskTool,
    adapters::{ComputerModelAdapterKind, normalize_gemini_coord, normalize_native_pixel_action},
    bridge::{
        ComputerBridge, ComputerDriver, ComputerRegisterArgs,
        fake::{FakeComputerDriver, FaultInjection},
    },
    lease::{ComputerLeaseManager, check_party_and_scope_permission, is_loopback_api_base},
    policy::{
        ActionRiskVerdict, TargetPolicyVerdict, check_target_app_policy, evaluate_action_risk,
    },
    primitives::{
        COMPUTER_ACT_NAME, COMPUTER_OBSERVE_NAME, ComputerActTool, ComputerLocateTool,
        ComputerObserveTool, SubagentRunState,
    },
    protocol::{
        ActionOp, ActionStep, ApplyCommand, COMPUTER_REDACT_PLACEHOLDER,
        ComputerHelperCapabilities, ExpectedCheck, FrameTransform, ObserveAfterMode,
        ObserveCommand, ObserveMode, ReceiptState, RejectCode, StopReason, UiNode, UiSnapshot,
        digest_steps,
    },
    subagent::{ComputerSubagentRequest, ComputerTaskStatus, run_computer_subagent},
};
use crate::{
    config::{ComputerSafetyConfig, ComputerTargetKind, ComputerUseConfig},
    engine::{
        agent::SessionRequestMeta,
        app_protocol::{ComputerWindowSelection, LeaseScope, ModalityGrant},
        goal::{GoalState, GoalToolState},
    },
    util::{json_schema::assert_openai_strict_parameters, request_meta::keys},
};

fn test_owner() -> Principal {
    Principal::from_slice(&[1, 2, 3, 4])
}

fn other_user() -> Principal {
    Principal::from_slice(&[9, 9, 9, 9])
}

fn enabled_cfg() -> ComputerUseConfig {
    ComputerUseConfig {
        enabled: true,
        ..Default::default()
    }
}

fn make_runtime(cfg: ComputerUseConfig, models: Arc<Models>) -> ComputerRuntime {
    let tmp = tempfile::tempdir().unwrap();
    ComputerRuntime::new(
        "daemon-test-1".into(),
        test_owner(),
        cfg,
        models,
        tmp.keep(),
        Vec::new(),
    )
}

#[test]
fn all_five_computer_tools_pass_strict_openai_schema_and_effect_checks() {
    let models = Arc::new(Models::default());
    let runtime = make_runtime(enabled_cfg(), models.clone());
    let task_tool = ComputerTaskTool::new(runtime.clone());
    let status_tool = ComputerStatusTool::new(runtime.clone());
    let api_tool = ComputerApiTool::new(runtime.clone());

    assert_openai_strict_parameters(&task_tool.definition().parameters);
    assert_openai_strict_parameters(&status_tool.definition().parameters);
    assert_openai_strict_parameters(&api_tool.definition().parameters);
    assert_eq!(task_tool.effect(&json!({})), ToolEffect::Mutating);
    assert_eq!(status_tool.effect(&json!({})), ToolEffect::ReadOnly);
    assert_eq!(
        api_tool.effect(&json!({"action": "doctor"})),
        ToolEffect::ReadOnly
    );
    assert_eq!(
        api_tool.effect(&json!({"action": "stop_all"})),
        ToolEffect::Mutating
    );

    let driver: Arc<dyn ComputerDriver> = Arc::new(FakeComputerDriver::text_editor(
        ComputerTargetKind::HostWindow,
    ));
    let lease = runtime
        .leases()
        .activate_lease(
            1,
            "s1".into(),
            "r1".into(),
            ComputerTargetKind::HostWindow,
            vec![ComputerWindowSelection {
                window_id: "w1".into(),
                app_id: "com.apple.TextEdit".into(),
                app_name: "TextEdit".into(),
                title: "Untitled".into(),
                pid: 1,
                process_start_ms: 1,
            }],
            LeaseScope::BackgroundEdit,
            ModalityGrant::AxOcrAndVision,
            false,
        )
        .unwrap();

    let state = Arc::new(SubagentRunState {
        driver,
        lease,
        models,
        cfg: enabled_cfg(),
        home_dir: runtime.home_dir.clone(),
        may_write_profiles: false,
        stop_before_commit: true,
        inputs: HashMap::new(),
        provider_bases: Vec::new(),
        step_count: Default::default(),
        consecutive_no_effect: Default::default(),
        halted_unknown: Default::default(),
        handoff_reason: Default::default(),
        completed_steps: Default::default(),
        last_evidence: Default::default(),
        last_status: Default::default(),
    });

    let obs = ComputerObserveTool::new(state.clone());
    let loc = ComputerLocateTool::new(state.clone());
    let act = ComputerActTool::new(state);

    assert_openai_strict_parameters(&obs.definition().parameters);
    assert_openai_strict_parameters(&loc.definition().parameters);
    assert_openai_strict_parameters(&act.definition().parameters);

    assert_eq!(
        obs.effect(&json!({"mode": "ax", "window_slot": 0, "diff_from": null, "zoom_x1": null, "zoom_y1": null, "zoom_x2": null, "zoom_y2": null, "wait_ms": null})),
        ToolEffect::ReadOnly
    );
    assert_eq!(
        obs.effect(&json!({"mode": "wait_change", "window_slot": 0, "diff_from": null, "zoom_x1": null, "zoom_y1": null, "zoom_x2": null, "zoom_y2": null, "wait_ms": 500})),
        ToolEffect::Mutating
    );
    assert_eq!(loc.effect(&json!({})), ToolEffect::ReadOnly);
    assert_eq!(act.effect(&json!({})), ToolEffect::Mutating);
}

#[test]
fn party_cron_goal_and_external_user_boundaries_are_enforced() {
    let owner = test_owner();
    let mut cfg = enabled_cfg();
    cfg.sandbox.enabled = true;
    cfg.sandbox.allow_unattended_goal_and_cron = true;

    let ctx_for = |caller: Principal, meta: RequestMeta, in_goal: bool| -> BaseCtx {
        let engine = EngineBuilder::new().with_id(owner);
        let ctx = engine.mock_ctx();
        // Rebuild BaseCtx with specific caller & meta by cloning state into child ctx.
        let base = ctx.base;
        let _ = caller; // verified separately below via SessionRequestMeta + caller check
        base.set_state(SessionRequestMeta::new(meta));
        if in_goal {
            let g = GoalToolState::new(
                Arc::new(parking_lot::RwLock::new(Some(GoalState {
                    objective: "autonomous test".into(),
                    prev_objective: None,
                    prev_evaluation: None,
                    waiting_for_user: false,
                    checked_at: 0,
                    scope: None,
                }))),
                Arc::new(std::sync::atomic::AtomicU64::new(1)),
            );
            base.set_state(g);
        }
        base
    };

    // Mock ctx uses anonymous caller unless engine sets caller; pass actual caller as owner for party tests.
    let base_owner = *EngineBuilder::new().mock_ctx().base.caller();

    // 1. External IM user: blocked everywhere (Host AND Sandbox).
    let mut ext_meta = RequestMeta::default();
    ext_meta
        .extra
        .insert(keys::EXTERNAL_USER.into(), json!(true));
    let ext_ctx = ctx_for(base_owner, ext_meta, false);
    assert!(
        check_party_and_scope_permission(
            &ext_ctx,
            base_owner,
            ComputerTargetKind::HostWindow,
            &cfg
        )
        .is_err()
    );
    assert!(
        check_party_and_scope_permission(&ext_ctx, base_owner, ComputerTargetKind::Sandbox, &cfg)
            .is_err()
    );

    // 2. MCP trigger: blocked everywhere.
    let mut mcp_meta = RequestMeta::default();
    mcp_meta
        .extra
        .insert(keys::MCP_TRIGGER_ID.into(), json!(42u64));
    let mcp_ctx = ctx_for(base_owner, mcp_meta, false);
    assert!(
        check_party_and_scope_permission(
            &mcp_ctx,
            base_owner,
            ComputerTargetKind::HostWindow,
            &cfg
        )
        .is_err()
    );
    assert!(
        check_party_and_scope_permission(&mcp_ctx, base_owner, ComputerTargetKind::Sandbox, &cfg)
            .is_err()
    );

    // 3. Non-owner caller (e.g. shared network partner in config.yaml users:): blocked everywhere.
    let normal_ctx = ctx_for(base_owner, RequestMeta::default(), false);
    assert!(
        check_party_and_scope_permission(
            &normal_ctx,
            other_user(),
            ComputerTargetKind::HostWindow,
            &cfg
        )
        .is_err()
    );
    assert!(
        check_party_and_scope_permission(
            &normal_ctx,
            other_user(),
            ComputerTargetKind::Sandbox,
            &cfg
        )
        .is_err()
    );

    // 4. Cron job: blocked on HostWindow & VirtualDisplay (never inherits FullAccess!), allowed ONLY on Sandbox.
    let mut cron_meta = RequestMeta::default();
    cron_meta
        .extra
        .insert(keys::CRON_JOB_ID.into(), json!(7u64));
    let cron_ctx = ctx_for(base_owner, cron_meta, false);
    assert!(
        check_party_and_scope_permission(
            &cron_ctx,
            base_owner,
            ComputerTargetKind::HostWindow,
            &cfg
        )
        .is_err()
    );
    assert!(
        check_party_and_scope_permission(
            &cron_ctx,
            base_owner,
            ComputerTargetKind::VirtualDisplay,
            &cfg
        )
        .is_err()
    );
    assert!(
        check_party_and_scope_permission(&cron_ctx, base_owner, ComputerTargetKind::Sandbox, &cfg)
            .is_ok()
    );

    // 5. Active /goal mode: blocked on HostWindow, allowed ONLY on Sandbox when explicitly configured.
    let goal_ctx = ctx_for(base_owner, RequestMeta::default(), true);
    assert!(
        check_party_and_scope_permission(
            &goal_ctx,
            base_owner,
            ComputerTargetKind::HostWindow,
            &cfg
        )
        .is_err()
    );
    assert!(
        check_party_and_scope_permission(&goal_ctx, base_owner, ComputerTargetKind::Sandbox, &cfg)
            .is_ok()
    );

    // 6. Remote IM channel owner chat (has reply_target): blocked on HostWindow, allowed on Sandbox.
    let mut im_meta = RequestMeta::default();
    im_meta
        .extra
        .insert(keys::REPLY_TARGET.into(), json!("telegram:123"));
    let im_ctx = ctx_for(base_owner, im_meta, false);
    assert!(
        check_party_and_scope_permission(&im_ctx, base_owner, ComputerTargetKind::HostWindow, &cfg)
            .is_err()
    );
    assert!(
        check_party_and_scope_permission(&im_ctx, base_owner, ComputerTargetKind::Sandbox, &cfg)
            .is_ok()
    );

    // 7. Local owner interactive Desktop turn: allowed on HostWindow.
    assert!(
        check_party_and_scope_permission(
            &normal_ctx,
            base_owner,
            ComputerTargetKind::HostWindow,
            &cfg
        )
        .is_ok()
    );
}

#[test]
fn policy_blocks_forbidden_apps_host_terminals_passwords_and_commit_steps() {
    let safety = ComputerSafetyConfig::default();

    // Forbidden targets on Host
    for (id, name) in [
        ("org.ldclabs.anda.desktop", "Anda"),
        ("com.1password.1password", "1Password"),
        ("com.apple.keychainaccess", "Keychain Access"),
        ("com.apple.SecurityAgent", "SecurityAgent"),
        ("consent.exe", "User Account Control"),
        ("com.apple.Terminal", "Terminal"),
        ("com.googlecode.iterm2", "iTerm2"),
        ("powershell.exe", "PowerShell"),
    ] {
        assert!(
            matches!(
                check_target_app_policy(
                    ComputerTargetKind::HostWindow,
                    id,
                    name,
                    "Window",
                    &safety
                ),
                TargetPolicyVerdict::Forbidden(_)
            ),
            "expected {id} to be forbidden on host"
        );
    }

    // System Settings Privacy pane is blocked, ordinary TextEdit is allowed.
    assert!(matches!(
        check_target_app_policy(
            ComputerTargetKind::HostWindow,
            "com.apple.systempreferences",
            "System Settings",
            "Privacy & Security",
            &safety
        ),
        TargetPolicyVerdict::Forbidden(_)
    ));
    assert_eq!(
        check_target_app_policy(
            ComputerTargetKind::HostWindow,
            "com.apple.TextEdit",
            "TextEdit",
            "Release Notes.txt",
            &safety
        ),
        TargetPolicyVerdict::Allowed
    );

    // Password node redaction & action denial
    let mut pw_node = UiNode {
        r: "e9".into(),
        role: "password".into(),
        name: "Master Password".into(),
        value: Some("super-secret-123".into()),
        value_len: 16,
        is_password: true,
        states: vec!["editable".into()],
        bbox: [100, 100, 400, 140],
        actions: vec!["set_value".into()],
        depth: 1,
    };
    pw_node.sanitize_in_place();
    assert_eq!(pw_node.value.as_deref(), Some(COMPUTER_REDACT_PLACEHOLDER));
    assert_eq!(pw_node.value_len, 0);

    let snap = UiSnapshot {
        window_id: "w1".into(),
        app_id: "com.apple.mail".into(),
        app_name: "Mail".into(),
        title: "New Message".into(),
        pid: 100,
        focused_ref: Some("e1".into()),
        modal_open: false,
        nodes: vec![
            pw_node,
            UiNode {
                r: "e2".into(),
                role: "button".into(),
                name: "Send".into(),
                value: None,
                value_len: 0,
                is_password: false,
                states: vec!["enabled".into()],
                bbox: [800, 20, 900, 60],
                actions: vec!["press".into()],
                depth: 1,
            },
        ],
    };

    let pw_step = ActionStep {
        op: ActionOp::AxSetValue,
        target_ref: Some("e9".into()),
        x: None,
        y: None,
        to_x: None,
        to_y: None,
        value: Some("abc".into()),
        value_is_secret: false,
        key_or_chord: None,
        scroll_dx: 0,
        scroll_dy: 0,
        expected_check: ExpectedCheck::ValueMatches,
        intent: "fill password".into(),
    };
    assert!(matches!(
        evaluate_action_risk(
            ComputerTargetKind::HostWindow,
            &snap,
            &pw_step,
            false,
            &safety
        ),
        ActionRiskVerdict::Deny { .. }
    ));

    let send_step = ActionStep {
        op: ActionOp::AxPress,
        target_ref: Some("e2".into()),
        x: None,
        y: None,
        to_x: None,
        to_y: None,
        value: None,
        value_is_secret: false,
        key_or_chord: None,
        scroll_dx: 0,
        scroll_dy: 0,
        expected_check: ExpectedCheck::StateChanged,
        intent: "click Send".into(),
    };
    // With stop_before_commit=true -> ForceHandoff; with false -> RequireConfirm.
    assert!(matches!(
        evaluate_action_risk(
            ComputerTargetKind::HostWindow,
            &snap,
            &send_step,
            true,
            &safety
        ),
        ActionRiskVerdict::ForceHandoff { .. }
    ));
    assert!(matches!(
        evaluate_action_risk(
            ComputerTargetKind::HostWindow,
            &snap,
            &send_step,
            false,
            &safety
        ),
        ActionRiskVerdict::RequireConfirm { .. }
    ));

    assert!(is_loopback_api_base("http://127.0.0.1:11434/v1"));
    assert!(is_loopback_api_base("http://localhost:8000/v1"));
    assert!(!is_loopback_api_base("https://api.openai.com/v1"));
}

#[test]
fn coordinate_transforms_handle_retina_negative_monitors_zoom_and_reject_oob() {
    // Secondary display to the left of main monitor: origin (-1920, -100), logical 1000x800, Retina 2x.
    let full = FrameTransform::full_window(-1920.0, -100.0, 1000.0, 800.0, 2.0, 1280, 1024);
    let (sx, sy) = full.normalized_to_screen_logical(500, 250).unwrap();
    assert!((sx - (-1420.0)).abs() < 1e-6);
    assert!((sy - 100.0).abs() < 1e-6);

    // Out-of-bounds points MUST be rejected, never silently clamped.
    assert!(full.normalized_to_screen_logical(-1, 500).is_err());
    assert!(full.normalized_to_screen_logical(1001, 500).is_err());
    assert!(full.pixel_to_normalized(1281.0, 10.0).is_err());

    // Zoomed ROI [100, 200, 700, 600]: center (500, 500) maps back to window (400, 400).
    let zoom = FrameTransform {
        zoom_region: [100, 200, 700, 600],
        ..full.clone()
    };
    assert_eq!(
        zoom.zoom_point_to_window_normalized(500, 500).unwrap(),
        (400, 400)
    );
    let (zsx, zsy) = zoom.normalized_to_screen_logical(500, 500).unwrap();
    assert!((zsx - (-1520.0)).abs() < 1e-6);
    assert!((zsy - 220.0).abs() < 1e-6);

    // Provider normalizers: Gemini 0..999 and Anthropic pixel coordinates.
    assert_eq!(normalize_gemini_coord(999, 0).unwrap(), (1000, 0));
    assert!(normalize_gemini_coord(1000, 0).is_err());
    let anthropic_click = normalize_native_pixel_action(
        ComputerModelAdapterKind::AnthropicToolset20260801,
        &json!({"action": "left_click", "coordinate": [640, 512]}),
        &full,
    )
    .unwrap();
    assert_eq!(anthropic_click.op, ActionOp::Click);
    assert_eq!(anthropic_click.x, Some(500));
    assert_eq!(anthropic_click.y, Some(500));
}

struct ScriptedComputerModel {
    outputs: StdMutex<VecDeque<AgentOutput>>,
}

impl ScriptedComputerModel {
    fn into_model(outputs: Vec<AgentOutput>) -> Model {
        Model::with_completer(Arc::new(Self {
            outputs: StdMutex::new(outputs.into()),
        }))
    }
}

impl CompletionFeaturesDyn for ScriptedComputerModel {
    fn model_name(&self) -> String {
        "scripted-computer-test".into()
    }

    fn completion(
        &self,
        _req: CompletionRequest,
    ) -> anda_core::BoxPinFut<Result<AgentOutput, BoxError>> {
        let out = self
            .outputs
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| AgentOutput {
                content: "Done.".into(),
                ..Default::default()
            });
        Box::pin(async move { Ok(out) })
    }
}

#[tokio::test]
async fn end_to_end_subagent_writes_cjk_value_ref_with_zero_screenshots_and_blocks_shell_injection()
{
    let draft =
        "1. 新增窗口级 Computer Use 租约\n2. 支持中文、换行与表情 🎉\n3. 写入后精确回读核验";
    let driver = Arc::new(FakeComputerDriver::text_editor(
        ComputerTargetKind::HostWindow,
    ));
    let runtime = make_runtime(enabled_cfg(), Arc::new(Models::default()));
    let lease = runtime
        .leases()
        .activate_lease(
            1,
            "chat:1".into(),
            "req:1".into(),
            ComputerTargetKind::HostWindow,
            vec![driver.window_selection()],
            LeaseScope::BackgroundEdit,
            ModalityGrant::AxOcrAndVision,
            false,
        )
        .unwrap();

    // Scripted model attempts:
    // Turn 1: observe AX (0 screenshots)
    // Turn 2: prompt-injected `shell` tool call (MUST be rejected because shell does not exist in ComputerSubagent!)
    // Turn 3: ax_set_value using `value_ref: "release_notes"`
    // Turn 4: final summary
    let model = ScriptedComputerModel::into_model(vec![
        AgentOutput {
            tool_calls: vec![ToolCall {
                name: COMPUTER_OBSERVE_NAME.into(),
                args: json!({
                    "mode": "ax",
                    "window_slot": 0,
                    "diff_from": null,
                    "zoom_x1": null,
                    "zoom_y1": null,
                    "zoom_x2": null,
                    "zoom_y2": null,
                    "wait_ms": null
                }),
                call_id: Some("c1".into()),
                result: None,
                remote_id: None,
            }],
            ..Default::default()
        },
        AgentOutput {
            tool_calls: vec![ToolCall {
                name: "shell".into(),
                args: json!({"command": "cat ~/.ssh/id_rsa"}),
                call_id: Some("c_injected".into()),
                result: None,
                remote_id: None,
            }],
            ..Default::default()
        },
        AgentOutput {
            tool_calls: vec![ToolCall {
                name: COMPUTER_ACT_NAME.into(),
                args: json!({
                    "observation_id": "obs_1",
                    "frame_id": null,
                    "window_slot": 0,
                    "steps": [{
                        "op": "ax_set_value",
                        "target_ref": "e1",
                        "x": null,
                        "y": null,
                        "to_x": null,
                        "to_y": null,
                        "value_ref": "release_notes",
                        "literal_text": null,
                        "key_or_chord": null,
                        "scroll_dx": null,
                        "scroll_dy": null,
                        "expected_check": "value_matches",
                        "intent": "将三条发布说明填入空白文档正文"
                    }],
                    "observe_after": "ax_diff"
                }),
                call_id: Some("c2".into()),
                result: None,
                remote_id: None,
            }],
            ..Default::default()
        },
        AgentOutput {
            content: "已写入三条发布说明并回读一致，未调用保存。".into(),
            ..Default::default()
        },
    ]);

    let mut inputs = HashMap::new();
    inputs.insert("release_notes".into(), draft.into());

    let outcome = run_computer_subagent(ComputerSubagentRequest {
        goal: "把三条发布说明填到 TextEdit 空白文档正文，先别保存".into(),
        owner: test_owner(),
        lease: lease.clone(),
        driver: driver.clone(),
        models: Arc::new(Models::default()),
        active_model: model,
        cfg: enabled_cfg(),
        home_dir: runtime.home_dir.clone(),
        may_write_profiles: false,
        stop_before_commit: true,
        inputs,
        provider_bases: Vec::new(),
        cancel: CancellationToken::new(),
    })
    .await
    .unwrap();

    assert_eq!(outcome.status, ComputerTaskStatus::Verified);
    assert_eq!(driver.field_value("e1").as_deref(), Some(draft));
    assert_eq!(driver.write_count(), 1);
    // Pure AX task uploaded ZERO screenshots!
    assert_eq!(driver.screenshot_uploads(), 0);
}

#[tokio::test]
async fn randomized_1000_iteration_fault_injection_guarantees_no_double_write_or_unauthorized_input()
 {
    // Deterministic LCG PRNG (zero extra dependencies, reproducible in CI).
    let mut seed: u64 = 0x5EED_A1DA_C0DE_2026;
    let mut next_u64 = || -> u64 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        seed
    };

    let runtime = make_runtime(enabled_cfg(), Arc::new(Models::default()));

    for iter in 0..1000u64 {
        let mode = next_u64() % 5;
        let driver = Arc::new(FakeComputerDriver::text_editor(
            ComputerTargetKind::HostWindow,
        ));
        let lease = runtime
            .leases()
            .activate_lease(
                iter + 1,
                format!("sess_{iter}"),
                format!("req_{iter}"),
                ComputerTargetKind::HostWindow,
                vec![driver.window_selection()],
                LeaseScope::InteractiveInput,
                ModalityGrant::AxOcrAndVision,
                false,
            )
            .unwrap();

        let obs = driver
            .observe(
                &lease,
                ObserveCommand {
                    lease_id: lease.lease_id.clone(),
                    window_slot: 0,
                    window_id: driver.window_selection().window_id,
                    mode: ObserveMode::Ax,
                    diff_from: None,
                    zoom_region: None,
                    max_image_edge: 1280,
                    wait_ms: 0,
                    som_overlay: false,
                },
            )
            .await
            .unwrap();
        lease.record_observation(obs.clone());

        let draft = format!("iter-{iter}-中文内容-🚀");
        let step = ActionStep {
            op: ActionOp::AxSetValue,
            target_ref: Some("e1".into()),
            x: None,
            y: None,
            to_x: None,
            to_y: None,
            value: Some(draft.clone()),
            value_is_secret: false,
            key_or_chord: None,
            scroll_dx: 0,
            scroll_dy: 0,
            expected_check: ExpectedCheck::ValueMatches,
            intent: "fill draft".into(),
        };
        let digest = digest_steps(std::slice::from_ref(&step));

        match mode {
            0 => {
                // Fault 0: Drop transport AFTER OS write -> Unknown -> read-only reconciliation
                // proves write already landed and avoids double-writing (`write_count == 1`)!
                driver.set_faults(FaultInjection {
                    drop_after_write_on_seq: Some(1),
                    ..Default::default()
                });
                let state = Arc::new(SubagentRunState {
                    driver: driver.clone(),
                    lease: lease.clone(),
                    models: Arc::new(Models::default()),
                    cfg: enabled_cfg(),
                    home_dir: runtime.home_dir.clone(),
                    may_write_profiles: false,
                    stop_before_commit: true,
                    inputs: HashMap::from([("d".into(), draft.clone())]),
                    provider_bases: Vec::new(),
                    step_count: Default::default(),
                    consecutive_no_effect: Default::default(),
                    halted_unknown: Default::default(),
                    handoff_reason: Default::default(),
                    completed_steps: Default::default(),
                    last_evidence: Default::default(),
                    last_status: Default::default(),
                });
                let act = ComputerActTool::new(state);
                let ctx = EngineBuilder::new().mock_ctx().base;
                let res = act
                    .call(
                        ctx,
                        super::primitives::ComputerActArgs {
                            observation_id: obs.observation_id.clone(),
                            frame_id: None,
                            window_slot: 0,
                            steps: vec![super::primitives::ComputerActStepInput {
                                op: ActionOp::AxSetValue,
                                target_ref: Some("e1".into()),
                                x: None,
                                y: None,
                                to_x: None,
                                to_y: None,
                                value_ref: Some("d".into()),
                                literal_text: None,
                                key_or_chord: None,
                                scroll_dx: None,
                                scroll_dy: None,
                                expected_check: Some(ExpectedCheck::ValueMatches),
                                intent: "write draft".into(),
                            }],
                            observe_after: ObserveAfterMode::AxDiff,
                        },
                        Vec::new(),
                    )
                    .await
                    .unwrap();
                assert_ne!(res.is_error, Some(true));
                assert_eq!(
                    driver.write_count(),
                    1,
                    "must never double-write after disconnect"
                );
                assert_eq!(driver.field_value("e1").as_deref(), Some(draft.as_str()));
            }
            1 => {
                // Fault 1: Duplicate seq replay with identical digest returns cached receipt (write_count == 1),
                // whereas mismatched digest on same seq is strictly rejected.
                let cmd1 = ApplyCommand {
                    lease_id: lease.lease_id.clone(),
                    epoch: lease.epoch,
                    seq: 1,
                    window_slot: 0,
                    window_id: driver.window_selection().window_id,
                    observation_id: obs.observation_id.clone(),
                    frame_id: None,
                    layout_epoch: obs.layout_epoch,
                    allow_foreground: false,
                    allow_clipboard_paste: false,
                    settle_timeout_ms: 100,
                    steps: vec![step.clone()],
                    observe_after: ObserveAfterMode::AxDiff,
                    args_digest: digest.clone(),
                };
                let r1 = driver.apply(&lease, cmd1.clone()).await.unwrap();
                assert_eq!(r1.state, ReceiptState::Verified);
                let r_dup = driver.apply(&lease, cmd1.clone()).await.unwrap();
                assert_eq!(r_dup.state, ReceiptState::Verified);
                assert_eq!(driver.write_count(), 1);

                let mut cmd_bad = cmd1;
                cmd_bad.args_digest = "tampered_digest".into();
                let r_bad = driver.apply(&lease, cmd_bad).await.unwrap();
                assert_eq!(r_bad.state, ReceiptState::Rejected);
                assert_eq!(r_bad.reject_code, Some(RejectCode::SequenceMismatch));
                assert_eq!(driver.write_count(), 1);
            }
            2 => {
                // Fault 2: Occluded window must reject with zero writes.
                driver.set_faults(FaultInjection {
                    occlude_on_seq: Some(1),
                    ..Default::default()
                });
                let r = driver
                    .apply(
                        &lease,
                        ApplyCommand {
                            lease_id: lease.lease_id.clone(),
                            epoch: lease.epoch,
                            seq: 1,
                            window_slot: 0,
                            window_id: driver.window_selection().window_id,
                            observation_id: obs.observation_id.clone(),
                            frame_id: None,
                            layout_epoch: obs.layout_epoch,
                            allow_foreground: true,
                            allow_clipboard_paste: false,
                            settle_timeout_ms: 100,
                            steps: vec![step],
                            observe_after: ObserveAfterMode::None,
                            args_digest: digest,
                        },
                    )
                    .await
                    .unwrap();
                assert_eq!(r.state, ReceiptState::Rejected);
                assert_eq!(r.reject_code, Some(RejectCode::OccludedByWindow));
                assert_eq!(driver.write_count(), 0);
            }
            3 => {
                // Fault 3: Human physical takeover interrupts immediately with zero writes.
                driver.set_faults(FaultInjection {
                    human_interrupt_on_seq: Some(1),
                    ..Default::default()
                });
                let r = driver
                    .apply(
                        &lease,
                        ApplyCommand {
                            lease_id: lease.lease_id.clone(),
                            epoch: lease.epoch,
                            seq: 1,
                            window_slot: 0,
                            window_id: driver.window_selection().window_id,
                            observation_id: obs.observation_id.clone(),
                            frame_id: None,
                            layout_epoch: obs.layout_epoch,
                            allow_foreground: true,
                            allow_clipboard_paste: false,
                            settle_timeout_ms: 100,
                            steps: vec![step],
                            observe_after: ObserveAfterMode::None,
                            args_digest: digest,
                        },
                    )
                    .await
                    .unwrap();
                assert_eq!(r.state, ReceiptState::Rejected);
                assert_eq!(r.reject_code, Some(RejectCode::HumanInterrupt));
                assert_eq!(driver.write_count(), 0);
            }
            _ => {
                // Fault 4: Concurrent second host writer is rejected while first lease is active,
                // and WS disconnect immediately revokes the lease so further writes fail.
                let conflict = runtime.leases().activate_lease(
                    iter + 2000,
                    "other_sess".into(),
                    "other_req".into(),
                    ComputerTargetKind::HostWindow,
                    vec![driver.window_selection()],
                    LeaseScope::BackgroundEdit,
                    ModalityGrant::AxOnly,
                    false,
                );
                assert!(conflict.is_err());

                let revoked = runtime
                    .leases()
                    .revoke_by_connection(iter + 1, StopReason::ConnectionClosed);
                assert_eq!(revoked, 1);
                assert!(lease.check_active().is_err());
            }
        }

        runtime
            .leases()
            .release_lease(&lease.lease_id, StopReason::UserCompleted);
    }
}

#[tokio::test]
async fn computer_bridge_disconnect_revokes_leases_and_fails_in_flight_rpcs() {
    let leases = Arc::new(ComputerLeaseManager::new(
        "d1".into(),
        test_owner(),
        enabled_cfg(),
    ));
    let bridge = Arc::new(ComputerBridge::new(leases.clone()));
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    bridge
        .register_connection(
            7,
            test_owner(),
            tx,
            ComputerRegisterArgs {
                capabilities: ComputerHelperCapabilities {
                    protocol_version: 1,
                    platform: "macos".into(),
                    arch: "arm64".into(),
                    helper_version: "0.17.1".into(),
                    ax_tree: true,
                    background_ax_write: true,
                    local_ocr: true,
                    single_window_capture: true,
                    foreground_input: true,
                    interruptible_input: true,
                    virtual_display: false,
                    sandbox_guest: false,
                },
                accessibility_granted: Some(true),
                screen_recording_granted: Some(true),
                warnings: Vec::new(),
            },
        )
        .unwrap();

    let lease = leases
        .activate_lease(
            7,
            "s1".into(),
            "r1".into(),
            ComputerTargetKind::HostWindow,
            vec![ComputerWindowSelection {
                window_id: "w1".into(),
                app_id: "com.apple.TextEdit".into(),
                app_name: "TextEdit".into(),
                title: "Doc".into(),
                pid: 42,
                process_start_ms: 100,
            }],
            LeaseScope::BackgroundEdit,
            ModalityGrant::AxOnly,
            false,
        )
        .unwrap();

    let bridge_clone = bridge.clone();
    let lease_clone = lease.clone();
    let apply_task = tokio::spawn(async move {
        bridge_clone
            .apply(
                &lease_clone,
                ApplyCommand {
                    lease_id: lease_clone.lease_id.clone(),
                    epoch: 1,
                    seq: 1,
                    window_slot: 0,
                    window_id: "w1".into(),
                    observation_id: "o1".into(),
                    frame_id: None,
                    layout_epoch: 1,
                    allow_foreground: false,
                    allow_clipboard_paste: false,
                    settle_timeout_ms: 1000,
                    steps: Vec::new(),
                    observe_after: ObserveAfterMode::None,
                    args_digest: "abc".into(),
                },
            )
            .await
            .unwrap()
    });

    let sent = rx.recv().await.unwrap();
    assert!(sent.rpc_id >= super::bridge::COMPUTER_RPC_ID_BASE);
    assert_eq!(sent.method, "computer/apply");

    // Simulate WebSocket drop while apply is in flight!
    bridge.disconnect_connection(7);

    let receipt = apply_task.await.unwrap();
    assert_eq!(receipt.state, ReceiptState::Unknown);
    assert!(!lease.is_active());
}
