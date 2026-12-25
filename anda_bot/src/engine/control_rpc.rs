//! Shared control-plane HTTP / WebSocket RPC helpers for owner-only and
//! authenticated daemon management APIs (`memory_api`, `mcp/api`).

#![allow(clippy::result_large_err)]

use anda_core::Principal;
use anda_engine_server::handler::AppState;
use axum::{
    Json,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::util::tool_response::{ToolError, ToolResponse};

/// Maximum serialized byte size of control-plane RPC parameters.
pub(crate) const MAX_CONTROL_RPC_BYTES: usize = 64 * 1024;

pub(crate) type ControlReply = (StatusCode, ToolResponse);

pub(crate) fn control_error(code: &str, message: &str) -> ToolResponse {
    ToolResponse::Err {
        error: ToolError {
            code: code.into(),
            message: message.into(),
            data: Some(json!({ "reason": code })),
            ..Default::default()
        },
        result: None,
    }
}

pub(crate) fn control_ok(result: impl Serialize, next_cursor: Option<String>) -> ControlReply {
    (
        StatusCode::OK,
        ToolResponse::Ok {
            result: json!(result),
            next_cursor,
        },
    )
}

pub(crate) fn into_control_response((status, body): ControlReply) -> Response {
    (status, Json(body)).into_response()
}

pub(crate) fn check_rpc_params_size(params: &Value, domain: &str) -> Result<(), ControlReply> {
    if serde_json::to_vec(params).map_or(true, |bytes| bytes.len() > MAX_CONTROL_RPC_BYTES) {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            control_error(
                "payload_too_large",
                &format!("{domain} requests are limited to 64 KiB."),
            ),
        ));
    }
    Ok(())
}

/// Unwraps a one-element JSON array whose single item is an object, matching
/// the app RPC transport convention.
pub(crate) fn unwrap_single_object_param(params: Value) -> Value {
    match params {
        Value::Array(mut items) if items.len() == 1 && items[0].is_object() => items.remove(0),
        params => params,
    }
}

/// Verifies a non-anonymous bearer credential and extracts `(caller, token)`.
pub(crate) fn authenticate_bearer(
    app: &AppState,
    headers: &HeaderMap,
) -> Result<(Principal, String), ControlReply> {
    let caller = app
        .verify_user(headers, anda_engine::unix_ms())
        .ok()
        .filter(|p| *p != Principal::anonymous())
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                control_error("unauthorized", "A valid owner bearer is required."),
            )
        })?;
    headers
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .filter(|s| !s.is_empty())
        .map(|token| (caller, token.to_string()))
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                control_error("unauthorized", "A bearer token is required."),
            )
        })
}

/// Verifies that the HTTP caller is the local owner using `engine::verify_owner`.
pub(crate) fn verify_owner_reply(
    app: &AppState,
    headers: &HeaderMap,
    owner: Principal,
    forbidden_message: &'static str,
) -> Result<(), ControlReply> {
    crate::engine::verify_owner(app, headers, owner, forbidden_message).map_err(
        |(status, message)| {
            let code = if status == StatusCode::FORBIDDEN {
                "forbidden"
            } else {
                "unauthorized"
            };
            (status, control_error(code, message))
        },
    )
}
