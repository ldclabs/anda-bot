use anda_core::BoxError;
use anda_core::Principal;
use anda_engine::model::Models;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use crate::util::text::read_text_file;

mod channel;
mod computer;
mod mcp;
mod model;
mod transcription;
mod tts;
mod user;

pub use channel::*;
pub use computer::*;
pub use mcp::*;
pub use model::*;
pub use transcription::*;
pub use tts::*;
pub use user::*;

pub const ANDA_BOT_SPACE_ID: &str = "anda_bot";
pub const CONFIG_FILE_NAME: &str = "config.yaml";
pub const APP_NAME: &str = env!("CARGO_PKG_NAME");
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_GATEWAY_ADDR: &str = "127.0.0.1:8042";

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Config {
    #[serde(default = "default_gateway_addr")]
    pub addr: String,

    #[serde(default = "default_log_level")]
    pub log_level: String,

    #[serde(default)]
    pub https_proxy: Option<String>,

    #[serde(default)]
    pub workspaces: Vec<PathBuf>,

    #[serde(default)]
    pub model: ModelSettings,

    #[serde(default)]
    pub brain: BrainSettings,

    #[serde(default)]
    pub code_mode: CodeModeSettings,

    #[serde(default)]
    pub computer_use: ComputerUseConfig,

    #[serde(default)]
    pub tts: TtsConfig,

    #[serde(default)]
    pub transcription: TranscriptionConfig,

    #[serde(default)]
    pub users: Vec<UserSettings>,

    #[serde(default)]
    pub channels: ChannelSettings,
}

/// Trusted startup configuration; model requests cannot change runtime bindings.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BrainSettings {
    pub runtime_config: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_sleep: Option<BrainAutoSleepSettings>,
}

/// Optional periodic background Maintenance scheduling for the embedded local
/// Brain daemon. Omitting `auto_sleep` uses `AutoSleepConfig::local_daemon_default()`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct BrainAutoSleepSettings {
    /// Set to `false` to disable auto-sleep and use Brain's standard `21 / 42 / 168` cadence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Unmaintained Formation count that triggers background Maintenance (`0` disables the count override).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formations_threshold: Option<u64>,
    /// Quiet period in seconds after the latest Formation before background Maintenance (`0` disables the idle window).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_seconds: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CodeModeSettings {
    /// When omitted, enable Code Mode if the build and worker isolation support it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

impl BrainSettings {
    pub fn runtime_config_path(
        &self,
        config_dir: &Path,
        override_path: Option<PathBuf>,
    ) -> Option<PathBuf> {
        override_path
            .or_else(|| self.runtime_config.clone())
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| {
                if p.is_absolute() {
                    p
                } else {
                    config_dir.join(p)
                }
            })
    }

    pub async fn load_runtime_config(
        &self,
        config_dir: &Path,
    ) -> Result<Option<anda_brain::runtime_api::config::RuntimeConfig>, BoxError> {
        let path = self.runtime_config_path(
            config_dir,
            std::env::var_os("BRAIN_RUNTIME_CONFIG").map(PathBuf::from),
        );
        match path {
            Some(path) => {
                let content = read_text_file(&path)
                    .await
                    .map_err(|err| format!("Brain runtime config {}: {err}", path.display()))?;
                Ok(Some(serde_saphyr::from_str(&content).map_err(|err| {
                    format!("Brain runtime config {}: {err}", path.display())
                })?))
            }
            None => Ok(None),
        }
    }

    pub fn auto_sleep_config(&self) -> anda_brain::space::AutoSleepConfig {
        use anda_brain::space::AutoSleepConfig;
        use std::time::Duration;

        let Some(settings) = &self.auto_sleep else {
            return AutoSleepConfig::local_daemon_default();
        };
        if settings.enabled == Some(false) {
            return AutoSleepConfig::default();
        }
        let mut config = AutoSleepConfig::local_daemon_default();
        if let Some(formations) = settings.formations_threshold {
            config.formations_threshold = (formations > 0).then_some(formations);
        }
        if let Some(idle_seconds) = settings.idle_seconds {
            config.idle_window = (idle_seconds > 0).then(|| Duration::from_secs(idle_seconds));
        }
        config
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            addr: default_gateway_addr(),
            log_level: default_log_level(),
            https_proxy: None,
            workspaces: Vec::new(),
            model: ModelSettings::default(),
            brain: BrainSettings::default(),
            code_mode: CodeModeSettings::default(),
            computer_use: ComputerUseConfig::default(),
            users: Vec::new(),
            channels: ChannelSettings::default(),
            tts: TtsConfig::default(),
            transcription: TranscriptionConfig::default(),
        }
    }
}

