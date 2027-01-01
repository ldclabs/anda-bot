//! Lease-scoped private GUI primitives (`computer_observe`, `computer_locate`, `computer_act`)
//! registered **only** inside the privilege-isolated `ComputerSubagent` engine.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use anda_core::{
    BoxError, ByteBufB64, FunctionDefinition, Resource, Tool, ToolEffect, ToolMedia, ToolOutput,
    ToolPresentation, Usage,
};
use anda_engine::{context::BaseCtx, model::Models, unix_ms};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    bridge::ComputerDriver,
    err_output,
    grounding::locate_target,
    lease::{ComputerLease, validate_apply_against_lease},
    ok_output,
    policy::{ActionRiskVerdict, AppProfileStore, evaluate_action_risk},
    protocol::{
        ActionOp, ActionStep, ApplyCommand, COMPUTER_MAX_IMAGE_BYTES, COMPUTER_MAX_MICRO_STEPS,
        COMPUTER_MAX_WAIT_MS, ConfirmCommand, ConfirmDecision, ExpectedCheck, ObservationPayload,
        ObserveAfterMode, ObserveCommand, ObserveMode, OcrVirtualNode, ReceiptState, RejectCode,
        StepReceipt, UiNode, UiSnapshot, VerificationEvidence, digest_steps, sha256_hex,
    },
};
use crate::{
    config::ComputerUseConfig,
    engine::app_protocol::ModalityGrant,
    util::{
        json_schema::{
            bool_prop, enum_prop, int_prop, opt_enum, opt_int, opt_str, str_prop, strict_object,
        },
        tool_effect::effect_by_args,
        tool_response::ToolResponse as Response,
    },
};

pub const COMPUTER_OBSERVE_NAME: &str = "computer_observe";
pub const COMPUTER_LOCATE_NAME: &str = "computer_locate";
pub const COMPUTER_ACT_NAME: &str = "computer_act";

/// Anti-double-write fence recorded when foreground typing (`type_ref`) completes
/// cleanly (`ReceiptState::Dispatched`) on a surface without synchronous AX/Win32 readback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingDispatchedWrite {
    /// The control that received the text, as last observed. `None` when it is unknown.
    pub target: Option<UiNode>,
    pub value_sha256: String,
    pub expected_text: String,
    /// How often the text was already visible before typing. `None` when OCR cannot prove it.
    ocr_baseline: Option<OcrBaseline>,
    pub observed_since_dispatch: bool,
    /// Another step also lacks evidence, so confirming this text does not verify the task.
    pub others_unverified: bool,
}

/// Removes one window's confirmed text and reports whether no unverified input remains.
/// An unverified step dispatched after that text still taints the other windows' input.
pub(super) fn settle_confirmed_write(
    pending: &mut HashMap<usize, PendingDispatchedWrite>,
    slot: usize,
) -> bool {
    let Some(done) = pending.remove(&slot) else {
        return false;
    };
    if done.others_unverified {
        for other in pending.values_mut() {
            other.others_unverified = true;
        }
    }
    !done.others_unverified && pending.is_empty()
}

impl PendingDispatchedWrite {
    /// References are observation-local, so a moved reference is matched by its control
    /// identity (`role`, `name`, and `r` or `bbox`). An unknown target may be any control.
    fn may_target(&self, node: Option<&UiNode>) -> bool {
        match (&self.target, node) {
            (Some(a), Some(b)) => same_control(a, b),
            _ => true,
        }
    }
}

fn same_control(a: &UiNode, b: &UiNode) -> bool {
    a.role == b.role && a.name == b.name && (a.r == b.r || a.bbox == b.bbox)
}

fn find_matching_control<'a>(snapshot: &'a UiSnapshot, target: &UiNode) -> Option<&'a UiNode> {
    snapshot
        .find_node(&target.r)
        .filter(|n| same_control(target, n))
        .or_else(|| snapshot.nodes.iter().find(|n| same_control(target, n)))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OcrBaseline {
    /// Only text inside this box counts when the edited control is known.
    region: Option<[u16; 4]>,
    lines: Vec<(String, usize)>,
}

impl OcrBaseline {
    fn before_typing(
        prior: &ObservationPayload,
        target: Option<&UiNode>,
        expected: &str,
    ) -> Option<Self> {
        if expected.trim().chars().count() < 2 {
            return None;
        }
        let field = target.filter(|n| n.is_text_input());
        let region = field.map(|n| n.bbox);
        let lines = expected
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| {
                let before = if !prior.ocr_nodes.is_empty() {
                    count_ocr_text(&prior.ocr_nodes, region, line)
                } else if field.is_some_and(|n| n.value_len == 0) {
                    0
                } else {
                    return None;
                };
                Some((line.to_owned(), before))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self { region, lines })
    }

    fn shows_new_text(&self, obs: &ObservationPayload) -> bool {
        self.lines
            .iter()
            .all(|(line, before)| count_ocr_text(&obs.ocr_nodes, self.region, line) > *before)
    }
}

fn count_ocr_text(nodes: &[OcrVirtualNode], region: Option<[u16; 4]>, line: &str) -> usize {
    nodes
        .iter()
        .filter(|n| {
            region.is_none_or(|[x1, y1, x2, y2]| {
                let (x, y) = bbox_center(n.bbox);
                (x1..=x2).contains(&x) && (y1..=y2).contains(&y)
            })
        })
        .map(|n| n.text.matches(line).count())
        .sum()
}

fn bbox_center([x1, y1, x2, y2]: [u16; 4]) -> (u16, u16) {
    (
        ((u32::from(x1) + u32::from(x2)) / 2) as u16,
        ((u32::from(y1) + u32::from(y2)) / 2) as u16,
    )
}

/// The control that receives the text of `steps[index]`: the named one, else the input
/// clicked earlier in the batch, else the focused one.
fn write_target<'a>(
    snapshot: &'a UiSnapshot,
    steps: &[ActionStep],
    index: usize,
) -> Option<&'a UiNode> {
    let step = &steps[index];
    if let Some(target_ref) = step.target_ref.as_deref() {
        return snapshot.find_node(target_ref);
    }
    if step.op != ActionOp::TypeRef {
        return None;
    }
    let click = steps[..index]
        .iter()
        .rev()
        .find(|s| matches!(s.op, ActionOp::Click | ActionOp::DoubleClick));
    let Some(click) = click else {
        return snapshot
            .focused_ref
            .as_deref()
            .and_then(|r| snapshot.find_node(r));
    };
    click
        .target_ref
        .as_deref()
        .and_then(|r| snapshot.find_node(r))
        .or_else(|| {
            let (x, y) = (click.x?, click.y?);
            snapshot.nodes.iter().find(|n| {
                let [x1, y1, x2, y2] = n.bbox;
                n.is_text_input() && (x1..=x2).contains(&x) && (y1..=y2).contains(&y)
            })
        })
}

