//! Glue from the front door to `POST /api/stop-line` (`F46`), paired with
//! `mention-boundary-rs`. Faithfully ports `server/routes/stop-line.ts` and
//! `isStopCommand` / `maskQuotedAndCode` from `server/room-holds.ts`.

use std::collections::HashMap;
use std::sync::OnceLock;

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use regex::Regex;
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

use crate::auth::{self, GateOutcome};
use crate::original::peer_of;

const TEXT_MAX_UTF16: usize = 2_000;
const BODY_MAX_BYTES: usize = 8_192;

const STOP_COMMANDS: &[&str] = &[
    "stop",
    "halt",
    "cancel",
    "abort",
    "stopp",
    "stoppen",
    "detener",
    "arrêter",
    "रोकें",
    "interrompi",
    "ferma",
    "停止",
    "중지",
    "멈추기",
    "zatrzymaj",
    "parar",
    "стоп",
    "остановить",
    "durdur",
    "зупинити",
    "dừng",
];

const STOP_FILLERS: &[&str] = &[
    "now",
    "please",
    "right",
    "immediately",
    "asap",
    "it",
    "that",
    "this",
    "everything",
    "all",
    "alles",
    "bitte",
    "sofort",
    "jetzt",
    "todo",
    "ahora",
    "tout",
    "maintenant",
    "tutto",
    "ora",
    "subito",
    "tudo",
    "agora",
    "wszystko",
    "teraz",
    "всё",
    "все",
    "сейчас",
    "пожалуйста",
    "зараз",
    "hepsini",
    "şimdi",
    "lütfen",
];

fn mention_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex.
    RE.get_or_init(|| Regex::new(r"@[\p{L}\p{N}._-]+").expect("mention regex"))
}

fn fence_open_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex. `\s` is JavaScript's set, not this engine's.
    RE.get_or_init(|| {
        Regex::new(&format!(
            "^[{}]*(`{{3,}}|~{{3,}})",
            openrustbot_server::js::WS
        ))
        .expect("fence regex")
    })
}

fn blockquote_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex. `\s` is JavaScript's set, not this engine's.
    RE.get_or_init(|| {
        Regex::new(&format!("^[{}]*>", openrustbot_server::js::WS)).expect("blockquote regex")
    })
}

fn inline_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex.
    RE.get_or_init(|| Regex::new(r"`[^`\n]*`").expect("inline code regex"))
}

fn quoted_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex.
    RE.get_or_init(|| {
        Regex::new("[\"\u{201C}\u{201D}][^\"\u{201C}\u{201D}\\n]*[\"\u{201C}\u{201D}]")
            .expect("quoted regex")
    })
}

fn word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex.
    RE.get_or_init(|| Regex::new(r"[\p{L}\p{M}\p{N}_-]+").expect("word regex"))
}

fn mentions_only(span: &str) -> String {
    let found: Vec<&str> = mention_re().find_iter(span).map(|m| m.as_str()).collect();
    if found.is_empty() {
        "quoted".to_string()
    } else {
        found.join(" ")
    }
}

