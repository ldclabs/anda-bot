//! Wire DTOs, coordinate mathematics, perception IR, and 4-state receipts
//! shared between `anda daemon`, `Anda Desktop` (`/ws/app/v1`), and native or
//! sandbox `anda-computer-helper` processes.

use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

pub const COMPUTER_MAX_IMAGE_BYTES: usize = 1024 * 1024;
pub const COMPUTER_MAX_MICRO_STEPS: usize = 3;
pub const COMPUTER_MAX_WAIT_MS: u64 = 10_000;
pub const COMPUTER_MAX_AX_NODES: usize = 250;
pub const COMPUTER_MAX_NAME_CHARS: usize = 120;
pub const COMPUTER_MAX_VALUE_PREVIEW_CHARS: usize = 512;
pub const COMPUTER_REDACT_PLACEHOLDER: &str = "[REDACTED]";

/// Capabilities announced by Desktop Main (`computer/register`) or a sandbox guest.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerHelperCapabilities {
    pub protocol_version: u32,
    pub platform: String,
    pub arch: String,
    pub helper_version: String,
    pub ax_tree: bool,
    pub background_ax_write: bool,
    pub local_ocr: bool,
    pub single_window_capture: bool,
    pub foreground_input: bool,
    pub interruptible_input: bool,
    pub virtual_display: bool,
    pub sandbox_guest: bool,
}

/// Immutable coordinate transformation bound to a single `(observation_id, frame_id)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameTransform {
    /// Window content origin in OS screen logical coordinates (may be negative on secondary displays).
    pub window_origin_x: f64,
    pub window_origin_y: f64,
    /// Window content size in OS logical points/DIPs.
    pub window_width: f64,
    pub window_height: f64,
    /// Normalized `[x1, y1, x2, y2]` in `0..=1000` covered by this image.
    /// Full window captures use `[0, 0, 1000, 1000]`; Rung 3 zoom frames use the cropped ROI.
    pub zoom_region: [u16; 4],
    /// Display backing scale factor (e.g. `2.0` on Retina, `1.5` on 150% Windows DPI).
    pub backing_scale: f64,
    /// Encoded image pixel dimensions (no letterboxing/padding).
    pub image_width_px: u32,
    pub image_height_px: u32,
}

