//! Declarative builders and assertions for the strict JSON Schema subset
//! shared across model-facing tools and structured outputs (zero `oneOf`,
//! `anyOf`, `allOf`, `default`, or numeric/length bounds; closed objects with
//! every declared property listed in `required`).

use serde_json::{Map, Value, json};
#[cfg(test)]
use std::collections::BTreeSet;

/// Builds a strict closed object schema (`additionalProperties: false`) whose
/// `required` array automatically lists every declared property key in order.
pub fn strict_object<'a>(fields: impl IntoIterator<Item = (&'a str, Value)>) -> Value {
    build_object(false, None, fields)
}

#[macro_export]
macro_rules! strict_schema {
    ($( $key:literal : $val:expr ),* $(,)?) => {
        $crate::util::json_schema::strict_object([
            $( ($key, $val), )*
        ])
    };
}

#[macro_export]
macro_rules! tool_meta {
    (|$this:ident| $name:expr, $desc:expr, $params:expr, $effect:expr $(, group = $group:expr)? $(, strict = $strict:expr)?) => {
        fn name(&self) -> String {
            let $this = self;
            let _ = $this;
            $name.to_string()
        }
        fn description(&self) -> String {
            let $this = self;
            let _ = $this;
            $desc.into()
        }
        fn definition(&self) -> anda_core::FunctionDefinition {
            let $this = self;
            let _ = $this;
            anda_core::FunctionDefinition {
                name: self.name(),
                description: self.description(),
                parameters: $params,
                strict: Some($crate::tool_meta!(@strict $($strict)?)),
            }
        }
        fn effect(&self, _args: &anda_core::Json) -> anda_core::ToolEffect {
            let $this = self;
            let _ = $this;
            $effect
        }
        $(
            fn group(&self) -> Option<anda_core::ToolGroupInfo> {
                let $this = self;
                let _ = $this;
                Some($group)
            }
        )?
    };
    ($name:expr, $desc:expr, $params:expr, $effect:expr $(, group = $group:expr)? $(, strict = $strict:expr)?) => {
        $crate::tool_meta!(|_self| $name, $desc, $params, $effect $(, group = $group)? $(, strict = $strict)?);
    };
    (@strict $strict:expr) => { $strict };
    (@strict) => { true };
}

#[macro_export]
macro_rules! tool_meta_by_args {
    ($name:expr, $desc:expr, $params:expr, $pred:expr $(, group = $group:expr)? $(, strict = $strict:expr)?) => {
        fn name(&self) -> String {
            $name.to_string()
        }
        fn description(&self) -> String {
            $desc.into()
        }
        fn definition(&self) -> anda_core::FunctionDefinition {
            anda_core::FunctionDefinition {
                name: self.name(),
                description: self.description(),
                parameters: $params,
                strict: Some($crate::tool_meta!(@strict $($strict)?)),
            }
        }
        fn effect(&self, args: &anda_core::Json) -> anda_core::ToolEffect {
            $crate::util::tool_effect::effect_by_args(args, $pred)
        }
        $(
            fn group(&self) -> Option<anda_core::ToolGroupInfo> {
                Some($group)
            }
        )?
    };
}

/// Builds a nullable strict closed object schema (`"type": ["object", "null"]`).
pub fn nullable_strict_object<'a>(
    description: &str,
    fields: impl IntoIterator<Item = (&'a str, Value)>,
) -> Value {
    build_object(true, Some(description), fields)
}

fn build_object<'a>(
    nullable: bool,
    description: Option<&str>,
    fields: impl IntoIterator<Item = (&'a str, Value)>,
) -> Value {
    let mut props = Map::new();
    let mut required = Vec::new();
    for (name, schema) in fields {
        required.push(Value::String(name.to_string()));
        props.insert(name.to_string(), schema);
    }
    let mut obj = Map::new();
    obj.insert(
        "type".into(),
        if nullable {
            json!(["object", "null"])
        } else {
            json!("object")
        },
    );
    if let Some(desc) = description {
        obj.insert("description".into(), Value::String(desc.to_string()));
    }
    obj.insert("properties".into(), Value::Object(props));
    obj.insert("required".into(), Value::Array(required));
    obj.insert("additionalProperties".into(), Value::Bool(false));
    Value::Object(obj)
}

fn typed_prop(ty: Value, description: &str) -> Value {
    if description.is_empty() {
        json!({ "type": ty })
    } else {
        json!({ "type": ty, "description": description })
    }
}

pub fn str_prop(description: &str) -> Value {
    typed_prop(json!("string"), description)
}

pub fn opt_str(description: &str) -> Value {
    typed_prop(json!(["string", "null"]), description)
}

pub fn int_prop(description: &str) -> Value {
    typed_prop(json!("integer"), description)
}

pub fn opt_int(description: &str) -> Value {
    typed_prop(json!(["integer", "null"]), description)
}

pub fn int_or_str(description: &str) -> Value {
    typed_prop(json!(["integer", "string"]), description)
}

pub fn opt_int_or_str(description: &str) -> Value {
    typed_prop(json!(["integer", "string", "null"]), description)
}

