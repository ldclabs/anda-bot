//! Hard-coded target denylists, terminal anti-bypass rules, high-risk action
//! classification, and sanitized per-app capability profiles.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::protocol::{ActionOp, ActionStep, UiNode, UiSnapshot};
use crate::config::{ComputerSafetyConfig, ComputerTargetKind};

/// Non-overridable forbidden applications on `Target::HostWindow` / `VirtualDisplay`.
/// Prevents self-tampering, OS privilege-prompt manipulation, and credential harvesting.
const HARD_FORBIDDEN_APPS: &[&str] = &[
    // Anda itself
    "org.ldclabs.anda.desktop",
    "ai.anda.anda-bot",
    "ai.anda.anda-bot.launcher",
    "anda",
    "anda_launcher",
    // macOS security / auth / keychain / privacy UI
    "com.apple.securityagent",
    "com.apple.coreservicesuiagent",
    "com.apple.keychainaccess",
    "com.apple.passwords",
    "com.apple.usernotificationcenter",
    "com.apple.localauthentication.uicore",
    // Password managers
    "com.1password.1password",
    "com.agilebits.onepassword7",
    "com.1password.1password-safari",
    "com.bitwarden.desktop",
    "org.keepassxc.keepassxc",
    "me.proton.pass.electron",
    "com.dashlane.dashlanephonefinal",
    // Windows security / UAC / credential dialogs
    "consent.exe",
    "winlogon.exe",
    "credwiz.exe",
    "credentialuibroker.exe",
    "logonui.exe",
    "secinit.exe",
    "1password.exe",
    "bitwarden.exe",
    "keepassxc.exe",
];

/// Host terminal applications blocked by default so GUI automation cannot bypass
/// Anda's audited `shell` tool and `shell_policy.rs`.
const HOST_TERMINAL_APPS: &[&str] = &[
    "com.apple.terminal",
    "com.googlecode.iterm2",
    "dev.warp.warp-stable",
    "com.github.wez.wezterm",
    "com.mitchellh.ghostty",
    "net.kovidgoyal.kitty",
    "org.alacritty",
    "co.zeit.hyper",
    "windowsterminal.exe",
    "wt.exe",
    "powershell.exe",
    "pwsh.exe",
    "cmd.exe",
    "conhost.exe",
    "gnome-terminal",
    "konsole",
    "alacritty",
    "kitty",
    "wezterm",
    "foot",
];

