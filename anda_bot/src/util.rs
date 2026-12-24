pub mod command_path;
pub mod file_uri;
pub mod fs;
pub mod http_client;
#[cfg(test)]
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
