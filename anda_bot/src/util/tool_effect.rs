//! Effects and boilerplate-free forwarding macros for tool, provider, and
//! agent wrappers. Always forwards [`anda_core::Tool::effect`] so the runner's
//! read-only vs. mutating scheduling contract is never silently dropped.

use anda_core::ToolEffect;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Forwards `name`, `group`, `effect`, `supported_resource_tags`, and `init`
/// from `self.$field` inside a `Tool<BaseCtx>` wrapper implementation that
/// customizes `description` / `definition`.
macro_rules! delegate_tool_core_methods {
    ($field:tt) => {
        fn name(&self) -> String {
            self.$field.name()
        }
        fn group(&self) -> Option<anda_core::ToolGroupInfo> {
            self.$field.group()
        }
        fn effect(&self, args: &serde_json::Value) -> anda_core::ToolEffect {
            self.$field.effect(args)
        }
        fn supported_resource_tags(&self) -> Vec<String> {
            self.$field.supported_resource_tags()
        }
        async fn init(
            &self,
            ctx: anda_engine::context::BaseCtx,
        ) -> Result<(), anda_core::BoxError> {
            self.$field.init(ctx).await
        }
    };
}

/// Forwards every metadata/init method of `Tool<BaseCtx>` (`name`,
/// `description`, `definition`, `group`, `effect`, `supported_resource_tags`,
/// `init`) from `self.$field`, leaving only `call` for the wrapper.
macro_rules! delegate_tool_methods {
    ($field:tt) => {
        $crate::util::tool_effect::delegate_tool_core_methods!($field);
        fn description(&self) -> String {
            self.$field.description()
        }
        fn definition(&self) -> anda_core::FunctionDefinition {
            self.$field.definition()
        }
    };
}

/// Forwards every metadata/init method of `Agent<AgentCtx>` from `self.$field`,
/// leaving only `run` for the wrapper.
macro_rules! delegate_agent_methods {
    ($field:tt) => {
        fn name(&self) -> String {
            self.$field.name()
        }
        fn description(&self) -> String {
            self.$field.description()
        }
        fn definition(&self) -> anda_core::FunctionDefinition {
            self.$field.definition()
        }
        fn group(&self) -> Option<anda_core::ToolGroupInfo> {
            self.$field.group()
        }
        fn supported_resource_tags(&self) -> Vec<String> {
            self.$field.supported_resource_tags()
        }
        fn tool_dependencies(&self) -> Vec<String> {
            self.$field.tool_dependencies()
        }
        async fn init(
            &self,
            ctx: anda_engine::context::AgentCtx,
        ) -> Result<(), anda_core::BoxError> {
            self.$field.init(ctx).await
        }
    };
}

/// Forwards every metadata/lifecycle method of `ToolProvider<BaseCtx>` from
/// `self.$field`, leaving only `call` for the wrapper.
macro_rules! delegate_tool_provider_methods {
    ($field:tt) => {
        fn name(&self) -> String {
            self.$field.name()
        }
        fn definitions(&self, names: Option<&[String]>) -> Vec<anda_core::FunctionDefinition> {
            self.$field.definitions(names)
        }
        fn groups(&self) -> Vec<anda_core::ToolGroup> {
            self.$field.groups()
        }
        fn contains_lowercase(&self, name: &str) -> bool {
            self.$field.contains_lowercase(name)
        }
        fn effect(&self, name: &str, args: &serde_json::Value) -> anda_core::ToolEffect {
            self.$field.effect(name, args)
        }
        fn supported_resource_tags(&self, name: &str) -> Vec<String> {
            self.$field.supported_resource_tags(name)
        }
        fn select_resources(
            &self,
            name: &str,
            resources: &mut Vec<anda_core::Resource>,
        ) -> Vec<anda_core::Resource> {
            self.$field.select_resources(name, resources)
        }
        fn init(
            &self,
            ctx: anda_engine::context::BaseCtx,
        ) -> anda_core::BoxFut<'_, Result<(), anda_core::BoxError>> {
            self.$field.init(ctx)
        }
        fn refresh(&self) -> anda_core::BoxFut<'_, Result<(), anda_core::BoxError>> {
            self.$field.refresh()
        }
    };
}

pub(crate) use {
    delegate_agent_methods, delegate_tool_core_methods, delegate_tool_methods,
    delegate_tool_provider_methods,
};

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