/// High-risk external-effect / destructive keywords on button/menu/dialog labels or intents.
const HIGH_RISK_KEYWORDS: &[&str] = &[
    "send",
    "save",
    "submit",
    "publish",
    "post",
    "pay",
    "purchase",
    "checkout",
    "transfer",
    "wire",
    "delete",
    "remove permanently",
    "empty trash",
    "erase",
    "uninstall",
    "sign",
    "authorize",
    "grant",
    "allow",
    "approve",
    "export",
    "upload",
    "share",
    "发送",
    "保存",
    "提交",
    "发布",
    "支付",
    "付款",
    "转账",
    "下单",
    "购买",
    "删除",
    "清空",
    "永久删除",
    "卸载",
    "签署",
    "授权",
    "允许",
    "批准",
    "上传",
    "导出",
    "共享",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetPolicyVerdict {
    Allowed,
    Forbidden(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionRiskVerdict {
    Allow,
    RequireConfirm { reason: String },
    ForceHandoff { reason: String },
    Deny { reason: String },
}

fn normalized_id(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(&trimmed)
        .to_string()
}

pub fn check_target_app_policy(
    target: ComputerTargetKind,
    app_id: &str,
    app_name: &str,
    window_title: &str,
    safety: &ComputerSafetyConfig,
) -> TargetPolicyVerdict {
    let id_norm = normalized_id(app_id);
    let name_norm = normalized_id(app_name);
    let title_lower = window_title.to_ascii_lowercase();

    // Even in Sandbox mode, never permit self-tampering against Anda itself.
    if matches!(
        id_norm.as_str(),
        "org.ldclabs.anda.desktop" | "ai.anda.anda-bot" | "ai.anda.anda-bot.launcher"
    ) {
        return TargetPolicyVerdict::Forbidden(
            "Anda's own windows are permanently excluded from Computer Use.".into(),
        );
    }

    if target == ComputerTargetKind::Sandbox {
        return TargetPolicyVerdict::Allowed;
    }

    for blocked in HARD_FORBIDDEN_APPS {
        if id_norm == *blocked || name_norm == *blocked {
            return TargetPolicyVerdict::Forbidden(format!(
                "Target application '{app_name}' ({app_id}) is excluded by Computer Use security policy."
            ));
        }
    }

    // macOS System Settings privacy/security panes. Without a title the pane is unknown.
    if (id_norm == "com.apple.systempreferences" || id_norm == "com.apple.systemsettings")
        && (title_lower.trim().is_empty()
            || title_lower.contains("privacy")
            || title_lower.contains("security")
            || title_lower.contains("隐私")
            || title_lower.contains("安全性")
            || title_lower.contains("password")
            || title_lower.contains("密码"))
    {
        return TargetPolicyVerdict::Forbidden(
            "System Settings privacy, security, and password panes are excluded from Computer Use."
                .into(),
        );
    }

    if safety.block_terminal_apps_on_host {
        for term in HOST_TERMINAL_APPS {
            if id_norm == *term || name_norm == *term {
                return TargetPolicyVerdict::Forbidden(format!(
                    "Host terminal '{app_name}' ({app_id}) is blocked from Computer Use to prevent bypassing shell_policy. Use Anda's audited `shell` tool instead."
                ));
            }
        }
    }

    for custom in &safety.extra_blocked_apps {
        let custom_norm = normalized_id(custom);
        if !custom_norm.is_empty() && (id_norm == custom_norm || name_norm == custom_norm) {
            return TargetPolicyVerdict::Forbidden(format!(
                "Target application '{app_name}' ({app_id}) is blocked by computer_use.safety.extra_blocked_apps."
            ));
        }
    }

    TargetPolicyVerdict::Allowed
}

/// Evaluates an action step against target control state, safety policy, and `stop_before_commit`.
pub fn evaluate_action_risk(
    target: ComputerTargetKind,
    snapshot: &UiSnapshot,
    step: &ActionStep,
    stop_before_commit: bool,
    safety: &ComputerSafetyConfig,
) -> ActionRiskVerdict {
    if step.op == ActionOp::Handoff {
        return ActionRiskVerdict::Allow;
    }

    if let TargetPolicyVerdict::Forbidden(reason) = check_target_app_policy(
        target,
        &snapshot.app_id,
        &snapshot.app_name,
        &snapshot.title,
        safety,
    ) {
        return ActionRiskVerdict::Deny { reason };
    }

    let node: Option<&UiNode> = step
        .target_ref
        .as_deref()
        .and_then(|r| snapshot.find_node(r));

    let keyboard = matches!(
        step.op,
        ActionOp::TypeRef | ActionOp::PressKey | ActionOp::Hotkey
    );
    let focused = snapshot
        .focused_ref
        .as_deref()
        .and_then(|r| snapshot.find_node(r));
    let hit = |bbox: [u16; 4]| {
        matches!((step.x, step.y), (Some(x), Some(y))
        if (bbox[0]..=bbox[2]).contains(&x) && (bbox[1]..=bbox[3]).contains(&y))
    };
    let sensitive = |n: &UiNode| n.is_password || n.role.to_ascii_lowercase().contains("password");
    if node.is_some_and(sensitive)
        || (keyboard && focused.is_some_and(sensitive))
        || snapshot.nodes.iter().any(|n| sensitive(n) && hit(n.bbox))
    {
        return ActionRiskVerdict::Deny {
            reason: "Password and secret input fields must always be entered directly by the user."
                .into(),
        };
    }

    if step.value_is_secret {
        return ActionRiskVerdict::Deny {
            reason: "Secret credentials cannot be injected by Computer Use.".into(),
        };
    }

    // Commit/destructive verb matching applies to button/menu/click/key trigger ops,
    // NOT to writing draft text (`ax_set_value` / `type_ref`) whose topic may mention
    // words like "发布说明" (release notes) or "payment spec".
    let is_trigger_op = matches!(
        step.op,
        ActionOp::AxPress
            | ActionOp::Click
            | ActionOp::DoubleClick
            | ActionOp::RightClick
            | ActionOp::PressKey
            | ActionOp::Hotkey
    );
    let mut combined_text = build_risk_haystack(step, node);
    if is_trigger_op {
        for n in snapshot
            .nodes
            .iter()
            .filter(|n| hit(n.bbox) && n.actions.iter().any(|a| a == "press"))
        {
            combined_text.push(' ');
            combined_text.push_str(&n.name.to_ascii_lowercase());
        }
        // Space activates the focused button or link.
        let activates_focus = step
            .key_or_chord
            .as_deref()
            .is_some_and(|chord| chord.trim().to_ascii_lowercase().ends_with("space"));
        if activates_focus
            && let Some(n) = focused.filter(|n| n.actions.iter().any(|a| a == "press"))
        {
            combined_text.push(' ');
            combined_text.push_str(&n.name.to_ascii_lowercase());
        }
    }
    let hits_commit_keyword = is_trigger_op
        && HIGH_RISK_KEYWORDS
            .iter()
            .any(|kw| contains_risk_keyword(&combined_text, kw));

    let is_shortcut_send_or_save = matches!(step.op, ActionOp::Hotkey | ActionOp::PressKey)
        && step.key_or_chord.as_deref().is_some_and(|chord| {
            let lower = chord.trim().to_ascii_lowercase();
            lower.contains("return")
                || lower.contains("enter")
                || lower.ends_with("+s")
                || lower.contains("delete")
                || lower.contains("backspace")
        })
        // Any typed line break (including internal newlines in multiline strings) acts as
        // Return in single-line inputs and IM chat boxes when injected as keystrokes.
        || (step.op == ActionOp::TypeRef
            && step
                .value
                .as_deref()
                .is_some_and(|text| text.contains(['\n', '\r'])));

    if stop_before_commit && (hits_commit_keyword || is_shortcut_send_or_save) {
        return ActionRiskVerdict::ForceHandoff {
            reason: "Complete the final send, save or commit step manually.".into(),
        };
    }

    if target == ComputerTargetKind::Sandbox {
        return ActionRiskVerdict::Allow;
    }

    // Foreground typing goes to the named control, or else to the current focus.
    // A click earlier in the batch may move focus after this snapshot was taken.
    let node = if step.op == ActionOp::TypeRef {
        node.or(focused)
    } else {
        node
    };
    // Overwriting non-empty content in a text field requires confirmation.
    if matches!(step.op, ActionOp::AxSetValue | ActionOp::TypeRef)
        && let Some(node) = node
        && node.value_len > 0
    {
        return ActionRiskVerdict::RequireConfirm {
            reason: format!(
                "Target field '{}' already contains {} characters; confirm before overwriting.",
                node.name, node.value_len
            ),
        };
    }

    if hits_commit_keyword || is_shortcut_send_or_save {
        return ActionRiskVerdict::RequireConfirm {
            reason: format!(
                "Action '{}' targets a potentially irreversible or external-effect control.",
                step.intent
            ),
        };
    }

    if snapshot.modal_open {
        return ActionRiskVerdict::RequireConfirm {
            reason: "Target application has an active modal dialog or sheet.".into(),
        };
    }

    let id_norm = normalized_id(&snapshot.app_id);
    let name_norm = normalized_id(&snapshot.app_name);
    if safety.extra_confirm_apps.iter().any(|app| {
        let norm = normalized_id(app);
        !norm.is_empty() && (norm == id_norm || norm == name_norm)
    }) {
        return ActionRiskVerdict::RequireConfirm {
            reason: format!(
                "Application '{}' requires explicit confirmation per safety configuration.",
                snapshot.app_name
            ),
        };
    }

    ActionRiskVerdict::Allow
}

fn build_risk_haystack(step: &ActionStep, node: Option<&UiNode>) -> String {
    let mut s = step.intent.to_ascii_lowercase();
    if let Some(node) = node {
        s.push(' ');
        s.push_str(&node.name.to_ascii_lowercase());
        s.push(' ');
        s.push_str(&node.role.to_ascii_lowercase());
    }
    s
}

fn contains_risk_keyword(haystack: &str, kw: &str) -> bool {
    if !kw.is_ascii() {
        return haystack.contains(kw);
    }
    // ASCII word-boundary matching prevents false positives like "password" matching "word"
    // or "dispatcher" matching "pay".
    let bytes = haystack.as_bytes();
    let kw_bytes = kw.as_bytes();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(kw) {
        let abs = start + pos;
        let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let right = abs + kw_bytes.len();
        let right_ok = right >= bytes.len() || !bytes[right].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

/// Sanitized, privacy-free technical capability profile per app bundle/executable.
/// Never stores window titles, user text, or screenshots.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppCapabilityProfile {
    pub supports_background_ax_write: Option<bool>,
    pub ax_sparse: bool,
    pub needs_manual_ax_activation: bool,
    pub observed_runs: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppProfileStore {
    pub version: u32,
    pub apps: HashMap<String, AppCapabilityProfile>,
}

impl AppProfileStore {
    pub fn path(home_dir: &Path) -> PathBuf {
        home_dir.join("computer").join("app-profiles.json")
    }

    pub fn load(home_dir: &Path) -> Self {
        let path = Self::path(home_dir);
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .filter(|store| store.version == 1)
            .unwrap_or_else(|| Self {
                version: 1,
                apps: HashMap::new(),
            })
    }

    pub fn record_observation(&mut self, app_id: &str, ax_sparse: bool) {
        let key = normalized_id(app_id);
        if key.is_empty() {
            return;
        }
        let entry = self.apps.entry(key).or_default();
        entry.ax_sparse = ax_sparse;
        entry.observed_runs = entry.observed_runs.saturating_add(1);
    }

    pub fn record_background_write_result(&mut self, app_id: &str, supported: bool) {
        let key = normalized_id(app_id);
        if key.is_empty() {
            return;
        }
        let entry = self.apps.entry(key).or_default();
        entry.supports_background_ax_write = Some(supported);
    }

    pub fn save(&self, home_dir: &Path) -> Result<(), String> {
        let path = Self::path(home_dir);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let data = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, data).map_err(|e| e.to_string())
    }
}