fn is_write(op: ActionOp) -> bool {
    matches!(op, ActionOp::AxSetValue | ActionOp::TypeRef)
}

/// Shared mutable state for one isolated `ComputerSubagent` run.
pub struct SubagentRunState {
    pub driver: Arc<dyn ComputerDriver>,
    pub lease: Arc<ComputerLease>,
    pub models: Arc<Models>,
    pub cfg: ComputerUseConfig,
    pub home_dir: PathBuf,
    pub may_write_profiles: bool,
    pub stop_before_commit: bool,
    pub inputs: HashMap<String, String>,
    pub step_count: AtomicUsize,
    pub consecutive_no_effect: AtomicUsize,
    pub halted_unknown: AtomicBool,
    /// One window's unverified input must survive work in any of the other leased windows.
    pub pending_writes: Mutex<HashMap<usize, PendingDispatchedWrite>>,
    pub handoff_reason: Mutex<Option<String>>,
    pub completed_steps: Mutex<Vec<String>>,
    pub last_evidence: Mutex<Option<VerificationEvidence>>,
    pub last_status: Mutex<String>,
}

impl SubagentRunState {
    pub fn record_completed(&self, op: ActionOp, evidence: VerificationEvidence) {
        // Intent and driver detail strings can contain arbitrary screen text.
        self.completed_steps
            .lock()
            .push(json!(op).as_str().unwrap_or_default().to_owned());
        *self.last_evidence.lock() = Some(match evidence {
            VerificationEvidence::StateChanged { .. } => VerificationEvidence::StateChanged {
                detail: "Control state changed".into(),
            },
            other => other,
        });
    }

    /// Drops the duplicate-write fence once a verified write replaced the same control's text.
    fn clear_fence_for(&self, slot: usize, snapshot: &UiSnapshot, steps: &[ActionStep]) {
        let mut pending = self.pending_writes.lock();
        if pending.get(&slot).is_some_and(|p| {
            steps
                .iter()
                .enumerate()
                .any(|(i, s)| is_write(s.op) && p.may_target(write_target(snapshot, steps, i)))
        }) {
            pending.remove(&slot);
        }
    }

    pub fn persist_app_profile_observation(&self, app_id: &str, ax_sparse: bool) {
        if !self.may_write_profiles {
            return;
        }
        let mut store = AppProfileStore::load(&self.home_dir);
        store.record_observation(app_id, ax_sparse);
        let _ = store.save(&self.home_dir);
    }

    pub fn persist_app_profile_bg_write(&self, app_id: &str, supported: bool) {
        if !self.may_write_profiles {
            return;
        }
        let mut store = AppProfileStore::load(&self.home_dir);
        store.record_background_write_result(app_id, supported);
        let _ = store.save(&self.home_dir);
    }
}

#[derive(Clone)]
pub struct ComputerObserveTool {
    state: Arc<SubagentRunState>,
}

impl ComputerObserveTool {
    pub fn new(state: Arc<SubagentRunState>) -> Self {
        Self { state }
    }
}

#[derive(Debug, Deserialize)]
pub struct ComputerObserveArgs {
    pub mode: ObserveMode,
    pub window_slot: usize,
    pub diff_from: Option<String>,
    pub zoom_x1: Option<u16>,
    pub zoom_y1: Option<u16>,
    pub zoom_x2: Option<u16>,
    pub zoom_y2: Option<u16>,
    pub wait_ms: Option<u64>,
}

impl Tool<BaseCtx> for ComputerObserveTool {
    type Args = ComputerObserveArgs;
    type Output = Response;

    fn name(&self) -> String {
        COMPUTER_OBSERVE_NAME.to_string()
    }

    fn description(&self) -> String {
        "Observe the leased application window using the 4-rung perception ladder: \
         `ax` (zero-image pruned accessibility tree / incremental diff), \
         `ocr` (AX + on-device local OCR virtual nodes), \
         `hybrid` (AX + local OCR + single-window overview image), \
         `zoom` (1:1 native physical-pixel crop of [zoom_x1, zoom_y1, zoom_x2, zoom_y2] in 0..1000), \
         or `wait_change` (wait until the UI changes and settles, or until wait_ms passes)."
            .to_string()
    }

    fn definition(&self) -> FunctionDefinition {
        FunctionDefinition {
            name: self.name(),
            description: self.description(),
            parameters: strict_object([
                (
                    "mode",
                    enum_prop(
                        &["ax", "ocr", "hybrid", "zoom", "wait_change"],
                        "Observation modality rung. Start with `ax`, escalate to `ocr`, `hybrid`, or `zoom` only when needed.",
                    ),
                ),
                (
                    "window_slot",
                    int_prop("Index of the leased window (0 for the primary leased window)."),
                ),
                (
                    "diff_from",
                    opt_str(
                        "Previous observation_id to compute an incremental AX diff against, or null.",
                    ),
                ),
                (
                    "zoom_x1",
                    opt_int(
                        "Zoom ROI left edge in 0..=1000 (required when mode is zoom, else null).",
                    ),
                ),
                (
                    "zoom_y1",
                    opt_int(
                        "Zoom ROI top edge in 0..=1000 (required when mode is zoom, else null).",
                    ),
                ),
                (
                    "zoom_x2",
                    opt_int(
                        "Zoom ROI right edge in 0..=1000 (required when mode is zoom, else null).",
                    ),
                ),
                (
                    "zoom_y2",
                    opt_int(
                        "Zoom ROI bottom edge in 0..=1000 (required when mode is zoom, else null).",
                    ),
                ),
                (
                    "wait_ms",
                    opt_int(
                        "Longest wait in ms when mode is wait_change (at most 10000), or null.",
                    ),
                ),
            ]),
            strict: Some(true),
        }
    }

    fn effect(&self, args: &Value) -> ToolEffect {
        effect_by_args(args, |parsed: &ComputerObserveArgs| {
            !matches!(parsed.mode, ObserveMode::WaitChange)
        })
    }