impl FrameTransform {
    #[allow(dead_code)]
    pub fn full_window(
        origin_x: f64,
        origin_y: f64,
        width: f64,
        height: f64,
        backing_scale: f64,
        image_width_px: u32,
        image_height_px: u32,
    ) -> Self {
        Self {
            window_origin_x: origin_x,
            window_origin_y: origin_y,
            window_width: width,
            window_height: height,
            zoom_region: [0, 0, 1000, 1000],
            backing_scale,
            image_width_px,
            image_height_px,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if !self.window_origin_x.is_finite()
            || !self.window_origin_y.is_finite()
            || !self.window_width.is_finite()
            || !self.window_height.is_finite()
            || !self.backing_scale.is_finite()
        {
            return Err("non-finite frame geometry".into());
        }
        if self.window_width <= 0.0 || self.window_height <= 0.0 || self.backing_scale <= 0.0 {
            return Err("non-positive window size or backing scale".into());
        }
        let [u1, v1, u2, v2] = self.zoom_region;
        if u1 >= u2 || v1 >= v2 || u2 > 1000 || v2 > 1000 {
            return Err(format!("invalid zoom_region {:?}", self.zoom_region));
        }
        Ok(())
    }

    /// Maps model-space normalized coordinates `(x_norm, y_norm) in 0..=1000`
    /// into OS screen logical coordinates `(x_screen, y_screen)`.
    /// Strictly rejects out-of-range coordinates instead of clamping them.
    pub fn normalized_to_screen_logical(
        &self,
        x_norm: i32,
        y_norm: i32,
    ) -> Result<(f64, f64), String> {
        self.validate()?;
        if !(0..=1000).contains(&x_norm) || !(0..=1000).contains(&y_norm) {
            return Err(format!(
                "normalized point ({x_norm}, {y_norm}) out of [0, 1000] bounds"
            ));
        }
        let [u1, v1, u2, v2] = self.zoom_region;
        let wx_norm = f64::from(u1) + (f64::from(x_norm) / 1000.0) * f64::from(u2 - u1);
        let wy_norm = f64::from(v1) + (f64::from(y_norm) / 1000.0) * f64::from(v2 - v1);
        let screen_x = self.window_origin_x + self.window_width * (wx_norm / 1000.0);
        let screen_y = self.window_origin_y + self.window_height * (wy_norm / 1000.0);
        Ok((screen_x, screen_y))
    }

    /// Maps a point `(x_norm, y_norm)` inside a zoomed ROI frame back to
    /// window-space normalized `[0, 1000]` coordinates.
    pub fn zoom_point_to_window_normalized(
        &self,
        x_norm: i32,
        y_norm: i32,
    ) -> Result<(u16, u16), String> {
        self.validate()?;
        if !(0..=1000).contains(&x_norm) || !(0..=1000).contains(&y_norm) {
            return Err(format!(
                "zoom normalized point ({x_norm}, {y_norm}) out of [0, 1000] bounds"
            ));
        }
        let [u1, v1, u2, v2] = self.zoom_region;
        let wx = (f64::from(u1) + (f64::from(x_norm) / 1000.0) * f64::from(u2 - u1)).round();
        let wy = (f64::from(v1) + (f64::from(y_norm) / 1000.0) * f64::from(v2 - v1)).round();
        Ok((wx.clamp(0.0, 1000.0) as u16, wy.clamp(0.0, 1000.0) as u16))
    }

    /// Maps an image pixel coordinate `(px, py)` (e.g. from provider-native pixel CUA adapters)
    /// into `[0, 1000]` normalized frame coordinates.
    #[allow(dead_code)]
    pub fn pixel_to_normalized(&self, px: f64, py: f64) -> Result<(u16, u16), String> {
        self.validate()?;
        if self.image_width_px == 0 || self.image_height_px == 0 {
            return Err("frame has zero encoded image dimensions".into());
        }
        if !px.is_finite()
            || !py.is_finite()
            || px < 0.0
            || py < 0.0
            || px > f64::from(self.image_width_px)
            || py > f64::from(self.image_height_px)
        {
            return Err(format!(
                "pixel ({px}, {py}) outside encoded frame {}x{}",
                self.image_width_px, self.image_height_px
            ));
        }
        let nx = ((px / f64::from(self.image_width_px)) * 1000.0).round() as u16;
        let ny = ((py / f64::from(self.image_height_px)) * 1000.0).round() as u16;
        Ok((nx.min(1000), ny.min(1000)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiNode {
    pub r: String,
    pub role: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default)]
    pub value_len: usize,
    /// Full UTF-8 SHA-256 hex digest of `value` prior to 512-char preview truncation.
    /// Omitted from compact model prompts (`0` token cost) and cleared on password controls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_sha256: Option<String>,
    #[serde(default)]
    pub is_password: bool,
    #[serde(default)]
    pub states: Vec<String>,
    /// Normalized `[x1, y1, x2, y2]` in `0..=1000` relative to the target window.
    pub bbox: [u16; 4],
    #[serde(default)]
    pub actions: Vec<String>,
    #[serde(default)]
    pub depth: u8,
}

impl UiNode {
    pub fn sanitize_in_place(&mut self) {
        if self.is_password || self.role.to_ascii_lowercase().contains("password") {
            self.is_password = true;
            self.value = Some(COMPUTER_REDACT_PLACEHOLDER.to_string());
            self.value_len = 0;
            self.value_sha256 = None;
        } else if let Some(val) = &mut self.value {
            let char_len = val.chars().count();
            if char_len > COMPUTER_MAX_VALUE_PREVIEW_CHARS {
                if self.value_sha256.is_none() && self.value_len == char_len {
                    self.value_sha256 = Some(sha256_hex(val.as_bytes()));
                }
                *val = val.chars().take(COMPUTER_MAX_VALUE_PREVIEW_CHARS).collect();
            }
        }
        if self.name.chars().count() > COMPUTER_MAX_NAME_CHARS {
            let truncated: String = self.name.chars().take(COMPUTER_MAX_NAME_CHARS).collect();
            self.name = format!("{truncated}...");
        }
    }

    pub fn is_text_input(&self) -> bool {
        match self.role.as_str() {
            "textfield" | "textarea" => true,
            // An editable combo box, unlike a pop-up button.
            "select" => self.states.iter().any(|s| s == "editable"),
            _ => false,
        }
    }

    /// Checks whether this non-password node's full value matches `expected`,
    /// supporting values longer than `COMPUTER_MAX_VALUE_PREVIEW_CHARS` via `value_sha256`.
    pub fn value_matches(&self, expected: &str) -> bool {
        let expected_chars = expected.chars().count();
        if self.is_password || self.value_len != expected_chars {
            return false;
        }
        if let Some(digest) = &self.value_sha256 {
            if !digest.eq_ignore_ascii_case(&sha256_hex(expected.as_bytes())) {
                return false;
            }
            if expected_chars <= COMPUTER_MAX_VALUE_PREVIEW_CHARS
                && let Some(val) = &self.value
            {
                return val == expected;
            }
            return true;
        }
        self.value.as_deref() == Some(expected)
    }

    /// Compact single-line representation saving ~55% tokens over verbose JSON.
    pub fn format_compact(&self) -> String {
        let mut line = String::with_capacity(96);
        let _ = write!(line, "{} {}", self.r, self.role);
        if !self.name.is_empty() {
            let clean_name = self.name.replace('\n', " ");
            let _ = write!(line, " {:?}", clean_name);
        }
        if self.is_password {
            line.push_str(" val=[REDACTED]");
        } else if let Some(val) = &self.value {
            let preview: String = val.replace('\n', "\\n").chars().take(80).collect();
            let _ = write!(line, " val={:?}(len={})", preview, self.value_len);
        } else if self.value_len > 0 {
            let _ = write!(line, " val_len={}", self.value_len);
        }
        if !self.states.is_empty() {
            let _ = write!(line, " [{}]", self.states.join(","));
        }
        let [x1, y1, x2, y2] = self.bbox;
        let _ = write!(line, " @({x1},{y1},{x2},{y2})");
        if !self.actions.is_empty() {
            let _ = write!(line, " acts=[{}]", self.actions.join(","));
        }
        line
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrVirtualNode {
    pub r: String,
    pub text: String,
    /// Normalized `[x1, y1, x2, y2]` in `0..=1000` relative to the target window.
    pub bbox: [u16; 4],
    /// Confidence in `0..=1000`.
    pub confidence_permille: u16,
}

impl OcrVirtualNode {
    pub fn format_compact(&self) -> String {
        let [x1, y1, x2, y2] = self.bbox;
        format!(
            "{} ocr {:?} @({x1},{y1},{x2},{y2}) conf={}",
            self.r,
            self.text.replace('\n', " "),
            self.confidence_permille
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiSnapshot {
    pub window_id: String,
    pub app_id: String,
    pub app_name: String,
    pub title: String,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_ref: Option<String>,
    #[serde(default)]
    pub modal_open: bool,
    #[serde(default)]
    pub nodes: Vec<UiNode>,
}

impl UiSnapshot {
    pub fn sanitize_in_place(&mut self) {
        if self.nodes.len() > COMPUTER_MAX_AX_NODES {
            self.nodes.truncate(COMPUTER_MAX_AX_NODES);
        }
        for node in &mut self.nodes {
            node.sanitize_in_place();
        }
    }

    pub fn is_ax_sparse(&self) -> bool {
        let interactive = self
            .nodes
            .iter()
            .filter(|n| {
                !n.actions.is_empty()
                    || matches!(
                        n.role.as_str(),
                        "button"
                            | "textfield"
                            | "textarea"
                            | "checkbox"
                            | "link"
                            | "menu_item"
                            | "tab"
                    )
            })
            .count();
        interactive < 5
    }

    pub fn find_node(&self, target_ref: &str) -> Option<&UiNode> {
        self.nodes.iter().find(|n| n.r == target_ref)
    }

    pub fn format_compact(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "window={} app={}({}) title={:?} focused={} modal={} nodes={}",
            self.window_id,
            self.app_name,
            self.app_id,
            self.title,
            self.focused_ref.as_deref().unwrap_or("none"),
            self.modal_open,
            self.nodes.len()
        );
        for node in &self.nodes {
            out.push_str(&node.format_compact());
            out.push('\n');
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiDiff {
    pub base_observation_id: String,
    #[serde(default)]
    pub added: Vec<UiNode>,
    #[serde(default)]
    pub changed: Vec<UiNode>,
    #[serde(default)]
    pub removed_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_ref: Option<String>,
    #[serde(default)]
    pub modal_open: bool,
}

impl UiDiff {
    #[allow(dead_code)]
    pub fn compute(base_id: &str, prev: &UiSnapshot, curr: &UiSnapshot) -> Self {
        let mut added = Vec::new();
        let mut changed = Vec::new();
        let mut removed_refs = Vec::new();
        for node in &curr.nodes {
            match prev.nodes.iter().find(|n| n.r == node.r) {
                None => added.push(node.clone()),
                Some(old) if old != node => changed.push(node.clone()),
                Some(_) => {}
            }
        }
        for old in &prev.nodes {
            if !curr.nodes.iter().any(|n| n.r == old.r) {
                removed_refs.push(old.r.clone());
            }
        }
        Self {
            base_observation_id: base_id.to_string(),
            added,
            changed,
            removed_refs,
            focused_ref: curr.focused_ref.clone(),
            modal_open: curr.modal_open,
        }
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.changed.is_empty() && self.removed_refs.is_empty()
    }

    pub fn format_compact(&self) -> String {
        let mut out = format!(
            "diff_from={} focused={} modal={} +{} ~{} -{}\n",
            self.base_observation_id,
            self.focused_ref.as_deref().unwrap_or("none"),
            self.modal_open,
            self.added.len(),
            self.changed.len(),
            self.removed_refs.len()
        );
        for node in &self.added {
            out.push_str("+ ");
            out.push_str(&node.format_compact());
            out.push('\n');
        }
        for node in &self.changed {
            out.push_str("~ ");
            out.push_str(&node.format_compact());
            out.push('\n');
        }
        if !self.removed_refs.is_empty() {
            let _ = writeln!(out, "- {}", self.removed_refs.join(","));
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObserveMode {
    Ax,
    Ocr,
    Hybrid,
    Zoom,
    WaitChange,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObserveCommand {
    pub lease_id: String,
    pub window_slot: usize,
    #[serde(default)]
    pub window_id: String,
    pub mode: ObserveMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoom_region: Option<[u16; 4]>,
    #[serde(default)]
    pub max_image_edge: u32,
    #[serde(default)]
    pub wait_ms: u64,
    #[serde(default)]
    pub som_overlay: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationPayload {
    pub observation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<String>,
    pub layout_epoch: u64,
    pub window_slot: usize,
    pub captured_at_ms: u64,
    pub snapshot: UiSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<UiDiff>,
    #[serde(default)]
    pub ocr_nodes: Vec<OcrVirtualNode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transform: Option<FrameTransform>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_base64: Option<String>,
    #[serde(default)]
    pub visual_delta_permille: u16,
    #[serde(default)]
    pub effect_detected: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionOp {
    AxPress,
    AxSetValue,
    AxSelect,
    Click,
    DoubleClick,
    RightClick,
    Hover,
    Drag,
    TypeRef,
    PressKey,
    Hotkey,
    Scroll,
    Handoff,
}

impl ActionOp {
    pub fn requires_foreground(self) -> bool {
        matches!(
            self,
            Self::Click
                | Self::DoubleClick
                | Self::RightClick
                | Self::Hover
                | Self::Drag
                | Self::TypeRef
                | Self::PressKey
                | Self::Hotkey
                | Self::Scroll
        )
    }

    #[allow(dead_code)]
    pub fn is_mutating(self) -> bool {
        !matches!(self, Self::Handoff)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpectedCheck {
    #[default]
    AnyEffect,
    ValueMatches,
    FocusChanged,
    StateChanged,
    VisualChanged,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionStep {
    pub op: ActionOp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_x: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_y: Option<u16>,
    /// Resolved literal value for the helper (never logged or written to WAL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default)]
    pub value_is_secret: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_or_chord: Option<String>,
    #[serde(default)]
    pub scroll_dx: i32,
    #[serde(default)]
    pub scroll_dy: i32,
    #[serde(default)]
    pub expected_check: ExpectedCheck,
    pub intent: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObserveAfterMode {
    None,
    #[default]
    AxDiff,
    Hybrid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyCommand {
    pub lease_id: String,
    pub epoch: u64,
    pub seq: u64,
    pub window_slot: usize,
    #[serde(default)]
    pub window_id: String,
    pub observation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<String>,
    pub layout_epoch: u64,
    pub allow_foreground: bool,
    pub allow_clipboard_paste: bool,
    pub settle_timeout_ms: u64,
    pub steps: Vec<ActionStep>,
    pub observe_after: ObserveAfterMode,
    /// Stable SHA-256 hex digest of normalized steps for WAL idempotency verification.
    pub args_digest: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptState {
    Rejected,
    Dispatched,
    Verified,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectCode {
    StaleTarget,
    StaleFrame,
    StaleConfirmation,
    OccludedByWindow,
    FocusLost,
    ModalAppeared,
    HumanInterrupt,
    EmergencyStop,
    LeaseExpired,
    ForbiddenTarget,
    PrivilegeBoundary,
    UnsupportedBackgroundAction,
    PolicyDenied,
    SequenceMismatch,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VerificationEvidence {
    ValueReadback {
        matched: bool,
        actual_len: usize,
        expected_len: usize,
    },
    StateChanged {
        detail: String,
    },
    VisualAndLayoutSettled {
        visual_delta_permille: u16,
        layout_epoch: u64,
    },
    Unverified {
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepReceipt {
    pub lease_id: String,
    pub epoch: u64,
    pub seq: u64,
    pub state: ReceiptState,
    pub executed_steps: usize,
    /// True when every write step (`ax_set_value` / `type_ref`) in the batch
    /// passed synchronous readback verification before returning, even if a
    /// trailing navigation/key step leaves overall `state` as `Dispatched`.
    #[serde(default)]
    pub writes_verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aborted_at: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reject_code: Option<RejectCode>,
    #[serde(default)]
    pub message: String,
    pub evidence: VerificationEvidence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_observation: Option<ObservationPayload>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmCommand {
    pub lease_id: String,
    pub window_slot: usize,
    #[serde(default)]
    pub window_id: String,
    pub observation_id: String,
    pub layout_epoch: u64,
    pub args_digest: String,
    pub intent: String,
    pub risk_reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_x: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_y: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_bbox: Option<[u16; 4]>,
    pub expires_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ConfirmDecision {
    Approved { confirmed_layout_epoch: u64 },
    Denied { reason: String },
    Expired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    UserCompleted,
    UserHandoff,
    UserEmergencyStop,
    HumanTakeover,
    SessionCancelled,
    ConnectionClosed,
    LeaseExpired,
    ScreenLocked,
    PolicyViolation,
    CliStop,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriverHealth {
    pub connected: bool,
    pub target_kind: String,
    pub capabilities: Option<ComputerHelperCapabilities>,
    pub accessibility_granted: Option<bool>,
    pub screen_recording_granted: Option<bool>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Lowercase SHA-256 hex digest of arbitrary bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for b in hash {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// Normalized SHA-256 hex digest of an action batch for WAL deduplication.
pub fn digest_steps(steps: &[ActionStep]) -> String {
    let bytes = serde_json::to_vec(steps).unwrap_or_default();
    sha256_hex(&bytes)
}