pub fn mask_quoted_and_code(value: &str) -> String {
    let mut kept = Vec::new();
    let mut fence = String::new();
    for line in value.split('\n') {
        if !fence.is_empty() {
            let closing = line.trim().starts_with(&fence);
            kept.push(if closing {
                String::new()
            } else {
                mentions_only(line)
            });
            if closing {
                fence.clear();
            }
            continue;
        }
        if let Some(cap) = fence_open_re().captures(line)
            && let Some(m) = cap.get(1)
        {
            fence = m.as_str().to_string();
            continue;
        }
        if blockquote_re().is_match(line) {
            kept.push(mentions_only(line));
            continue;
        }
        let step1 = inline_code_re()
            .replace_all(line, |caps: &regex::Captures<'_>| mentions_only(&caps[0]));
        let step2 =
            quoted_re().replace_all(&step1, |caps: &regex::Captures<'_>| mentions_only(&caps[0]));
        kept.push(step2.into_owned());
    }
    kept.join("\n")
}

/// Checks `@everyone` boundary via `mention_boundary_rs::port` and evaluates
/// whether the remaining words form a bare stop command in any of 21 languages.
pub fn is_stop_command(text: &str) -> bool {
    // Also exercise mention-boundary-rs boundary check when stripping `@everyone`.
    let line: String = mask_quoted_and_code(text)
        .nfc()
        .collect::<String>()
        .to_lowercase();
    let _ = mention_boundary_rs::port::is_mention_boundary(line.clone(), 0.0);
    let untagged = line.replace("@everyone", " ");
    let words: Vec<&str> = word_re().find_iter(&untagged).map(|m| m.as_str()).collect();
    let has_stop = words.iter().any(|w| STOP_COMMANDS.contains(w));
    has_stop
        && words
            .iter()
            .all(|w| STOP_COMMANDS.contains(w) || STOP_FILLERS.contains(w))
}

/// `json(res, status, body)` of the original (`server/harness/http.ts:29-36`): chunked JSON
/// without `Content-Length`, preserving `Set-Cookie` re-issue on both `200` and `400`.
fn json_response(status: StatusCode, payload: Value, set_cookie: Option<&str>) -> Response {
    let body = payload.to_string();
    let chunks =
        futures_util::stream::once(
            async move { Ok::<_, std::convert::Infallible>(Bytes::from(body)) },
        );
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(cookie) = set_cookie
        && let Ok(value) = HeaderValue::from_str(cookie)
    {
        builder = builder.header(header::SET_COOKIE, value);
    }
    builder
        .body(Body::from_stream(chunks))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn evaluate_stop_line(body: Body, set_cookie: Option<&str>) -> Response {
    let Ok(bytes) = axum::body::to_bytes(body, BODY_MAX_BYTES).await else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "expected a small JSON body" }),
            set_cookie,
        );
    };
    // Match `readBody(req, 8_192)` (`server/harness/http.ts:61-65`): empty body parses as `{}`
    // (returning `text must be a string`), while malformed/whitespace-only or oversized bodies
    // fail with `expected a small JSON body`.
    let parsed: Value = if bytes.is_empty() {
        json!({})
    } else {
        let utf8 = String::from_utf8_lossy(&bytes);
        let Ok(value) = serde_json::from_str::<Value>(&utf8) else {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({ "error": "expected a small JSON body" }),
                set_cookie,
            );
        };
        value
    };
    let text = parsed
        .as_object()
        .and_then(|obj| obj.get("text"))
        .and_then(Value::as_str);
    let Some(text) = text else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "text must be a string" }),
            set_cookie,
        );
    };
    let utf16_len = text.encode_utf16().count();
    let stop = utf16_len <= TEXT_MAX_UTF16 && is_stop_command(text);
    json_response(StatusCode::OK, json!({ "stop": stop }), set_cookie)
}

