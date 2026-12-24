//! Effects of tools whose arguments decide what a call does.

use anda_core::ToolEffect;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Declares a call read-only when `reads` accepts its arguments, and mutating
/// otherwise. Arguments that do not parse count as mutating, the worst case
/// [`anda_core::Tool::effect`] asks for.
pub(crate) fn effect_by_args<T: DeserializeOwned>(
    args: &Value,
    reads: impl FnOnce(&T) -> bool,
) -> ToolEffect {
    match T::deserialize(args) {
        Ok(args) if reads(&args) => ToolEffect::ReadOnly,
        _ => ToolEffect::Mutating,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn arguments_decide_and_invalid_ones_count_as_mutating() {
        let effect = |args| effect_by_args(&args, |name: &String| name == "get");
        assert_eq!(effect(json!("get")), ToolEffect::ReadOnly);
        assert_eq!(effect(json!("remove")), ToolEffect::Mutating);
        assert_eq!(effect(json!(7)), ToolEffect::Mutating);
        assert_eq!(effect(Value::Null), ToolEffect::Mutating);
    }
}