impl Config {
    pub fn socket_addr(&self) -> Result<SocketAddr, BoxError> {
        Ok(self.addr.trim().parse()?)
    }

    pub fn file_path(home: &Path) -> PathBuf {
        home.join(CONFIG_FILE_NAME)
    }

    pub fn default_template() -> &'static str {
        include_str!("../assets/config.yaml")
    }

    pub async fn ensure_file_exists(home: &Path) -> Result<bool, BoxError> {
        let config_path = Self::file_path(home);
        let created = match tokio::fs::metadata(&config_path).await {
            Ok(_) => false,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                tokio::fs::create_dir_all(home).await?;
                tokio::fs::write(&config_path, Self::default_template()).await?;
                true
            }
            Err(err) => return Err(err.into()),
        };

        // config.yaml holds model API keys and channel bot tokens; keep it
        // owner-only, repairing files created by earlier releases as 0644.
        if let Err(err) = crate::util::fs::restrict_secret_file_permissions(&config_path) {
            log::warn!(
                "failed to restrict permissions of {}: {err}",
                config_path.display()
            );
        }
        Ok(created)
    }

    pub async fn from_file(path: &Path) -> Result<Self, BoxError> {
        let content = match read_text_file(path).await {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err.into()),
        };

        let mut config = Self::from_contents(&content)?;
        if let Some(home) = std::env::home_dir() {
            config.model.try_load_codex_token(&home);
        }
        Ok(config)
    }

    pub fn from_contents(content: &str) -> Result<Self, BoxError> {
        if content.trim().is_empty() {
            return Ok(Self::default());
        }

        Ok(serde_saphyr::from_str(content)?)
    }

    pub fn base_url(&self) -> String {
        match self.socket_addr() {
            Ok(mut addr) => {
                if addr.ip().is_unspecified() {
                    addr.set_ip(if addr.is_ipv6() {
                        std::net::Ipv6Addr::LOCALHOST.into()
                    } else {
                        std::net::Ipv4Addr::LOCALHOST.into()
                    });
                }
                format!("http://{addr}")
            }
            Err(_) => format!("http://{}", self.addr.trim()),
        }
    }

    pub fn brain_base_url(&self) -> String {
        format!("{}/v1/{}", self.base_url(), ANDA_BOT_SPACE_ID)
    }

    pub fn setup_issues(&self) -> Vec<String> {
        let mut issues = Vec::new();
        let active = self.model.active.trim();

        if active.is_empty() {
            issues.push("model.active".to_string());
        } else if let Some((pos, provider)) = self
            .model
            .providers
            .iter()
            .enumerate()
            .find(|(_, provider)| provider.selection_id() == active)
        {
            let provider = provider.with_env_api_key();
            let base = format!("model.providers[{pos}]");
            if provider.disabled {
                issues.push(format!("{base}.disabled"));
            }
            if let ModelAuth::Chatgpt { profile } = &provider.auth {
                if profile.is_empty() {
                    issues.push(format!("{base}.auth.profile"));
                }
                if provider.family != "openai-response"
                    || provider.api_base != crate::chatgpt::API_BASE
                    || !provider.api_key.is_empty()
                {
                    issues.push(format!("{base}.auth: ChatGPT requires openai-response, the public OpenAI endpoint, and no API key"));
                }
                if provider
                    .labels
                    .iter()
                    .any(|v| matches!(v.as_str(), "audio" | "video"))
                {
                    issues.push(format!(
                        "{base}.labels: ChatGPT plan does not accept audio or video"
                    ));
                }
            }
            if provider.family.trim().is_empty() {
                issues.push(format!("{base}.family"));
            }
            if provider.model.trim().is_empty() {
                issues.push(format!("{base}.model"));
            }
            if provider.api_base.trim().is_empty() {
                issues.push(format!("{base}.api_base"));
            }
            if matches!(provider.auth, ModelAuth::ApiKey) && provider.api_key.trim().is_empty() {
                issues.push(format!("{base}.api_key"));
            }
        } else {
            issues.push(format!("model.providers: no {active}"));
        }

        let mut user_ids = BTreeSet::new();
        for (index, user) in self.users.iter().enumerate() {
            if user.is_empty() {
                continue;
            }

            let base = format!("users[{index}]");
            if user.pubkey().is_err() {
                issues.push(format!("{base}.pubkey"));
            }

            // `default` and `owner` already name the local owner, so the user
            // registry would reject them as duplicates at startup.
            if let Some(id) = user.id()
                && (id == DEFAULT_USER_ID || id == OWNER_USER_ID || !user_ids.insert(id))
            {
                issues.push(format!("{base}.id"));
            }
        }

        // Keyed like `Channel::id()`, which the channel runtime requires to be
        // unique; Lark and Feishu entries live in different namespaces.
        let mut channel_ids = BTreeSet::new();
        for (index, telegram) in self.channels.telegram.iter().enumerate() {
            if telegram.is_empty() {
                continue;
            }

            let base = format!("channels.telegram[{index}]");
            if telegram.bot_token.trim().is_empty() {
                issues.push(format!("{base}.bot_token"));
            }
            if !channel_ids.insert(format!("telegram:{}", telegram.channel_id())) {
                issues.push(format!("{base}.id"));
            }
            if !is_valid_user_ref(telegram.user.as_deref(), &user_ids) {
                issues.push(format!("{base}.user"));
            }
        }

        for (index, wechat) in self.channels.wechat.iter().enumerate() {
            if wechat.is_empty() {
                continue;
            }

            let base = format!("channels.wechat[{index}]");
            if !channel_ids.insert(format!("wechat:{}", wechat.channel_id())) {
                issues.push(format!("{base}.id"));
            }
            if !is_valid_user_ref(wechat.user.as_deref(), &user_ids) {
                issues.push(format!("{base}.user"));
            }
        }

        for (index, discord) in self.channels.discord.iter().enumerate() {
            if discord.is_empty() {
                continue;
            }

            let base = format!("channels.discord[{index}]");
            if discord.bot_token.trim().is_empty() {
                issues.push(format!("{base}.bot_token"));
            }
            if !channel_ids.insert(format!("discord:{}", discord.channel_id())) {
                issues.push(format!("{base}.id"));
            }
            if !is_valid_user_ref(discord.user.as_deref(), &user_ids) {
                issues.push(format!("{base}.user"));
            }
        }

        for (index, lark) in self.channels.lark.iter().enumerate() {
            if lark.is_empty() {
                continue;
            }

            let base = format!("channels.lark[{index}]");
            if lark.app_id.trim().is_empty() {
                issues.push(format!("{base}.app_id"));
            }
            if lark.app_secret.trim().is_empty() {
                issues.push(format!("{base}.app_secret"));
            }
            if lark.receive_mode == LarkReceiveMode::Webhook && lark.port.is_none() {
                issues.push(format!("{base}.port"));
            }
            // Without a verification token anyone who can reach the webhook
            // port can forge Lark events, so webhook mode requires it.
            if lark.receive_mode == LarkReceiveMode::Webhook
                && normalize_optional(&lark.verification_token).is_none()
            {
                issues.push(format!("{base}.verification_token"));
            }
            let channel_id = format!("{}:{}", lark.platform.channel_name(), lark.channel_id());
            if !channel_ids.insert(channel_id) {
                issues.push(format!("{base}.id"));
            }
            if !is_valid_user_ref(lark.user.as_deref(), &user_ids) {
                issues.push(format!("{base}.user"));
            }
        }

        issues
    }

    pub fn models(&self, http_client: reqwest::Client) -> Models {
        let ordinary: Vec<_> = self
            .model
            .providers_with_env_api_keys()
            .iter()
            .filter(|p| matches!(p.auth, ModelAuth::ApiKey))
            .map(ModelProvider::engine_config)
            .collect();
        let models = Models::from_configs(&ordinary, http_client);
        if let Some(model) = models.get(self.model.active.trim()) {
            models.set_model(model);
        }
        models
    }

    pub async fn models_with_chatgpt(
        &self,
        http_client: reqwest::Client,
        chatgpt: Option<std::sync::Arc<crate::chatgpt::ChatGptService>>,
    ) -> Models {
        let models = self.models(http_client);
        if let Some(service) = chatgpt {
            for (id, model) in
                crate::chatgpt::model::completion_models(&service, &self.model.providers).await
            {
                models.set(id, model);
            }
        }
        let active = self.model.active.trim();
        if let Some(model) = models.get(active) {
            models.set_model(model);
        }

        models
    }
}