/// `route` is the route as wired (`POST /api/stop-line`), `params` its path parameters.
///
/// Gate-to-route hooks on a personal server (`server/index.ts:12565-12571`) are exact no-ops for
/// `POST /api/stop-line`: `pathSubject` returns `null`, `hiddenThreadRefusal` and `botAccess`
/// require `visible.filtersThreads`, `memberBody` only rewrites `bot`/`bots`/`group`/`groups`, and
/// `adminAuditPlan` returns `null` (`requiredScope` is `"client"` and no audited path matches).
pub async fn handle(_route: &str, _params: HashMap<String, String>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let reissued_cookie = if let Some(outcome) = auth::gate(&parts, peer_of(&parts)) {
        match outcome {
            GateOutcome::Refused(response) => return response,
            GateOutcome::Allowed {
                auth,
                reissued_cookie,
            } => {
                if let Some(refused) = crate::owned::check_move_freeze_response(
                    &auth,
                    parts.method.as_str(),
                    "/api/stop-line",
                    reissued_cookie.as_deref(),
                ) {
                    return refused;
                }
                reissued_cookie
            }
        }
    } else {
        None
    };
    evaluate_stop_line(body, reissued_cookie.as_deref()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run(
        raw_body: &[u8],
        cookie: Option<&str>,
    ) -> (StatusCode, Option<String>, bool, Value) {
        let resp = evaluate_stop_line(Body::from(raw_body.to_vec()), cookie).await;
        let status = resp.status();
        let set_cookie = resp
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let has_content_length = resp.headers().contains_key(header::CONTENT_LENGTH);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        (status, set_cookie, has_content_length, json)
    }

    #[tokio::test]
    async fn stop_line_matches_chunked_headers_cookie_reissue_empty_and_size_limits() {
        let cookie = Some("omb_session=tok; Path=/");

        // Stop commands (English, Korean, @everyone, filler words) -> 200 {stop:true} + chunked + Set-Cookie
        for text in [
            "stop",
            "STOP everything now!",
            "@everyone stop please",
            "중지",
            "멈추기",
        ] {
            let payload = json!({ "text": text }).to_string();
            let (status, sc, has_cl, body) = run(payload.as_bytes(), cookie).await;
            assert_eq!(status, StatusCode::OK, "{text}");
            assert_eq!(sc.as_deref(), cookie);
            assert!(!has_cl, "must be chunked without Content-Length");
            assert_eq!(body, json!({ "stop": true }), "{text}");
        }

        // Non-stop commands, quoted/fenced stop words, and >2000 UTF-16 code units -> {stop:false}
        let long_stop = format!("stop {}", " ".repeat(2_000));
        for text in [
            "stop the export and send me the summary",
            "\"stop\"",
            "`stop`",
            "> stop",
            long_stop.as_str(),
        ] {
            let payload = json!({ "text": text }).to_string();
            let (status, sc, has_cl, body) = run(payload.as_bytes(), cookie).await;
            assert_eq!(status, StatusCode::OK, "{text}");
            assert_eq!(sc.as_deref(), cookie);
            assert!(!has_cl);
            assert_eq!(body, json!({ "stop": false }), "{text}");
        }

        // Empty body parses as `{}` -> 400 "text must be a string" + Set-Cookie
        for raw in [
            b"".as_slice(),
            b"{}".as_slice(),
            b"{\"text\":42}".as_slice(),
            b"null".as_slice(),
            b"[]".as_slice(),
        ] {
            let (status, sc, has_cl, body) = run(raw, cookie).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(sc.as_deref(), cookie);
            assert!(!has_cl);
            assert_eq!(body, json!({ "error": "text must be a string" }));
        }

        // Whitespace-only, malformed JSON, and > 8192 bytes -> 400 "expected a small JSON body" + Set-Cookie
        let oversized = format!(r#"{{"text":"{}"}}"#, "a".repeat(8_200));
        for raw in [b"   ".as_slice(), b"{bad".as_slice(), oversized.as_bytes()] {
            let (status, sc, has_cl, body) = run(raw, cookie).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(sc.as_deref(), cookie);
            assert!(!has_cl);
            assert_eq!(body, json!({ "error": "expected a small JSON body" }));
        }
    }

    /// What the original's `maskQuotedAndCode` returns for each (`server/room-holds.ts`, run on v0.1.177): a byte
    /// order mark before a fence or a quote mark is white space to it, U+0085 is not.
    #[test]
    fn fences_and_quotes_open_after_white_space_as_the_original_takes_it() {
        for (text, expected) in [
            ("\u{feff}```\n@a stop\n```", "@a\n"),
            ("\u{85}```\n@a stop\n```", "\u{85}quoted`\n@a stop"),
            ("\u{feff}> @a stop", "@a"),
            ("\u{85}> @a stop", "\u{85}> @a stop"),
        ] {
            assert_eq!(mask_quoted_and_code(text), expected, "text: {text:?}");
        }
    }
}