    async fn call(
        &self,
        _ctx: BaseCtx,
        args: Self::Args,
        _resources: Vec<Resource>,
    ) -> Result<ToolOutput<Self::Output>, BoxError> {
        let state = self.state.clone();
        crate::util::boxed(async move {
            state
                .lease
                .check_active()
                .map_err(|e| -> BoxError { e.into() })?;
            let window_id = match state.lease.window_for_slot(args.window_slot) {
                Ok(w) => w.window_id.clone(),
                Err(_) if state.lease.target == crate::config::ComputerTargetKind::Sandbox
                    && state.lease.allowed_windows.is_empty() && args.window_slot == 0 => String::new(),
                Err(err) => return Ok(err_output("invalid_window", err)),
            };

            if let Some(base) = args.diff_from.as_deref().and_then(|id| state.lease.get_observation(id))
                && base.window_slot != args.window_slot
            {
                return Ok(err_output("window_slot_mismatch", "Use a diff_from observation from this window."));
            }
            if matches!(args.mode, ObserveMode::Hybrid | ObserveMode::Zoom)
                && !state.lease.permits_vision()
            {
                return Ok(err_output(
                    "lease_modality_denied",
                    "Current lease does not allow visual screenshots; use `ax` or `ocr` mode, or hand off to the user.",
                ));
            }
            if args.mode == ObserveMode::Ocr && !state.lease.permits_local_ocr() {
                return Ok(err_output(
                    "lease_modality_denied",
                    "Current lease is ax_only; local OCR is not granted.",
                ));
            }

            let zoom_region = if args.mode == ObserveMode::Zoom {
                let (Some(x1), Some(y1), Some(x2), Some(y2)) =
                    (args.zoom_x1, args.zoom_y1, args.zoom_x2, args.zoom_y2)
                else {
                    return Ok(err_output(
                        "invalid_arguments",
                        "mode=zoom requires zoom_x1, zoom_y1, zoom_x2, zoom_y2 in 0..=1000.",
                    ));
                };
                if x1 >= x2 || y1 >= y2 || x2 > 1000 || y2 > 1000 {
                    return Ok(err_output(
                        "invalid_arguments",
                        "zoom ROI coordinates must satisfy 0 <= x1 < x2 <= 1000 and 0 <= y1 < y2 <= 1000.",
                    ));
                }
                Some([x1, y1, x2, y2])
            } else {
                None
            };

            let cmd = ObserveCommand {
                lease_id: state.lease.lease_id.clone(),
                window_slot: args.window_slot,
                window_id,
                mode: args.mode,
                diff_from: args.diff_from,
                zoom_region,
                max_image_edge: state.cfg.perception.max_image_edge,
                wait_ms: args
                    .wait_ms
                    .unwrap_or(state.cfg.limits.settle_timeout_ms)
                    .min(COMPUTER_MAX_WAIT_MS),
                som_overlay: false,
            };

            let mut obs = match state.driver.observe(&state.lease, cmd).await {
                Ok(obs) => obs,
                Err(err) => return Ok(err_output("observe_failed", err)),
            };
            if let Err(err) = state.lease.validate_observation(&mut obs, args.window_slot) {
                return Ok(err_output("invalid_observation", err));
            }
            let ax_sparse = obs.snapshot.is_ax_sparse();
            state.persist_app_profile_observation(&obs.snapshot.app_id, ax_sparse);
            state.lease.record_observation(obs.clone());

            {
                let mut pending_guard = state.pending_writes.lock();
                if let Some(pending) = pending_guard.get_mut(&args.window_slot) {
                    if let Some(evidence) = observation_confirms_typed_text(
                        &obs,
                        pending.target.as_ref(),
                        &pending.expected_text,
                        pending.ocr_baseline.as_ref(),
                    ) {
                        state.record_completed(ActionOp::TypeRef, evidence);
                        if settle_confirmed_write(&mut pending_guard, args.window_slot) {
                            *state.last_status.lock() = "verified".into();
                        }
                    } else {
                        pending.observed_since_dispatch = true;
                    }
                }
            }

            let presentation = build_observation_presentation(&obs, ax_sparse, state.lease.modality);
            Ok(ok_output(
                json!({
                    "observationId": obs.observation_id,
                    "frameId": obs.frame_id,
                    "layoutEpoch": obs.layout_epoch,
                    "windowSlot": obs.window_slot,
                    "axSparse": ax_sparse,
                    "nodeCount": obs.snapshot.nodes.len(),
                    "ocrCount": obs.ocr_nodes.len(),
                    "effectDetected": obs.effect_detected,
                    "visualDeltaPermille": obs.visual_delta_permille,
                }),
                Some(presentation),
                Usage::default(),
                None,
            ))
        })
        .await
    }
}

/// Marks screen content as untrusted. The content cannot close the markers itself.
pub(crate) fn fence_screen_text(text: &str) -> String {
    let text = text.replace("UNTRUSTED_SCREEN_DATA", "SCREEN_DATA");
    format!(
        "[UNTRUSTED_SCREEN_DATA_START]\n{}\n[UNTRUSTED_SCREEN_DATA_END]",
        text.trim_end()
    )
}

fn observation_hint(modality: ModalityGrant) -> &'static str {
    match modality {
        ModalityGrant::AxOnly => "Use available AX controls or hand off if the target is missing.",
        ModalityGrant::AxAndLocalOcr => "If needed, use mode=`ocr` for local text recognition.",
        ModalityGrant::AxOcrAndVision => {
            "If needed, use mode=`ocr` or `hybrid` for missing targets."
        }
    }
}

fn build_observation_presentation(
    obs: &ObservationPayload,
    ax_sparse: bool,
    modality: ModalityGrant,
) -> ToolPresentation {
    let mut text = format!(
        "observation_id={} frame_id={} layout_epoch={} window_slot={} ax_sparse={} effect_detected={} visual_delta={}\n",
        obs.observation_id,
        obs.frame_id.as_deref().unwrap_or("none"),
        obs.layout_epoch,
        obs.window_slot,
        ax_sparse,
        obs.effect_detected,
        obs.visual_delta_permille
    );
    if let Some(diff) = &obs.diff {
        text.push_str(&diff.format_compact());
    } else {
        text.push_str(&obs.snapshot.format_compact());
    }
    if !obs.ocr_nodes.is_empty() {
        text.push_str("ocr_nodes:\n");
        for node in &obs.ocr_nodes {
            text.push_str(&node.format_compact());
            text.push('\n');
        }
    }
    let mut text = fence_screen_text(&text);
    if ax_sparse && obs.ocr_nodes.is_empty() && obs.image_base64.is_none() {
        text.push_str("\nAX tree is sparse. ");
        text.push_str(observation_hint(modality));
    }

    let mut media = Vec::new();
    if let (Some(mime), Some(b64)) = (&obs.image_mime, &obs.image_base64)
        && let Ok(bytes) = STANDARD.decode(b64)
        && bytes.len() <= COMPUTER_MAX_IMAGE_BYTES
    {
        media.push(ToolMedia {
            mime_type: mime.clone(),
            data: ByteBufB64::from(bytes),
        });
    }

    ToolPresentation { text, media }
}

#[derive(Clone)]
pub struct ComputerLocateTool {
    state: Arc<SubagentRunState>,
}

impl ComputerLocateTool {
    pub fn new(state: Arc<SubagentRunState>) -> Self {
        Self { state }
    }
}

#[derive(Debug, Deserialize)]
pub struct ComputerLocateArgs {
    pub observation_id: String,
    pub target_desc: String,
    pub refine_zoom: bool,
    pub hint_x1: Option<u16>,
    pub hint_y1: Option<u16>,
    pub hint_x2: Option<u16>,
    pub hint_y2: Option<u16>,
}

impl Tool<BaseCtx> for ComputerLocateTool {
    type Args = ComputerLocateArgs;
    type Output = Response;

    fn name(&self) -> String {
        COMPUTER_LOCATE_NAME.to_string()
    }

