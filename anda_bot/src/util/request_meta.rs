use anda_core::RequestMeta;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Canonical `RequestMeta.extra` keys.
///
/// This map is a cross-module contract: channel runtime, gateway, CLI, and
/// cron write these keys; the engine (session routing, approval policy,
/// conversation binding) reads them, and `Conversation.extra` persists them
/// verbatim. Production code must name keys through these constants; tests
/// keep the string literals on purpose, pinning the wire spelling.
pub mod keys {
    /// Where the request came from (`"telegram"`, `"cli:<dir>"`, ...). With
    /// `REPLY_TARGET`/`THREAD` it forms the route replies must return to.
    pub const SOURCE: &str = "source";
    /// Platform conversation/recipient the reply must go back to.
    pub const REPLY_TARGET: &str = "reply_target";
    /// Platform thread/topic/session marker inside `REPLY_TARGET`.
    pub const THREAD: &str = "thread";
    /// Absolute path of the workspace the request operates in.
    pub const WORKSPACE: &str = "workspace";
    /// Engine conversation id (`u64`); `0` or absent means "open a new one".
    pub const CONVERSATION: &str = "conversation";
    /// `true` marks the sender as an untrusted external IM user. Security
    /// signal: it must survive routing so external users are never treated
    /// as the owner or a trusted partner.
    pub const EXTERNAL_USER: &str = "external_user";
    /// Declared approval policy for shell/MCP actions; see
    /// `ApprovalMode::from_meta`. Transient: dropped on conversation recovery.
    pub const APPROVAL_MODE: &str = "approval_mode";
    /// `APPROVAL_MODE` value that disables approval prompts entirely.
    pub const APPROVAL_MODE_FULL_ACCESS: &str = "full_access";
    /// `true` asks an interactive session runner to close the conversation as
    /// soon as it becomes idle. Used by one-shot clients such as `agent run`.
    /// Transient: dropped on conversation recovery.
    pub const FINISH_WHEN_IDLE: &str = "finish_when_idle";
    /// This turn's answer is intended for speech playback.
    pub const VOICE_REPLY: &str = "voice_reply";
    /// One-use, caller-scoped playback id. Excluded from user context and history.
    pub const VOICE_STREAM: &str = "voice_stream";
    /// Id of the cron job that fired this request. Marks the run as
    /// unattended. Transient: dropped on conversation recovery.
    pub const CRON_JOB_ID: &str = "cron_job_id";
    /// The particular scheduled execution. Transient.
    pub const CRON_RUN_ID: &str = "cron_run_id";
    /// Human-readable name of the firing cron job. Transient.
    pub const CRON_JOB_NAME: &str = "cron_job_name";
    /// Job kind (`"agent"`, `"shell"`, ...) of the firing cron job. Transient.
    pub const CRON_JOB_KIND: &str = "cron_job_kind";
    /// Id of the MCP event trigger whose events started this request. Marks
    /// the run as unattended, without the full access cron runs get: the
    /// events are untrusted. Transient.
    pub const MCP_TRIGGER_ID: &str = "mcp_trigger_id";
    /// The trigger's run. Transient.
    pub const MCP_TRIGGER_RUN_ID: &str = "mcp_trigger_run_id";
    /// Human-readable name of the trigger. Transient.
    pub const MCP_TRIGGER_NAME: &str = "mcp_trigger_name";
    /// Source MCP server id of the firing event trigger. Transient.
    pub const MCP_TRIGGER_SERVER_ID: &str = "mcp_trigger_server_id";
}

/// Reads `key` from `meta.extra`, falling back to the legacy nested
/// `{"extra": {...}}` shape. Deserializes straight from the stored value.
pub fn request_meta_extra_as<T>(meta: &RequestMeta, key: &str) -> Option<T>
where
    T: DeserializeOwned,
{
    let extra = &meta.extra;
    let value = extra.get(key).or_else(|| {
        extra
            .get("extra")
            .and_then(Value::as_object)
            .and_then(|nested| nested.get(key))
    })?;
    T::deserialize(value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_meta_extra_as_reads_flattened_extra() {
        let meta: RequestMeta = serde_json::from_value(json!({
            "source": "browser:chrome:1",
            "conversation": 42,
        }))
        .expect("request meta should deserialize");

        assert_eq!(
            request_meta_extra_as::<String>(&meta, "source"),
            Some("browser:chrome:1".to_string())
        );
        assert_eq!(
            request_meta_extra_as::<u64>(&meta, "conversation"),
            Some(42)
        );
    }

    #[test]
    fn request_meta_extra_as_reads_nested_extra() {
        let meta: RequestMeta = serde_json::from_value(json!({
            "extra": {
                "source": "browser:chrome:1",
                "conversation": 42,
                "workspace": "/tmp/browser",
            }
        }))
        .expect("legacy request meta should deserialize");

        assert_eq!(meta.get_extra_as::<String>("source"), None);
        assert_eq!(
            request_meta_extra_as::<String>(&meta, "source"),
            Some("browser:chrome:1".to_string())
        );
        assert_eq!(
            request_meta_extra_as::<u64>(&meta, "conversation"),
            Some(42)
        );
        assert_eq!(
            request_meta_extra_as::<String>(&meta, "workspace"),
            Some("/tmp/browser".to_string())
        );
    }
}
