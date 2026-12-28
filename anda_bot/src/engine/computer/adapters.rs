#![allow(dead_code)]
//! Provider-agnostic and provider-native Computer Use action/coordinate normalizers.
//!
//! All provider formats (DeepSeek V4.1, OpenAI Responses `computer`, Anthropic
//! `computer_toolset_20260801`, Gemini Computer Use `0..999`, and standard strict tools)
//! converge into the same `ActionStep` + `FrameTransform` verification pipeline.

use serde_json::Value;

use super::protocol::{ActionOp, ActionStep, ExpectedCheck, FrameTransform};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputerModelAdapterKind {
    StandardStrictTools,
    OpenAiResponsesComputer,
    AnthropicToolset20260801,
    GeminiComputerUse,
    DeepSeekComputerUse,
}

impl ComputerModelAdapterKind {
    pub fn from_model_name(model: &str) -> Self {
        let lower = model.to_ascii_lowercase();
        if lower.contains("claude") {
            Self::AnthropicToolset20260801
        } else if lower.contains("gemini") {
            Self::GeminiComputerUse
        } else if lower.contains("deepseek") {
            Self::DeepSeekComputerUse
        } else if lower.contains("gpt-") && !lower.starts_with("chatgpt:") {
            Self::OpenAiResponsesComputer
        } else {
            Self::StandardStrictTools
        }
    }
}

/// Normalizes a Gemini Computer Use `0..=999` coordinate pair into Anda's `[0, 1000]` window space.
pub fn normalize_gemini_coord(x_999: i32, y_999: i32) -> Result<(u16, u16), String> {
    if !(0..=999).contains(&x_999) || !(0..=999).contains(&y_999) {
        return Err(format!(
            "Gemini coordinate ({x_999}, {y_999}) out of [0, 999] bounds"
        ));
    }
    let nx = ((f64::from(x_999) / 999.0) * 1000.0).round() as u16;
    let ny = ((f64::from(y_999) / 999.0) * 1000.0).round() as u16;
    Ok((nx.min(1000), ny.min(1000)))
}