pub fn opt_num(description: &str) -> Value {
    typed_prop(json!(["number", "null"]), description)
}

pub fn bool_prop(description: &str) -> Value {
    typed_prop(json!("boolean"), description)
}

pub fn opt_bool(description: &str) -> Value {
    typed_prop(json!(["boolean", "null"]), description)
}

pub fn enum_prop(values: &[&str], description: &str) -> Value {
    let mut obj = Map::new();
    obj.insert("type".into(), json!("string"));
    obj.insert("enum".into(), json!(values));
    if !description.is_empty() {
        obj.insert("description".into(), Value::String(description.to_string()));
    }
    Value::Object(obj)
}

pub fn opt_enum(values: &[&str], description: &str) -> Value {
    let mut variants: Vec<Value> = values
        .iter()
        .map(|v| Value::String((*v).to_string()))
        .collect();
    variants.push(Value::Null);
    let mut obj = Map::new();
    obj.insert("type".into(), json!(["string", "null"]));
    obj.insert("enum".into(), Value::Array(variants));
    if !description.is_empty() {
        obj.insert("description".into(), Value::String(description.to_string()));
    }
    Value::Object(obj)
}

pub fn arr_prop(items: Value, description: &str) -> Value {
    let mut obj = Map::new();
    obj.insert("type".into(), json!("array"));
    if !description.is_empty() {
        obj.insert("description".into(), Value::String(description.to_string()));
    }
    obj.insert("items".into(), items);
    Value::Object(obj)
}

pub fn opt_arr(items: Value, description: &str) -> Value {
    let mut obj = Map::new();
    obj.insert("type".into(), json!(["array", "null"]));
    if !description.is_empty() {
        obj.insert("description".into(), Value::String(description.to_string()));
    }
    obj.insert("items".into(), items);
    Value::Object(obj)
}

#[cfg(test)]
pub fn assert_openai_strict_parameters(parameters: &Value) {
    assert_openai_strict_schema(parameters, "$parameters");
}

#[cfg(test)]
fn assert_openai_strict_schema(schema: &Value, path: &str) {
    let Some(object) = schema.as_object() else {
        return;
    };

    for keyword in [
        "anyOf",
        "oneOf",
        "allOf",
        "default",
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "multipleOf",
        "minLength",
        "maxLength",
        "maxItems",
        "uniqueItems",
        "contains",
        "minContains",
        "maxContains",
    ] {
        assert!(
            !object.contains_key(keyword),
            "{path} contains unsupported schema keyword {keyword}"
        );
    }
    if let Some(min) = object.get("minItems") {
        assert!(
            matches!(min.as_u64(), Some(0 | 1)),
            "{path} has unsupported minItems"
        );
    }

    if let Some(properties) = object.get("properties").and_then(Value::as_object) {
        assert_eq!(
            object.get("additionalProperties"),
            Some(&Value::Bool(false)),
            "{path} must set additionalProperties to false"
        );

        let property_keys = properties.keys().cloned().collect::<BTreeSet<_>>();
        let required_keys = object
            .get("required")
            .and_then(Value::as_array)
            .unwrap_or_else(|| panic!("{path} must define required"))
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .unwrap_or_else(|| panic!("{path}.required must contain only strings"))
                    .to_string()
            })
            .collect::<BTreeSet<_>>();

        assert_eq!(
            required_keys, property_keys,
            "{path}.required must include every property key"
        );

        for (name, property) in properties {
            assert_openai_strict_schema(property, &format!("{path}.properties.{name}"));
        }
    }

    if let Some(items) = object.get("items") {
        assert_openai_strict_schema(items, &format!("{path}.items"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepts_strict_schema_with_nested_items() {
        assert_openai_strict_parameters(&json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["names"],
            "properties": {
                "names": {
                    "type": "array",
                    "items": { "type": "string" }
                }
            }
        }));
    }

    #[test]
    fn ignores_non_object_schemas() {
        assert_openai_strict_parameters(&json!(true));
    }

    #[test]
    #[should_panic(expected = "must define required")]
    fn panics_when_required_is_missing() {
        assert_openai_strict_parameters(&json!({
            "type": "object",
            "additionalProperties": false,
            "properties": { "a": { "type": "string" } }
        }));
    }

    #[test]
    #[should_panic(expected = "required must contain only strings")]
    fn panics_when_required_holds_non_strings() {
        assert_openai_strict_parameters(&json!({
            "type": "object",
            "additionalProperties": false,
            "required": [1],
            "properties": { "a": { "type": "string" } }
        }));
    }

    #[test]
    #[should_panic(expected = "unsupported schema keyword anyOf")]
    fn panics_on_unsupported_keywords() {
        assert_openai_strict_parameters(&json!({ "anyOf": [] }));
    }

    #[test]
    #[should_panic(expected = "unsupported schema keyword maximum")]
    fn rejects_bounds_in_array_items() {
        assert_openai_strict_parameters(&json!({
            "type": "array", "items": {"type": "integer", "maximum": 50}
        }));
    }
}
