pub mod command_path;
pub(crate) mod db;
pub mod file_uri;
pub mod fs;
pub mod http_client;
pub mod json_schema;
pub mod locale;
pub mod number_or_string;
pub mod request_meta;
pub mod text;
pub mod time;
pub(crate) mod tool_effect;
pub mod tool_response;
pub(crate) mod voice_socket;
pub mod wav;
pub mod windows_process;
#[cfg(windows)]
pub mod windows_run_key;

/// Resolve a proxy call in recorded history without changing its wire name or call ID.
pub(crate) fn proxied_tool_call(
    name: &str,
    args: &serde_json::Value,
) -> Option<anda_engine::context::ToolsCallArgs> {
    use anda_engine::context::{TOOLS_CALL_NAME, ToolsCallArgs};
    if name.eq_ignore_ascii_case(TOOLS_CALL_NAME) {
        ToolsCallArgs::parse(args).ok()
    } else {
        None
    }
}

/// Render the Engine's tagged preview for text-only consumers. Ordinary
/// structured results keep their JSON, even when they contain a `text` key.
pub(crate) fn tool_output_text(output: &serde_json::Value) -> std::borrow::Cow<'_, str> {
    if let Some(view) = anda_core::ToolPresentation::from_output(output) {
        return if view.media.is_empty() {
            view.text.into()
        } else {
            view.text_fallback().into()
        };
    }
    match output {
        serde_json::Value::String(text) => text.as_str().into(),
        other => other.to_string().into(),
    }
}

/// Polls `future` behind a type-erased box, as an inlining barrier.
///
/// An optimizer inlines an async function's state machine into its only
/// caller, and the merged poll frame keeps a separate slot for every await it
/// absorbed: in a development build, one browser agent turn that opened a
/// session briefing reached 2 MiB, the default worker stack. A virtual call
/// cannot be inlined, so the caller's frame stays its own size. Use it where a
/// subsystem is entered, not on every await.
pub fn boxed<'a, T>(future: impl Future<Output = T> + Send + 'a) -> anda_core::BoxFut<'a, T> {
    Box::pin(future)
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex_lower(&Sha256::digest(bytes))
}

pub(crate) fn exp_backoff_ms(failures: u32, first_ms: u64, max_ms: u64) -> u64 {
    first_ms
        .saturating_mul(1u64 << failures.saturating_sub(1).min(16))
        .min(max_ms)
}

pub(crate) fn prefix_utf8_bytes(text: &str, max: usize) -> &str {
    &text[..text.floor_char_boundary(max)]
}