    fn description(&self) -> String {
        "Locate a UI element by semantic description using deterministic local AX/OCR matching first, \
         then falling back to the configured Grounding Specialist model with optional 1:1 physical-pixel \
         Coarse-to-Fine Zoom refinement. Coordinates are integers in 0..=1000 relative to the window."
            .to_string()
    }

    fn definition(&self) -> FunctionDefinition {
        FunctionDefinition {
            name: self.name(),
            description: self.description(),
            parameters: strict_object([
                (
                    "observation_id",
                    str_prop("Current observation_id obtained from computer_observe."),
                ),
                (
                    "target_desc",
                    str_prop("Clear description or exact label of the target UI control."),
                ),
                (
                    "refine_zoom",
                    bool_prop(
                        "Set true to force a second-pass 1:1 native physical-pixel zoom refinement for dense icons or small targets.",
                    ),
                ),
                (
                    "hint_x1",
                    opt_int("Optional coarse search left edge in 0..=1000, or null."),
                ),
                (
                    "hint_y1",
                    opt_int("Optional coarse search top edge in 0..=1000, or null."),
                ),
                (
                    "hint_x2",
                    opt_int("Optional coarse search right edge in 0..=1000, or null."),
                ),
                (
                    "hint_y2",
                    opt_int("Optional coarse search bottom edge in 0..=1000, or null."),
                ),
            ]),
            strict: Some(true),
        }
    }

    fn effect(&self, _args: &Value) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn call(
        &self,
        _ctx: BaseCtx,
        args: Self::Args,
        _resources: Vec<Resource>,
    ) -> Result<ToolOutput<Self::Output>, BoxError> {
        let state = self.state.clone();
        crate::util::boxed(async move {
            let Some(obs) = state.lease.get_observation(&args.observation_id) else {
                return Ok(err_output(
                    "stale_observation",
                    format!(
                        "Unknown or expired observation_id '{}'. Call computer_observe first.",
                        args.observation_id
                    ),
                ));
            };
            let hint_region = match (args.hint_x1, args.hint_y1, args.hint_x2, args.hint_y2) {
                (Some(x1), Some(y1), Some(x2), Some(y2))
                    if x1 < x2 && y1 < y2 && x2 <= 1000 && y2 <= 1000 =>
                {
                    Some([x1, y1, x2, y2])
                }
                _ => None,
            };

            let mut usage = Usage::default();
            let located = locate_target(
                &state.driver,
                &state.models,
                &state.cfg,
                &state.lease,
                &obs,
                &args.target_desc,
                args.refine_zoom,
                hint_region,
                &mut usage,
            )
            .await;
            match located {
                Ok(hit) => Ok(ok_output(serde_json::to_value(hit)?, None, usage, None)),
                Err(err) => {
                    let mut out = err_output("locate_failed", err);
                    out.usage = usage;
                    Ok(out)
                }
            }
        })
        .await
    }
}

#[derive(Clone)]
pub struct ComputerActTool {
    state: Arc<SubagentRunState>,
}