/// Normalizes an Anthropic `computer_toolset_20260801` or OpenAI Responses `computer_call`
/// pixel-space action JSON into Anda's strict `ActionStep`, enforcing `FrameTransform` bounds.
pub fn normalize_native_pixel_action(
    adapter: ComputerModelAdapterKind,
    raw: &Value,
    transform: &FrameTransform,
) -> Result<ActionStep, String> {
    let action_name = raw
        .get("type")
        .or_else(|| raw.get("action"))
        .and_then(Value::as_str)
        .ok_or("Native computer action missing `type`/`action` field")?;

    let intent = raw
        .get("intent")
        .and_then(Value::as_str)
        .unwrap_or(action_name)
        .to_string();

    let parse_point =
        |x_val: Option<&Value>, y_val: Option<&Value>| -> Result<(u16, u16), String> {
            let x = x_val
                .and_then(Value::as_f64)
                .ok_or("Missing numeric x coordinate")?;
            let y = y_val
                .and_then(Value::as_f64)
                .ok_or("Missing numeric y coordinate")?;
            match adapter {
                ComputerModelAdapterKind::GeminiComputerUse => {
                    normalize_gemini_coord(x.round() as i32, y.round() as i32)
                }
                ComputerModelAdapterKind::AnthropicToolset20260801
                | ComputerModelAdapterKind::OpenAiResponsesComputer => {
                    transform.pixel_to_normalized(x, y)
                }
                ComputerModelAdapterKind::StandardStrictTools
                | ComputerModelAdapterKind::DeepSeekComputerUse => {
                    if !(0.0..=1000.0).contains(&x) || !(0.0..=1000.0).contains(&y) {
                        return Err(format!(
                            "Normalized point ({x}, {y}) out of [0, 1000] bounds"
                        ));
                    }
                    Ok((x.round() as u16, y.round() as u16))
                }
            }
        };

    let coord_pair = || -> Result<(u16, u16), String> {
        if let Some(arr) = raw.get("coordinate").and_then(Value::as_array)
            && arr.len() == 2
        {
            return parse_point(arr.first(), arr.get(1));
        }
        parse_point(raw.get("x"), raw.get("y"))
    };

    match action_name {
        "click" | "left_click" => {
            let (x, y) = coord_pair()?;
            Ok(ActionStep {
                op: ActionOp::Click,
                target_ref: None,
                x: Some(x),
                y: Some(y),
                to_x: None,
                to_y: None,
                value: None,
                value_is_secret: false,
                key_or_chord: None,
                scroll_dx: 0,
                scroll_dy: 0,
                expected_check: ExpectedCheck::AnyEffect,
                intent,
            })
        }
        "double_click" => {
            let (x, y) = coord_pair()?;
            Ok(ActionStep {
                op: ActionOp::DoubleClick,
                target_ref: None,
                x: Some(x),
                y: Some(y),
                to_x: None,
                to_y: None,
                value: None,
                value_is_secret: false,
                key_or_chord: None,
                scroll_dx: 0,
                scroll_dy: 0,
                expected_check: ExpectedCheck::AnyEffect,
                intent,
            })
        }
        "right_click" => {
            let (x, y) = coord_pair()?;
            Ok(ActionStep {
                op: ActionOp::RightClick,
                target_ref: None,
                x: Some(x),
                y: Some(y),
                to_x: None,
                to_y: None,
                value: None,
                value_is_secret: false,
                key_or_chord: None,
                scroll_dx: 0,
                scroll_dy: 0,
                expected_check: ExpectedCheck::AnyEffect,
                intent,
            })
        }
        "move" | "mouse_move" | "hover" => {
            let (x, y) = coord_pair()?;
            Ok(ActionStep {
                op: ActionOp::Hover,
                target_ref: None,
                x: Some(x),
                y: Some(y),
                to_x: None,
                to_y: None,
                value: None,
                value_is_secret: false,
                key_or_chord: None,
                scroll_dx: 0,
                scroll_dy: 0,
                expected_check: ExpectedCheck::AnyEffect,
                intent,
            })
        }
        "scroll" => {
            let (x, y) = coord_pair().unwrap_or((500, 500));
            let dx = raw
                .get("scroll_x")
                .or_else(|| raw.get("delta_x"))
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32;
            let dy = raw
                .get("scroll_y")
                .or_else(|| raw.get("delta_y"))
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32;
            Ok(ActionStep {
                op: ActionOp::Scroll,
                target_ref: None,
                x: Some(x),
                y: Some(y),
                to_x: None,
                to_y: None,
                value: None,
                value_is_secret: false,
                key_or_chord: None,
                scroll_dx: dx,
                scroll_dy: dy,
                expected_check: ExpectedCheck::AnyEffect,
                intent,
            })
        }
        "keypress" | "key" => {
            let key = raw
                .get("keys")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("+")
                })
                .or_else(|| raw.get("text").and_then(Value::as_str).map(str::to_string))
                .or_else(|| raw.get("key").and_then(Value::as_str).map(str::to_string))
                .ok_or("Missing key specification in native computer action")?;
            let op = if key.contains('+') {
                ActionOp::Hotkey
            } else {
                ActionOp::PressKey
            };
            Ok(ActionStep {
                op,
                target_ref: None,
                x: None,
                y: None,
                to_x: None,
                to_y: None,
                value: None,
                value_is_secret: false,
                key_or_chord: Some(key),
                scroll_dx: 0,
                scroll_dy: 0,
                expected_check: ExpectedCheck::AnyEffect,
                intent,
            })
        }
        other => Err(format!(
            "Unsupported native computer action `{other}` for adapter {adapter:?}"
        )),
    }
}
