//! Glue from the front door to `pairing-code-rs`: validates and classifies pairing input
//! for `POST /api/auth/pair` using `pairing_code_rs::port::read_pairing_input`.
//!
//! Note: stateful session redemption (`server/sessions.ts`) is scheduled for Wave 5; until
//! then, set `RUST_ANYTHING_UNIT_PAIRING_CODE=original` when exercising live pairing redemption.

use std::collections::HashMap;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::owner;

fn json_response(status: StatusCode, payload: Value) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(payload.to_string()))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// `route` is the route as wired (`POST /api/auth/pair`), `params` its path parameters.
pub async fn handle(_route: &str, _params: HashMap<String, String>, req: Request) -> Response {
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .map(owner::header_latin1)
        .unwrap_or_default();
    if !content_type
        .to_ascii_lowercase()
        .starts_with("application/json")
    {
        return json_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            json!({
                "error": "send the pairing code as JSON (content-type: application/json)",
                "code": "pairing_bad_request",
            }),
        );
    }

    let Ok(bytes) = axum::body::to_bytes(req.into_body(), 64 * 1024).await else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({
                "error": "invalid request body",
                "code": "pairing_bad_request",
            }),
        );
    };

    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let browser = body.get("browser").and_then(Value::as_bool) == Some(true);
    let wants_cookie = body.get("cookie").and_then(Value::as_bool) == Some(true);
    if browser && !wants_cookie {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({
                "error": "a browser sign-in sets this browser's cookie; send cookie: true",
                "code": "pairing_bad_request",
            }),
        );
    }

    let code = body
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let parsed = match pairing_code_rs::port::read_pairing_input(code) {
        Ok(v) => v,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({
                    "error": "invalid pairing code",
                    "code": "pairing_bad_request",
                }),
            );
        }
    };

    if parsed.get("kind").and_then(Value::as_str) == Some("wrong") {
        match parsed.get("problem").and_then(Value::as_str) {
            Some("emailCode") => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({
                        "error": "That's a sign-in code from an email. Pairing needs a 12-character code like 7KQ2-M9XD-H4TP.",
                        "errorKey": "serverError.pair.emailCode",
                        "code": "pairing_email_code",
                    }),
                );
            }
            Some("oldCode") => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({
                        "error": "That code is for the phone app. Pairing here needs a 12-character code like 7KQ2-M9XD-H4TP, made in Settings → Phone & devices on the computer or server you are connecting to.",
                        "errorKey": "serverError.pair.oldCode",
                        "code": "pairing_old_code",
                    }),
                );
            }
            Some("scriptKey") => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({
                        "error": "That's a script key. Pairing needs a pairing code.",
                        "errorKey": "serverError.pair.scriptKey",
                        "code": "pairing_script_key",
                    }),
                );
            }
            _ => {}
        }
    }

    // No active pairing matches (stateless pre-Wave-5 path).
    json_response(
        StatusCode::UNAUTHORIZED,
        json!({
            "error": "pairing code is wrong or has expired; create a new one on the server",
            "errorKey": "serverError.pair.codeWrong",
            "code": "pairing_code_wrong",
        }),
    )
}
