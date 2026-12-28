use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerTargetKind {
    #[default]
    HostWindow,
    VirtualDisplay,
    Sandbox,
}

impl ComputerTargetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HostWindow => "host_window",
            Self::VirtualDisplay => "virtual_display",
            Self::Sandbox => "sandbox",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PerceptionPreference {
    #[default]
    Auto,
    AxOnly,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SomOverlayMode {
    #[default]
    Auto,
    Always,
    Never,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxBackendKind {
    #[default]
    Virtualization,
    Container,
    WindowsSandbox,
    LoopbackGuest,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ComputerPerceptionConfig {
    pub default_mode: PerceptionPreference,
    pub max_image_edge: u32,
    pub keep_recent_frames: usize,
    pub evict_stride: usize,
    pub som_overlay: SomOverlayMode,
}

impl Default for ComputerPerceptionConfig {
    fn default() -> Self {
        Self {
            default_mode: PerceptionPreference::Auto,
            max_image_edge: 1280,
            keep_recent_frames: 2,
            evict_stride: 4,
            som_overlay: SomOverlayMode::Auto,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ComputerLimitsConfig {
    pub lease_ttl_secs: u64,
    pub max_steps_per_task: usize,
    pub settle_timeout_ms: u64,
    pub action_timeout_ms: u64,
}

impl Default for ComputerLimitsConfig {
    fn default() -> Self {
        Self {
            lease_ttl_secs: 300,
            max_steps_per_task: 30,
            settle_timeout_ms: 1500,
            action_timeout_ms: 15_000,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ComputerSafetyConfig {
    pub emergency_hotkey: String,
    pub block_terminal_apps_on_host: bool,
    pub allow_clipboard_fallback: bool,
    pub extra_blocked_apps: Vec<String>,
    pub extra_confirm_apps: Vec<String>,
}

impl Default for ComputerSafetyConfig {
    fn default() -> Self {
        Self {
            emergency_hotkey: "CommandOrControl+Shift+Escape".to_string(),
            block_terminal_apps_on_host: true,
            allow_clipboard_fallback: false,
            extra_blocked_apps: Vec::new(),
            extra_confirm_apps: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ComputerSandboxConfig {
    pub enabled: bool,
    pub backend: SandboxBackendKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guest_helper_bin: Option<PathBuf>,
    pub allow_unattended_goal_and_cron: bool,
}

impl Default for ComputerSandboxConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: SandboxBackendKind::Virtualization,
            endpoint: None,
            token_env: None,
            guest_helper_bin: None,
            allow_unattended_goal_and_cron: false,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ComputerUseConfig {
    pub enabled: bool,
    pub default_target: ComputerTargetKind,
    pub grounding_model_label: String,
    pub perception: ComputerPerceptionConfig,
    pub limits: ComputerLimitsConfig,
    pub safety: ComputerSafetyConfig,
    pub sandbox: ComputerSandboxConfig,
}

impl Default for ComputerUseConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            default_target: ComputerTargetKind::HostWindow,
            grounding_model_label: "grounding".to_string(),
            perception: ComputerPerceptionConfig::default(),
            limits: ComputerLimitsConfig::default(),
            safety: ComputerSafetyConfig::default(),
            sandbox: ComputerSandboxConfig::default(),
        }
    }
}