fn is_valid_user_ref(user_ref: Option<&str>, user_ids: &BTreeSet<String>) -> bool {
    let Some(user_ref) = user_ref.and_then(normalize_string) else {
        return true;
    };

    user_ref == DEFAULT_USER_ID
        || user_ref == OWNER_USER_ID
        || user_ids.contains(&user_ref)
        || Principal::from_text(&user_ref).is_ok()
        || UserSettings::pubkey_from_str(&user_ref).is_ok()
}

fn default_gateway_addr() -> String {
    DEFAULT_GATEWAY_ADDR.to_string()
}

fn default_log_level() -> String {
    "warn".to_string()
}

pub fn default_true() -> bool {
    true
}

pub fn normalize_string(raw: &str) -> Option<String> {
    let value = raw.trim();
    (!value.is_empty()).then(|| value.to_string())
}

pub fn normalize_optional(raw: &Option<String>) -> Option<String> {
    raw.as_deref().and_then(normalize_string)
}

/// Resolve credentials only when a DeepSeek speech provider is enabled.
/// A custom server must have its own explicit key.
pub(crate) fn deepseek_speech_endpoint(
    section: &str,
    api_url: &str,
    api_key: &str,
) -> Result<(reqwest::Url, String), BoxError> {
    let url = reqwest::Url::parse(api_url.trim())
        .map_err(|err| format!("invalid `{section}.deepseek.api_url`: {err}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("`{section}.deepseek.api_url` must use http or https").into());
    }
    let key = normalize_string(api_key).or_else(|| {
        if url.scheme() == "https"
            && url.host_str() == Some("api.deepseek.com")
            && url.port().is_none()
        {
            crate::provider_env::env_api_key("", "", url.as_str())
        } else {
            None
        }
    });
    let key = key.ok_or_else(|| format!("`{section}.deepseek.api_key` must not be empty"))?;
    Ok((url, key))
}

pub fn normalize_list(values: &[String]) -> Vec<String> {
    values
        .iter()
        .filter_map(|value| normalize_string(value))
        .collect()
}

pub fn normalize_identity(value: &str) -> String {
    value.trim().trim_start_matches('@').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::http_client::new_reqwest_client;

    #[test]
    fn deepseek_speech_defaults_and_key_resolution() {
        let _env = model::guard_model_api_key_env();
        let config =
            Config::from_contents("tts:\n  deepseek: {}\ntranscription:\n  deepseek: {}").unwrap();
        let tts = config.tts.deepseek.unwrap();
        let asr = config.transcription.deepseek.unwrap();
        assert_eq!(tts.voice_id, "stella");
        assert!(tts.filter_markdown);
        assert_eq!(tts.api_url, "https://api.deepseek.com/v1/tools/tts");
        assert_eq!(asr.api_url, "https://api.deepseek.com/v1/tools/asr");
        assert!(deepseek_speech_endpoint("tts", &tts.api_url, &tts.api_key).is_err());
        unsafe { std::env::set_var("DEEPSEEK_API_KEY", "from-env") };
        let (_, key) =
            deepseek_speech_endpoint("transcription", &asr.api_url, &asr.api_key).unwrap();
        assert_eq!(key, "from-env");
        let (_, key) = deepseek_speech_endpoint("tts", &tts.api_url, " explicit ").unwrap();
        assert_eq!(key, "explicit");
        for url in [
            "https://other.example.org",
            "http://api.deepseek.com",
            "https://api.deepseek.com:8443",
        ] {
            assert!(deepseek_speech_endpoint("tts", url, " ").is_err());
        }
        assert!(deepseek_speech_endpoint("tts", "file:///tmp/tts", "test").is_err());
        assert!(deepseek_speech_endpoint("tts", " ", "test").is_err());
    }

    #[test]
    fn code_mode_distinguishes_automatic_and_explicit_settings() {
        for yaml in ["", "{}", "code_mode: {}", Config::default_template()] {
            let config = Config::from_contents(yaml).unwrap();
            assert_eq!(config.code_mode.enabled, None);
        }
        for enabled in [true, false] {
            let yaml = format!("code_mode: {{ enabled: {enabled} }}");
            assert_eq!(
                Config::from_contents(&yaml).unwrap().code_mode.enabled,
                Some(enabled)
            );
        }
    }

    #[test]
    fn brain_runtime_paths_use_config_directory_and_explicit_override() {
        let config =
            Config::from_contents("brain:\n  runtime_config: brain-runtime.yaml\n").unwrap();
        let dir = Path::new("/tmp/anda-config");
        assert_eq!(
            config.brain.runtime_config_path(dir, None).unwrap(),
            dir.join("brain-runtime.yaml")
        );
        assert_eq!(
            config
                .brain
                .runtime_config_path(dir, Some("override.json".into()))
                .unwrap(),
            dir.join("override.json")
        );
        assert_eq!(Config::default().brain.runtime_config_path(dir, None), None);
        assert!(Config::from_contents("brain:\n  runtime_confgi: typo.yaml\n").is_err());
    }

    #[test]
    fn brain_auto_sleep_defaults_and_overrides() {
        use anda_brain::space::AutoSleepConfig;
        use std::time::Duration;

        assert_eq!(
            Config::default().brain.auto_sleep_config(),
            AutoSleepConfig::local_daemon_default()
        );

        let disabled = Config::from_contents("brain:\n  auto_sleep:\n    enabled: false\n")
            .unwrap()
            .brain
            .auto_sleep_config();
        assert_eq!(disabled, AutoSleepConfig::default());
        assert!(!disabled.is_enabled());

        let custom = Config::from_contents(
            "brain:\n  auto_sleep:\n    formations_threshold: 4\n    idle_seconds: 120\n",
        )
        .unwrap()
        .brain
        .auto_sleep_config();
        assert_eq!(custom.formations_threshold, Some(4));
        assert_eq!(custom.idle_window, Some(Duration::from_secs(120)));

        let count_only = Config::from_contents(
            "brain:\n  auto_sleep:\n    formations_threshold: 6\n    idle_seconds: 0\n",
        )
        .unwrap()
        .brain
        .auto_sleep_config();
        assert_eq!(count_only.formations_threshold, Some(6));
        assert_eq!(count_only.idle_window, None);

        assert!(Config::from_contents("brain:\n  auto_sleep:\n    unknown: 1\n").is_err());
    }

    #[test]
    fn config_contents_read_selected_provider_and_channels() {
        let config = Config::from_contents(
            r##"
addr: 127.0.0.1:9000
https_proxy: http://127.0.0.1:7890
workspaces: [/tmp/project]
model:
  active: claude-sonnet-4-6
  providers:
    - family: anthropic
      model: claude-sonnet-4-6
      api_base: https://api.anthropic.com/v1
      api_key: sk-test
    - family: openai
      model: gpt-4.1-mini
      api_base: https://api.openai.com/v1
      api_key: sk-openai
channels:
 telegram: [{id: personal, bot_token: "123456:ABC", username: anda_bot, allowed_users: [alice, "123456789"], allow_external_users: true, mention_only: true, api_base: https://api.telegram.org, ack_reactions: false}]
 wechat: [{id: personal, bot_token: "wx-token", username: anda-wechat, allowed_users: [wx_alice], allow_external_users: true, base_url: https://ilinkai.weixin.qq.com/, cdn_base_url: https://novac2c.cdn.weixin.qq.com/c2c, route_tag: 42}]
 discord: [{id: server, bot_token: "discord-token", username: anda-discord, guild_id: "987654321", allowed_users: ["111", "222"], allow_external_users: true, listen_to_bots: true, mention_only: true, api_base: https://discord.com/api/v10, ack_reactions: false}]
 lark: [{id: work, app_id: cli_a, app_secret: secret, username: anda-lark, verification_token: verify, port: 8090, allowed_users: [ou_alice], allow_external_users: true, mention_only: true, platform: feishu, receive_mode: webhook, api_base: https://open.feishu.cn/open-apis, ws_base: https://open.feishu.cn, ack_reactions: false}]
"##,
        )
        .unwrap();

        assert_eq!(config.addr, "127.0.0.1:9000");
        assert_eq!(config.https_proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(config.workspaces, vec![PathBuf::from("/tmp/project")]);
        assert_eq!(config.model.active, "claude-sonnet-4-6");
        let model: ModelProvider = config.model.providers[0].clone();

        assert_eq!(model.family, "anthropic");
        assert_eq!(model.model, "claude-sonnet-4-6");
        assert_eq!(model.api_base, "https://api.anthropic.com/v1");
        assert_eq!(model.api_key, "sk-test");

        assert_eq!(config.channels.telegram.len(), 1);
        assert_eq!(config.channels.telegram[0].id.as_deref(), Some("personal"));
        assert_eq!(config.channels.telegram[0].bot_token, "123456:ABC");
        assert_eq!(
            config.channels.telegram[0].username.as_deref(),
            Some("anda_bot")
        );
        assert_eq!(
            config.channels.telegram[0].allowed_users,
            vec!["alice", "123456789"]
        );
        assert!(config.channels.telegram[0].allow_external_users);
        assert!(config.channels.telegram[0].mention_only);
        assert!(!config.channels.telegram[0].ack_reactions);
        assert_eq!(config.channels.wechat.len(), 1);
        assert_eq!(config.channels.wechat[0].id.as_deref(), Some("personal"));
        assert_eq!(config.channels.wechat[0].bot_token, "wx-token");
        assert_eq!(
            config.channels.wechat[0].username.as_deref(),
            Some("anda-wechat")
        );
        assert_eq!(config.channels.wechat[0].allowed_users, vec!["wx_alice"]);
        assert!(config.channels.wechat[0].allow_external_users);
        assert_eq!(config.channels.wechat[0].route_tag, Some(42));
        assert_eq!(config.channels.discord.len(), 1);
        assert_eq!(config.channels.discord[0].id.as_deref(), Some("server"));
        assert_eq!(config.channels.discord[0].bot_token, "discord-token");
        assert_eq!(
            config.channels.discord[0].username.as_deref(),
            Some("anda-discord")
        );
        assert_eq!(
            config.channels.discord[0].guild_id.as_deref(),
            Some("987654321")
        );
        assert_eq!(config.channels.discord[0].allowed_users, vec!["111", "222"]);
        assert!(config.channels.discord[0].allow_external_users);
        assert!(config.channels.discord[0].listen_to_bots);
        assert!(config.channels.discord[0].mention_only);
        assert!(!config.channels.discord[0].ack_reactions);
        assert_eq!(config.channels.lark.len(), 1);
        assert_eq!(config.channels.lark[0].id.as_deref(), Some("work"));
        assert_eq!(config.channels.lark[0].app_id, "cli_a");
        assert_eq!(config.channels.lark[0].app_secret, "secret");
        assert_eq!(
            config.channels.lark[0].username.as_deref(),
            Some("anda-lark")
        );
        assert_eq!(
            config.channels.lark[0].verification_token.as_deref(),
            Some("verify")
        );
        assert_eq!(config.channels.lark[0].port, Some(8090));
        assert_eq!(config.channels.lark[0].allowed_users, vec!["ou_alice"]);
        assert!(config.channels.lark[0].allow_external_users);
        assert!(config.channels.lark[0].mention_only);
        assert_eq!(config.channels.lark[0].platform, LarkPlatform::Feishu);
        assert_eq!(
            config.channels.lark[0].receive_mode,
            LarkReceiveMode::Webhook
        );
        assert!(!config.channels.lark[0].ack_reactions);
        println!("Config: {:#?}", config.setup_issues());
        assert!(config.setup_issues().is_empty());
    }

    #[test]
    fn setup_issues_report_missing_active_provider_fields() {
        let _env = model::guard_model_api_key_env();
        let mut config = Config::default();
        config.model.active = "deepseek-v4-pro".to_string();

        assert_eq!(
            config.setup_issues(),
            vec!["model.providers: no deepseek-v4-pro"]
        );

        config.model.providers.push(ModelProvider {
            family: "anthropic".to_string(),
            model: "deepseek-v4-pro".to_string(),
            ..Default::default()
        });

        assert_eq!(
            config.setup_issues(),
            vec!["model.providers[0].api_base", "model.providers[0].api_key"]
        );
    }

    #[test]
    fn setup_issues_accepts_api_key_from_environment() {
        let _env = model::guard_model_api_key_env();
        unsafe { std::env::set_var("DEEPSEEK_API_KEY", "sk-env") };

        let mut config = Config::default();
        config.model.active = "deepseek-v4-pro".to_string();
        config.model.providers.push(ModelProvider {
            family: "anthropic".to_string(),
            model: "deepseek-v4-pro".to_string(),
            api_base: "https://api.deepseek.com/anthropic".to_string(),
            ..Default::default()
        });

        assert!(config.setup_issues().is_empty());
    }

    #[test]
    fn setup_issues_validate_configured_users_and_channel_bindings() {
        let config = Config::from_contents(
            r#"
model:
  active: test-model
  providers:
    - family: openai
      model: test-model
      api_base: https://api.example.test/v1
      api_key: sk-test
users:
  - id: alice
    pubkey: invalid-key
channels:
  wechat:
    - id: personal
      user: bob
      bot_token: token
"#,
        )
        .unwrap();

        assert_eq!(
            config.setup_issues(),
            vec!["users[0].pubkey", "channels.wechat[0].user"]
        );
    }

    #[test]
    fn setup_issues_agree_with_user_registry_and_channel_runtime_ids() {
        let default_key = crate::identity::Ed25519Key::new([1; 32]);
        let pubkey_of = |seed: u8| {
            let key = crate::identity::Ed25519Key::new([seed; 32]);
            ic_auth_types::ByteBufB64(key.pubkey().as_bytes().to_vec()).to_string()
        };

        let config = Config {
            users: vec![
                UserSettings {
                    id: Some("owner".to_string()),
                    pubkey: pubkey_of(7),
                },
                UserSettings {
                    id: Some(" default ".to_string()),
                    pubkey: pubkey_of(8),
                },
            ],
            // Lark and Feishu channels run as `lark:work` and `feishu:work`.
            channels: ChannelSettings {
                lark: vec![
                    LarkChannelSettings {
                        id: Some("work".to_string()),
                        app_id: "app".to_string(),
                        app_secret: "secret".to_string(),
                        ..Default::default()
                    },
                    LarkChannelSettings {
                        id: Some("work".to_string()),
                        platform: LarkPlatform::Feishu,
                        app_id: "app".to_string(),
                        app_secret: "secret".to_string(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            ..Default::default()
        };

        let issues: Vec<_> = config
            .setup_issues()
            .into_iter()
            .filter(|issue| !issue.starts_with("model."))
            .collect();
        assert_eq!(issues, vec!["users[0].id", "users[1].id"]);
        assert!(config.user_registry(default_key.pubkey()).is_err());
    }

    #[test]
    fn setup_issues_flag_provider_state_users_and_channel_duplicates() {
        let _env = model::guard_model_api_key_env();
        let alice = crate::identity::Ed25519Key::new([7; 32]);
        let bob = crate::identity::Ed25519Key::new([8; 32]);
        let pubkey_of = |key: &crate::identity::Ed25519Key| {
            ic_auth_types::ByteBufB64(key.pubkey().as_bytes().to_vec()).to_string()
        };

        let mut config = Config::default();
        config.model.active = "test-model".to_string();
        config.model.providers.push(ModelProvider {
            family: "  ".to_string(),
            model: "test-model".to_string(),
            disabled: true,
            ..Default::default()
        });
        config.users = vec![
            UserSettings {
                id: Some("alice".to_string()),
                pubkey: pubkey_of(&alice),
            },
            UserSettings {
                id: Some("alice".to_string()),
                pubkey: pubkey_of(&bob),
            },
        ];
        config.channels.telegram = vec![
            TelegramChannelSettings {
                id: Some("tg".to_string()),
                bot_token: "  ".to_string(),
                ..Default::default()
            },
            TelegramChannelSettings {
                id: Some("tg".to_string()),
                bot_token: "token".to_string(),
                ..Default::default()
            },
        ];
        config.channels.wechat = vec![
            WechatChannelSettings {
                id: Some("wc".to_string()),
                bot_token: "a".to_string(),
                ..Default::default()
            },
            WechatChannelSettings {
                id: Some("wc".to_string()),
                bot_token: "b".to_string(),
                ..Default::default()
            },
        ];
        config.channels.discord = vec![
            DiscordChannelSettings {
                id: Some("dc".to_string()),
                bot_token: String::new(),
                ..Default::default()
            },
            DiscordChannelSettings {
                id: Some("dc".to_string()),
                bot_token: "token".to_string(),
                ..Default::default()
            },
        ];
        config.channels.lark = vec![
            LarkChannelSettings {
                id: Some("lk".to_string()),
                app_id: String::new(),
                app_secret: String::new(),
                receive_mode: LarkReceiveMode::Webhook,
                port: None,
                ..Default::default()
            },
            LarkChannelSettings {
                id: Some("lk".to_string()),
                app_id: "app".to_string(),
                app_secret: "secret".to_string(),
                ..Default::default()
            },
        ];

        let issues = config.setup_issues();
        for expected in [
            "model.providers[0].disabled",
            "model.providers[0].family",
            "model.providers[0].api_base",
            "model.providers[0].api_key",
            "users[1].id",
            "channels.telegram[0].bot_token",
            "channels.telegram[1].id",
            "channels.wechat[1].id",
            "channels.discord[0].bot_token",
            "channels.discord[1].id",
            "channels.lark[0].app_id",
            "channels.lark[0].app_secret",
            "channels.lark[0].port",
            "channels.lark[1].id",
        ] {
            assert!(
                issues.iter().any(|issue| issue == expected),
                "missing issue {expected:?} in {issues:?}"
            );
        }
    }

    #[test]
    fn base_url_handles_ipv6_and_unparseable_addresses() {
        let config = Config {
            addr: "[::1]:8042".to_string(),
            ..Default::default()
        };
        assert_eq!(config.base_url(), "http://[::1]:8042");

        let config = Config {
            addr: " localhost:8042 ".to_string(),
            ..Default::default()
        };
        assert_eq!(config.base_url(), "http://localhost:8042");

        let config = Config::default();
        assert!(config.brain_base_url().starts_with(&config.base_url()));
        assert!(config.brain_base_url().ends_with(ANDA_BOT_SPACE_ID));
    }

    #[test]
    fn empty_contents_fall_back_to_default_config() {
        let config = Config::from_contents("  \n").unwrap();
        assert_eq!(config.addr, Config::default().addr);
    }

    #[tokio::test]
    async fn from_file_returns_default_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::from_file(&dir.path().join("missing.yaml"))
            .await
            .unwrap();
        assert_eq!(config.addr, Config::default().addr);
    }

    #[test]
    fn models_sets_active_model_as_default() {
        let _env = model::guard_model_api_key_env();
        let mut config = Config::default();
        config.model.active = "test-model".to_string();
        config.model.providers.push(ModelProvider {
            family: "openai".to_string(),
            model: "test-model".to_string(),
            api_base: "https://api.example.test/v1".to_string(),
            api_key: "sk-test".to_string(),
            ..Default::default()
        });

        let models = config.models(new_reqwest_client());
        assert!(models.get("test-model").is_some());
        assert!(models.get_model().is_some());
    }

    #[test]
    fn default_template_contains_setup_guidance() {
        let template = Config::default_template();

        assert!(template.contains("addr:"));
        assert!(template.contains("https_proxy:"));
        assert!(template.contains("workspaces:"));
        assert!(template.contains("model:"));
        assert!(template.contains("OPENAI_API_KEY"));
        assert!(template.contains("ANTHROPIC_API_KEY"));
        assert!(template.contains("GEMINI_API_KEY"));
        assert!(template.contains("GOOGLE_API_KEY"));
        assert!(template.contains("users:"));
        assert!(template.contains("channels:"));
        assert!(template.contains("wechat:"));
        assert!(template.contains("discord:"));
        assert!(template.contains("lark:"));
    }

    #[tokio::test]
    async fn ensure_file_exists_copies_default_template() {
        let home = tempfile::tempdir().unwrap();
        let created = Config::ensure_file_exists(home.path()).await.unwrap();

        assert!(created);
        let content = tokio::fs::read_to_string(Config::file_path(home.path()))
            .await
            .unwrap();
        assert_eq!(content, Config::default_template());

        let created_again = Config::ensure_file_exists(home.path()).await.unwrap();
        assert!(!created_again);
    }

    #[test]
    fn gateway_urls_preserve_specific_bind_addresses() {
        for (addr, expected) in [
            ("0.0.0.0:9000", "http://127.0.0.1:9000"),
            ("[::]:9000", "http://[::1]:9000"),
            ("192.168.1.23:9000", "http://192.168.1.23:9000"),
            ("[fd00::1]:9000", "http://[fd00::1]:9000"),
        ] {
            assert_eq!(
                Config {
                    addr: addr.into(),
                    ..Default::default()
                }
                .base_url(),
                expected
            );
        }
    }
}