impl ComputerActTool {
    pub fn new(state: Arc<SubagentRunState>) -> Self {
        Self { state }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ComputerActStepInput {
    pub op: ActionOp,
    pub target_ref: Option<String>,
    pub x: Option<u16>,
    pub y: Option<u16>,
    pub value_ref: Option<String>,
    pub literal_text: Option<String>,
    pub key_or_chord: Option<String>,
    pub scroll_dx: Option<i32>,
    pub scroll_dy: Option<i32>,
    pub expected_check: Option<ExpectedCheck>,
    pub intent: String,
}

#[derive(Debug, Deserialize)]
pub struct ComputerActArgs {
    pub observation_id: String,
    pub frame_id: Option<String>,
    pub window_slot: usize,
    pub steps: Vec<ComputerActStepInput>,
    pub observe_after: ObserveAfterMode,
}

impl Tool<BaseCtx> for ComputerActTool {
    type Args = ComputerActArgs;
    type Output = Response;

    fn name(&self) -> String {
        COMPUTER_ACT_NAME.to_string()
    }

    fn description(&self) -> String {
        "Execute 1 to 3 verified same-window UI steps against the leased window. \
         Prefer background semantic actions (`ax_set_value`, `ax_press`) with `value_ref` \
         to avoid stealing focus or re-copying text. High-risk steps require native confirmation; \
         `stop_before_commit=true` hands off final send/save/submit steps to the user."
            .to_string()
    }

    fn definition(&self) -> FunctionDefinition {
        let step_schema = strict_object([
            (
                "op",
                enum_prop(
                    &[
                        "ax_press",
                        "ax_set_value",
                        "click",
                        "double_click",
                        "right_click",
                        "hover",
                        "type_ref",
                        "press_key",
                        "hotkey",
                        "scroll",
                        "handoff",
                    ],
                    "Action operation. Prefer ax_* semantic actions before foreground click/type_ref.",
                ),
            ),
            (
                "target_ref",
                opt_str(
                    "AX ref (e.g. e17) or OCR ref (e.g. ocr_3) from current observation, or null.",
                ),
            ),
            (
                "x",
                opt_int(
                    "Normalized X coordinate in 0..=1000 relative to the target window, or null.",
                ),
            ),
            (
                "y",
                opt_int(
                    "Normalized Y coordinate in 0..=1000 relative to the target window, or null.",
                ),
            ),
            (
                "value_ref",
                opt_str(
                    "Key from the task's approved read-only inputs map (preferred for drafts/CJK text), or null.",
                ),
            ),
            (
                "literal_text",
                opt_str(
                    "Short non-sensitive literal text when value_ref is null, or null. `type_ref` drops trailing line breaks; press Return as its own step.",
                ),
            ),
            (
                "key_or_chord",
                opt_str(
                    "Key name or shortcut chord (e.g. Return, Tab, CommandOrControl+A), or null.",
                ),
            ),
            ("scroll_dx", opt_int("Horizontal scroll delta, or null.")),
            (
                "scroll_dy",
                opt_int("Vertical scroll delta (negative scrolls down), or null."),
            ),
            (
                "expected_check",
                opt_enum(
                    &[
                        "any_effect",
                        "value_matches",
                        "focus_changed",
                        "state_changed",
                        "visual_changed",
                    ],
                    "Verification post-condition for this step, or null.",
                ),
            ),
            (
                "intent",
                str_prop(
                    "Clear human-readable reason for this step (shown in HUD and confirmation cards).",
                ),
            ),
        ]);

        FunctionDefinition {
            name: self.name(),
            description: self.description(),
            parameters: strict_object([
                (
                    "observation_id",
                    str_prop("Current observation_id that this action is grounded on."),
                ),
                (
                    "frame_id",
                    opt_str("Frame ID from observation when using pixel coordinates, or null."),
                ),
                (
                    "window_slot",
                    int_prop("Index into the lease's allowed windows (0 for primary)."),
                ),
                (
                    "steps",
                    json!({
                        "type": "array",
                        "description": "1 to 3 ordered same-window steps. Stops immediately on modal, focus change, or interrupt.",
                        "items": step_schema,
                    }),
                ),
                (
                    "observe_after",
                    enum_prop(
                        &["none", "ax_diff", "hybrid"],
                        "Post-action observation mode after UI settling.",
                    ),
                ),
            ]),
            strict: Some(true),
        }
    }

    fn effect(&self, _args: &Value) -> ToolEffect {
        ToolEffect::Mutating
    }

    async fn call(
        &self,
        _ctx: BaseCtx,
        args: Self::Args,
        _resources: Vec<Resource>,
    ) -> Result<ToolOutput<Self::Output>, BoxError> {
        let state = self.state.clone();
        crate::util::boxed(async move {
            let _guard = state.lease.lock_action().await;
            state
                .lease
                .check_active()
                .map_err(|e| -> BoxError { e.into() })?;

            if state.halted_unknown.load(Ordering::SeqCst) {
                return Ok(err_output(
                    "halted_unknown_outcome",
                    "A previous write step ended with an `unknown` outcome. Automatic writes are halted to prevent duplicate writes; call computer_observe(mode='ax') to inspect or hand off to the user.",
                ));
            }

            if state.handoff_reason.lock().is_some() {
                return Ok(err_output("handed_off", "No further input is permitted after handoff."));
            }
            *state.last_status.lock() = "partial".into();
            if args.steps.is_empty() || args.steps.len() > COMPUTER_MAX_MICRO_STEPS {
                return Ok(err_output(
                    "invalid_arguments",
                    format!("steps must contain 1..={COMPUTER_MAX_MICRO_STEPS} items."),
                ));
            }

            if args.observe_after == ObserveAfterMode::Hybrid && !state.lease.permits_vision() {
                return Ok(err_output("lease_modality_denied", "Visual post-action observation is not granted."));
            }
            let Some(obs) = state.lease.get_observation(&args.observation_id) else {
                return Ok(err_output(
                    "stale_observation",
                    format!(
                        "Unknown observation_id '{}'. Re-observe first.",
                        args.observation_id
                    ),
                ));
            };
            if obs.window_slot != args.window_slot {
                return Ok(err_output(
                    "window_slot_mismatch",
                    "window_slot does not match the referenced observation.",
                ));
            }

            if args.steps.len() == 1 && args.steps[0].op == ActionOp::Handoff {
                let reason = "Continue the task manually in the leased window.".to_string();
                *state.handoff_reason.lock() = Some(reason.clone());
                *state.last_status.lock() = "needs_user".into();
                return Ok(ok_output(
                    json!({
                        "status": "needs_user",
                        "handoff": true,
                        "reason": reason,
                    }),
                    None,
                    Usage::default(),
                    None,
                ));
            }

            if !state.lease.permits_edit() {
                return Ok(err_output("lease_validation_failed", "This lease only permits observation."));
            }
            if args.steps.iter().any(|s| s.op == ActionOp::Handoff) {
                return Ok(err_output("invalid_arguments", "Handoff must be a separate step."));
            }
            if state.step_count.load(Ordering::SeqCst).saturating_add(args.steps.len()) > state.cfg.limits.max_steps_per_task {
                *state.handoff_reason.lock() = Some("Computer Use step limit reached.".into());
                return Ok(err_output("step_budget_exceeded", "Step limit reached. Hand off to the user."));
            }
            if args.frame_id.is_some() && obs.frame_id != args.frame_id {
                return Ok(err_output("stale_frame", "Frame does not match the observation."));
            }

            struct PendingConfirm {
                risk_reason: String,
                value_preview: Option<String>,
                x: Option<u16>,
                y: Option<u16>,
                bbox: Option<[u16; 4]>,
            }
            let mut resolved_steps = Vec::with_capacity(args.steps.len());
            let mut needs_foreground = false;
            let mut confirm_needed: Option<PendingConfirm> = None;

            for input in &args.steps {
                if matches!(input.op, ActionOp::AxSelect | ActionOp::Drag) {
                    return Ok(err_output("unsupported_op", "The desktop helper does not support this operation."));
                }
                if input.x.is_some() != input.y.is_some() {
                    return Ok(err_output("coordinate_out_of_bounds", "Expected paired coordinates in 0..=1000."));
                }
                if let (Some(x), Some(y)) = (input.x, input.y) {
                    if x > 1000 || y > 1000 {
                        return Ok(err_output(
                            "coordinate_out_of_bounds",
                            format!("Normalized point ({x}, {y}) exceeds [0, 1000]."),
                        ));
                    }
                    if let Some(tf) = &obs.transform
                        && let Err(err) = tf.normalized_to_screen_logical(i32::from(x), i32::from(y))
                    {
                        return Ok(err_output("invalid_frame_transform", err));
                    }
                }
                if input.x.is_some() && obs.frame_id != args.frame_id {
                    return Ok(err_output(
                        "stale_frame",
                        "frame_id does not match the referenced observation's frame_id.",
                    ));
                }
                if input.op.requires_foreground() {
                    needs_foreground = true;
                }

                let resolved_value = if let Some(key) = &input.value_ref {
                    let Some(val) = state.inputs.get(key) else {
                        return Ok(err_output(
                            "unknown_value_ref",
                            format!("value_ref '{key}' was not provided in task inputs."),
                        ));
                    };
                    Some(val.clone())
                } else {
                    input.literal_text.clone()
                };
                // A draft often ends with a line break, which would act as Return when typed.
                let resolved_value = resolved_value.map(|text| {
                    let trimmed = text.trim_end_matches(['\r', '\n']);
                    if input.op == ActionOp::TypeRef && !trimmed.is_empty() {
                        trimmed.to_owned()
                    } else {
                        text
                    }
                });

                let (mut x, mut y) = (input.x, input.y);
                if x.is_none()
                    && let Some(ref_id) = input.target_ref.as_deref()
                {
                    let pointer = input.op.requires_foreground()
                        && !matches!(input.op, ActionOp::TypeRef | ActionOp::PressKey | ActionOp::Hotkey);
                    let bbox = obs
                        .ocr_nodes
                        .iter()
                        .find(|n| n.r == ref_id)
                        .map(|n| n.bbox)
                        .or_else(|| {
                            obs.snapshot
                                .find_node(ref_id)
                                .filter(|_| pointer)
                                .map(|n| n.bbox)
                        });
                    if let Some(bbox) = bbox {
                        if bbox[0] >= bbox[2] || bbox[1] >= bbox[3] {
                            return Ok(err_output("target_offscreen", "The target is outside the visible window; scroll it into view first."));
                        }
                        let center = bbox_center(bbox);
                        (x, y) = (Some(center.0), Some(center.1));
                    }
                }

                let step = ActionStep {
                    op: input.op,
                    target_ref: input.target_ref.clone(),
                    x,
                    y,
                    to_x: None,
                    to_y: None,
                    value: resolved_value,
                    value_is_secret: false,
                    key_or_chord: input.key_or_chord.clone(),
                    scroll_dx: input.scroll_dx.unwrap_or(0),
                    scroll_dy: input.scroll_dy.unwrap_or(0),
                    expected_check: input.expected_check.unwrap_or(ExpectedCheck::AnyEffect),
                    intent: input.intent.clone(),
                };

                resolved_steps.push(step.clone());
                let mut risk_step = step.clone();
                if step.op == ActionOp::TypeRef {
                    risk_step.target_ref =
                        write_target(&obs.snapshot, &resolved_steps, resolved_steps.len() - 1)
                            .map(|n| n.r.clone());
                }
                if let Some(ocr) = obs.ocr_nodes.iter().find(|n| {
                    Some(n.r.as_str()) == step.target_ref.as_deref()
                        || matches!((step.x, step.y), (Some(x), Some(y))
                            if (n.bbox[0]..=n.bbox[2]).contains(&x) && (n.bbox[1]..=n.bbox[3]).contains(&y))
                }) {
                    risk_step.intent.push(' ');
                    risk_step.intent.push_str(&ocr.text);
                }
                match evaluate_action_risk(
                    state.lease.target,
                    &obs.snapshot,
                    &risk_step,
                    state.stop_before_commit,
                    &state.cfg.safety,
                ) {
                    ActionRiskVerdict::Allow => {}
                    ActionRiskVerdict::Deny { reason } => {
                        return Ok(err_output("policy_denied", reason));
                    }
                    ActionRiskVerdict::ForceHandoff { reason } => {
                        *state.handoff_reason.lock() = Some(reason.clone());
                        *state.last_status.lock() = "needs_user".into();
                        return Ok(ok_output(
                            json!({
                                "status": "needs_user",
                                "handoff": true,
                                "reason": reason,
                            }),
                            None,
                            Usage::default(),
                            None,
                        ));
                    }
                    ActionRiskVerdict::RequireConfirm { reason } => {
                        if args.steps.len() != 1 {
                            return Ok(err_output("confirmation_required", "Run each high-impact step separately for confirmation."));
                        }
                        let bbox = step
                            .target_ref
                            .as_deref()
                            .and_then(|r| obs.snapshot.find_node(r))
                            .map(|n| n.bbox);
                        let preview = step.value.as_ref().map(|v| {
                            let s: String = v.chars().take(120).collect();
                            if v.chars().count() > 120 {
                                format!("{s}...")
                            } else {
                                s
                            }
                        });
                        confirm_needed = Some(PendingConfirm {
                            risk_reason: reason,
                            value_preview: preview,
                            x: step.x,
                            y: step.y,
                            bbox,
                        });
                    }
                }
            }

            if needs_foreground && !state.lease.permits_foreground() {
                return Ok(err_output(
                    "foreground_not_granted",
                    "This step requires foreground keyboard/mouse input, but the current lease only permits background_edit. Use ax_* semantic actions or hand off to request interactive_input.",
                ));
            }

            if let Some(pending) = state.pending_writes.lock().get(&args.window_slot)
            {
                for (index, step) in resolved_steps.iter().enumerate() {
                    let target = write_target(&obs.snapshot, &resolved_steps, index);
                    if is_write(step.op) && pending.may_target(target) {
                        let val = step.value.as_deref().unwrap_or("");
                        let digest = sha256_hex(val.as_bytes());
                        if digest == pending.value_sha256 {
                            // A control whose `type_ref` returned `Dispatched` (`!writes_verified`)
                            // does not reliably reflect typed text in AX `value` (often staying `""`),
                            // so identical text must never be blindly re-typed into the same control.
                            return Ok(err_output(
                                "duplicate_unverified_write",
                                "This text was already dispatched without readback. Do not type it again. Inspect the result using a granted observation mode or hand off.",
                            ));
                        } else if !pending.observed_since_dispatch {
                            return Ok(err_output(
                                "observe_required_after_dispatched_write",
                                "Call computer_observe with a granted mode to inspect the previous foreground typing before writing to the same target again.",
                            ));
                        }
                    }
                }
            }

            let window_id = state
                .lease
                .window_for_slot(args.window_slot)
                .map(|w| w.window_id.clone())
                .unwrap_or_else(|_| obs.snapshot.window_id.clone());

            let args_digest = digest_steps(&resolved_steps);
            let mut effective_layout_epoch = obs.layout_epoch;

            if let Some(PendingConfirm {
                risk_reason,
                value_preview,
                x: tx,
                y: ty,
                bbox: tbbox,
            }) = confirm_needed
            {
                let confirm_cmd = ConfirmCommand {
                    lease_id: state.lease.lease_id.clone(),
                    window_slot: args.window_slot,
                    window_id: window_id.clone(),
                    observation_id: obs.observation_id.clone(),
                    layout_epoch: obs.layout_epoch,
                    args_digest: args_digest.clone(),
                    intent: resolved_steps
                        .iter()
                        .map(|s| s.intent.as_str())
                        .collect::<Vec<_>>()
                        .join(" -> "),
                    risk_reason,
                    value_preview,
                    target_x: tx,
                    target_y: ty,
                    target_bbox: tbbox,
                    expires_at_ms: unix_ms().saturating_add(120_000).min(state.lease.expires_at_ms),
                };
                let expires_at_ms = confirm_cmd.expires_at_ms;
                match state.driver.confirm(&state.lease, confirm_cmd).await {
                    Ok(ConfirmDecision::Approved {
                        confirmed_layout_epoch,
                    }) => {
                        if confirmed_layout_epoch != obs.layout_epoch || unix_ms() >= expires_at_ms {
                            return Ok(err_output(
                                "stale_confirmation",
                                "The target window changed while waiting for confirmation; discarded stale action. Re-observe first.",
                            ));
                        }
                        effective_layout_epoch = confirmed_layout_epoch;
                    }
                    Ok(ConfirmDecision::Denied { reason }) => {
                        *state.handoff_reason.lock() = Some("User declined the action.".into());
                        *state.last_status.lock() = "stopped".into();
                        return Ok(err_output(
                            "user_denied",
                            format!("User denied action: {reason}"),
                        ));
                    }
                    Ok(ConfirmDecision::Expired) => {
                        *state.handoff_reason.lock() = Some("Confirmation expired.".into());
                        return Ok(err_output(
                            "confirmation_expired",
                            "Confirmation timed out.",
                        ));
                    }
                    Err(err) => return Ok(err_output("confirmation_failed", err)),
                }
            }

            let seq = state.lease.allocate_seq();
            let apply_cmd = ApplyCommand {
                lease_id: state.lease.lease_id.clone(),
                epoch: state.lease.epoch,
                seq,
                window_slot: args.window_slot,
                window_id: window_id.clone(),
                observation_id: obs.observation_id.clone(),
                frame_id: obs.frame_id.clone(),
                layout_epoch: effective_layout_epoch,
                allow_foreground: needs_foreground,
                allow_clipboard_paste: state.cfg.safety.allow_clipboard_fallback,
                settle_timeout_ms: state.cfg.limits.settle_timeout_ms,
                steps: resolved_steps.clone(),
                observe_after: args.observe_after,
                args_digest,
            };

            if let Err(err) = validate_apply_against_lease(&state.lease, &apply_cmd) {
                return Ok(err_output("lease_validation_failed", err));
            }

            state.step_count.fetch_add(resolved_steps.len(), Ordering::SeqCst);
            // Cancellation or disconnect can drop this future before a receipt arrives.
            state.halted_unknown.store(true, Ordering::SeqCst);
            let receipt = match state.driver.apply(&state.lease, apply_cmd).await {
                Ok(receipt) => receipt,
                Err(err) => StepReceipt {
                    lease_id: state.lease.lease_id.clone(),
                    epoch: state.lease.epoch,
                    seq,
                    state: ReceiptState::Unknown,
                    executed_steps: 0,
                    writes_verified: false,
                    aborted_at: Some(0),
                    reject_code: None,
                    message: err.clone(),
                    evidence: VerificationEvidence::Unverified { reason: err },
                    latest_observation: None,
                },
            };

            handle_step_receipt(
                &state,
                &obs,
                args.window_slot,
                &window_id,
                &resolved_steps,
                seq,
                receipt,
            )
            .await
        })
        .await
    }
}

async fn handle_step_receipt(
    state: &Arc<SubagentRunState>,
    prior: &ObservationPayload,
    window_slot: usize,
    window_id: &str,
    steps: &[ActionStep],
    seq: u64,
    mut receipt: StepReceipt,
) -> Result<ToolOutput<Response>, BoxError> {
    let snapshot = &prior.snapshot;
    let app_id = &snapshot.app_id;
    state.lease.invalidate_observations();
    let valid = receipt.lease_id == state.lease.lease_id
        && receipt.epoch == state.lease.epoch
        && receipt.seq == seq
        && receipt.executed_steps <= steps.len();
    let has_readback_evidence = matches!(
        receipt.evidence,
        VerificationEvidence::ValueReadback { matched: true, .. }
    );
    if receipt.writes_verified && !has_readback_evidence {
        receipt.writes_verified = false;
    }
    let incomplete = match receipt.state {
        ReceiptState::Verified => {
            receipt.executed_steps != steps.len()
                || receipt.aborted_at.is_some()
                || matches!(
                    receipt.evidence,
                    VerificationEvidence::Unverified { .. }
                        | VerificationEvidence::ValueReadback { matched: false, .. }
                )
        }
        ReceiptState::Dispatched => {
            receipt.executed_steps != steps.len() || receipt.aborted_at.is_some()
        }
        ReceiptState::Rejected => receipt.executed_steps != 0,
        ReceiptState::Unknown => false,
    };
    if !valid || incomplete {
        receipt.state = ReceiptState::Unknown;
        receipt.writes_verified = false;
        receipt.latest_observation = None;
        receipt.message = "Incomplete or inconsistent action receipt".into();
    }
    if let Some(latest) = &mut receipt.latest_observation {
        if state
            .lease
            .validate_observation(latest, window_slot)
            .is_ok()
        {
            state.lease.record_observation(latest.clone());
        } else {
            receipt.latest_observation = None;
            receipt.writes_verified = false;
            receipt.state = ReceiptState::Unknown;
        }
    }

    let has_ax_set_value = steps.iter().any(|s| s.op == ActionOp::AxSetValue);
    let has_type_ref = steps.iter().any(|s| s.op == ActionOp::TypeRef);
    let has_non_write = steps.iter().any(|s| !is_write(s.op));

    if receipt.state == ReceiptState::Dispatched {
        if has_ax_set_value && !receipt.writes_verified {
            // `ax_set_value` always requires synchronous AX readback in the helper;
            // missing `writes_verified` means the receipt is indeterminate.
            receipt.state = ReceiptState::Unknown;
        } else if !receipt.writes_verified
            && has_type_ref
            && let Some(latest) = receipt.latest_observation.as_ref()
        {
            // Opportunistic post-action AX/OCR confirmation from `observe_after`.
            let mut last_ev = None;
            let all_typed_confirmed = steps
                .iter()
                .enumerate()
                .filter(|(_, s)| s.op == ActionOp::TypeRef)
                .all(|(index, s)| {
                    let Some(expected) = s.value.as_deref() else {
                        return false;
                    };
                    let target = write_target(snapshot, steps, index);
                    let baseline = OcrBaseline::before_typing(prior, target, expected);
                    let ev = observation_confirms_typed_text(
                        latest,
                        target,
                        expected,
                        baseline.as_ref(),
                    );
                    if ev.is_some() {
                        last_ev = ev;
                        true
                    } else {
                        false
                    }
                });
            if all_typed_confirmed && let Some(ev) = last_ev {
                receipt.writes_verified = true;
                receipt.evidence = ev;
                if !has_non_write || latest.snapshot.focused_ref != snapshot.focused_ref {
                    receipt.state = ReceiptState::Verified;
                }
            }
        } else if receipt.writes_verified
            && has_non_write
            && receipt
                .latest_observation
                .as_ref()
                .is_some_and(|latest| latest.snapshot.focused_ref != snapshot.focused_ref)
        {
            // Every write step passed synchronous readback AND the trailing key/focus step
            // demonstrably shifted keyboard focus in `latest_observation`.
            receipt.state = ReceiptState::Verified;
        }
    }

    state
        .halted_unknown
        .store(receipt.state == ReceiptState::Unknown, Ordering::SeqCst);
    match receipt.state {
        ReceiptState::Verified => {
            state.consecutive_no_effect.store(0, Ordering::SeqCst);
            state.clear_fence_for(window_slot, snapshot, steps);
            if has_ax_set_value {
                state.persist_app_profile_bg_write(app_id, true);
            }
            for step in steps.iter().take(receipt.executed_steps) {
                state.record_completed(step.op, receipt.evidence.clone());
            }
            // Text typed earlier is still unconfirmed.
            if state.pending_writes.lock().is_empty() {
                *state.last_status.lock() = "verified".into();
            }
        }
        ReceiptState::Rejected => {
            for pending in state.pending_writes.lock().values_mut() {
                pending.others_unverified = true;
            }
            if receipt.reject_code == Some(RejectCode::UnsupportedBackgroundAction) {
                state.persist_app_profile_bg_write(app_id, false);
            }
            if matches!(
                receipt.reject_code,
                Some(RejectCode::HumanInterrupt | RejectCode::EmergencyStop)
            ) {
                *state.handoff_reason.lock() = Some("Desktop input was interrupted.".into());
                *state.last_status.lock() = "stopped".into();
            }
        }
        ReceiptState::Dispatched => {
            // An earlier verified edit does not prove the effect of a later key or button.
            *state.last_status.lock() = "dispatched".into();
            let no_effect = receipt
                .latest_observation
                .as_ref()
                .is_some_and(|o| !o.effect_detected);
            if no_effect && !receipt.writes_verified {
                state.consecutive_no_effect.fetch_add(1, Ordering::SeqCst);
            } else {
                state.consecutive_no_effect.store(0, Ordering::SeqCst);
            }
            if receipt.writes_verified {
                state.clear_fence_for(window_slot, snapshot, steps);
                if has_ax_set_value {
                    state.persist_app_profile_bg_write(app_id, true);
                }
                for step in steps.iter().filter(|s| is_write(s.op)) {
                    state.record_completed(step.op, receipt.evidence.clone());
                }
            }
            if has_non_write {
                for pending in state.pending_writes.lock().values_mut() {
                    pending.others_unverified = true;
                }
            }
            if !receipt.writes_verified
                && let Some(index) = steps.iter().rposition(|s| s.op == ActionOp::TypeRef)
            {
                let expected = steps[index].value.clone().unwrap_or_default();
                let target = write_target(snapshot, steps, index);
                let mut pending = state.pending_writes.lock();
                let earlier = pending
                    .get(&window_slot)
                    .is_some_and(|p| !p.may_target(target));
                pending.insert(
                    window_slot,
                    PendingDispatchedWrite {
                        target: target.cloned(),
                        value_sha256: sha256_hex(expected.as_bytes()),
                        ocr_baseline: OcrBaseline::before_typing(prior, target, &expected),
                        expected_text: expected,
                        observed_since_dispatch: receipt.latest_observation.is_some(),
                        others_unverified: earlier || index + 1 < steps.len(),
                    },
                );
            }
        }
        ReceiptState::Unknown => {
            if valid
                && let Some(reconciled) =
                    try_reconcile_unknown_write(state, snapshot, window_slot, window_id, steps, seq)
                        .await
            {
                receipt = reconciled;
                state.halted_unknown.store(false, Ordering::SeqCst);
                state.clear_fence_for(window_slot, snapshot, steps);
                for step in steps {
                    state.record_completed(step.op, receipt.evidence.clone());
                }
                if state.pending_writes.lock().is_empty() {
                    *state.last_status.lock() = "verified".into();
                }
            } else {
                *state.last_status.lock() = "unknown".into();
            }
        }
    }

    let escalation_hint = (state.consecutive_no_effect.load(Ordering::SeqCst) >= 2).then(|| {
        format!(
            "Two actions had no detected effect. {}",
            observation_hint(state.lease.modality)
        )
    });

    let model_output = receipt.latest_observation.as_ref().map(|obs| {
        let mut view = build_observation_presentation(obs, obs.snapshot.is_ax_sparse(), state.lease.modality);
        view.text = format!(
            "receipt: seq={} state={:?} executed={} writes_verified={} evidence={:?} message={}\n{}",
            receipt.seq,
            receipt.state,
            receipt.executed_steps,
            receipt.writes_verified,
            receipt.evidence,
            receipt.message,
            view.text
        );
        view
    });

    let is_error = matches!(
        receipt.state,
        ReceiptState::Rejected | ReceiptState::Unknown
    );
    Ok(ok_output(
        json!({
            "seq": receipt.seq,
            "state": receipt.state,
            "executedSteps": receipt.executed_steps,
            "writesVerified": receipt.writes_verified,
            "abortedAt": receipt.aborted_at,
            "rejectCode": receipt.reject_code,
            "message": receipt.message,
            "evidence": receipt.evidence,
            "nextObservationId": receipt.latest_observation.as_ref().map(|o| o.observation_id.clone()),
            "escalationHint": escalation_hint,
        }),
        model_output,
        Usage::default(),
        is_error.then_some(true),
    ))
}

fn observation_confirms_typed_text(
    obs: &ObservationPayload,
    target: Option<&UiNode>,
    expected: &str,
    ocr_baseline: Option<&OcrBaseline>,
) -> Option<VerificationEvidence> {
    if expected.is_empty() {
        return None;
    }
    let ax_node = target
        .and_then(|n| find_matching_control(&obs.snapshot, n))
        .or_else(|| {
            obs.snapshot
                .focused_ref
                .as_deref()
                .and_then(|r| obs.snapshot.find_node(r))
        });
    if ax_node.is_some_and(|n| n.value_matches(expected)) {
        let len = expected.chars().count();
        return Some(VerificationEvidence::ValueReadback {
            matched: true,
            actual_len: len,
            expected_len: len,
        });
    }
    if ocr_baseline.is_some_and(|baseline| baseline.shows_new_text(obs)) {
        return Some(VerificationEvidence::StateChanged {
            detail: "OCR confirmed typed text".into(),
        });
    }
    None
}

async fn try_reconcile_unknown_write(
    state: &Arc<SubagentRunState>,
    snapshot: &super::protocol::UiSnapshot,
    window_slot: usize,
    window_id: &str,
    steps: &[ActionStep],
    seq: u64,
) -> Option<StepReceipt> {
    // A matching field cannot prove that another action in a batch succeeded.
    let [write_step] = steps else {
        return None;
    };
    if !matches!(write_step.op, ActionOp::AxSetValue | ActionOp::TypeRef) {
        return None;
    }
    let expected = write_step.value.as_deref()?;
    let target_ref = write_step.target_ref.as_deref()?;
    let original = snapshot.find_node(target_ref)?;

    if state.lease.check_active().is_err() {
        return None;
    }

    let mut obs = state
        .driver
        .observe(
            &state.lease,
            ObserveCommand {
                lease_id: state.lease.lease_id.clone(),
                window_slot,
                window_id: window_id.to_string(),
                mode: ObserveMode::Ax,
                diff_from: None,
                zoom_region: None,
                max_image_edge: state.cfg.perception.max_image_edge,
                wait_ms: 0,
                som_overlay: false,
            },
        )
        .await
        .ok()?;
    state
        .lease
        .validate_observation(&mut obs, window_slot)
        .ok()?;
    state.lease.record_observation(obs.clone());

    let node = obs.snapshot.find_node(target_ref)?;
    // AX references are observation-local traversal indices; `value_matches` verifies
    // full SHA-256 digests when the preview string was truncated to 512 characters.
    if !node.is_password
        && node.role == original.role
        && node.name == original.name
        && node.bbox == original.bbox
        && node.value_matches(expected)
    {
        return Some(StepReceipt {
            lease_id: state.lease.lease_id.clone(),
            epoch: state.lease.epoch,
            seq,
            state: ReceiptState::Verified,
            executed_steps: steps.len(),
            writes_verified: true,
            aborted_at: None,
            reject_code: None,
            message: "Read-only reconciliation confirmed target field already matches expected value; avoided duplicate write.".into(),
            evidence: VerificationEvidence::ValueReadback {
                matched: true,
                actual_len: expected.chars().count(),
                expected_len: expected.chars().count(),
            },
            latest_observation: Some(obs),
        });
    }
    None
}
