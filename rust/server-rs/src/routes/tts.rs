//! Voice routes (`server/routes/tts.ts`, feature F28):
//!
//! - `POST /api/tts/prepare`: whether a voice is ready, and a reply cut into what a voice reads
//! - `GET /api/tts/voices`: the provider's voices
//! - `POST /api/tts/voices/add`: an ElevenLabs Voice Library voice added to My Voices
//! - `POST /api/tts/speak`: a line spoken
//! - `POST /api/tts/transcribe`: speech heard
//! - Any other method on these paths: the original's fall-through `404 no route`.
//!
//! Everything a route answers before it would ask a provider is ported; asking one is refused as
//! not ported (see [`crate::voice`]). Nothing here ever speaks, hears or calls out.

use serde_json::{Value, json};

use crate::js::{slice_utf16, trim, utf16_len};
use crate::js_text::to_string;
use crate::turn::App;
use crate::voice::{
    add_voice_refusal, list_voices, speak_refusal, transcribe_refusal, user_error, voice_ready,
};

use super::calendar_calls::no_route;
use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, json_answer, read_body, refuse};

macro_rules! route_method {
    () => {
        None
    };
    ($method:literal) => {
        Some($method)
    };
}

macro_rules! tts_routes {
    ($(($($method:literal)?) $label:literal [$($seg:expr),*] => $handler:expr;)*) => {
        &[$(RouteSpec {
            label: $label,
            method: route_method!($($method)?),
            pattern: RoutePattern::Exact(&[$($seg),*]),
            paired_allowed: false,
            handler: RouteHandler::Sync($handler),
        },)*]
    };
}

pub(super) const ROUTES: &[RouteSpec] = tts_routes! {
    ("POST") "POST /api/tts/prepare" [Seg::Lit("tts"), Seg::Lit("prepare")] => prepare;
    () "ANY /api/tts/prepare" [Seg::Lit("tts"), Seg::Lit("prepare")] => no_route;
    ("GET") "GET /api/tts/voices" [Seg::Lit("tts"), Seg::Lit("voices")] => voices;
    () "ANY /api/tts/voices" [Seg::Lit("tts"), Seg::Lit("voices")] => no_route;
    ("POST") "POST /api/tts/voices/add" [Seg::Lit("tts"), Seg::Lit("voices"), Seg::Lit("add")] => add_voice;
    () "ANY /api/tts/voices/add" [Seg::Lit("tts"), Seg::Lit("voices"), Seg::Lit("add")] => no_route;
    ("POST") "POST /api/tts/speak" [Seg::Lit("tts"), Seg::Lit("speak")] => speak;
    () "ANY /api/tts/speak" [Seg::Lit("tts"), Seg::Lit("speak")] => no_route;
    ("POST") "POST /api/tts/transcribe" [Seg::Lit("tts"), Seg::Lit("transcribe")] => transcribe;
    () "ANY /api/tts/transcribe" [Seg::Lit("tts"), Seg::Lit("transcribe")] => no_route;
};

/// `body.<key>` of a read body: what reading a property of `null` throws, which the original answers
/// with 500.
fn property<'a>(body: &'a Value, key: &str) -> Result<Option<&'a Value>, Answer> {
    if body.is_null() {
        return Err(super::failed(format!(
            "Cannot read properties of null (reading '{key}')"
        )));
    }
    Ok(body.as_object().and_then(|body| body.get(key)))
}

/// `String(value ?? "")`.
fn text_of(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(value) => to_string(value),
    }
}

/// `typeof body.voiceId === "string" ? body.voiceId : undefined`.
fn voice_id(body: &Value) -> Option<&str> {
    body.as_object()
        .and_then(|body| body.get("voiceId"))
        .and_then(Value::as_str)
}

fn prepare(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    let body = match read_body(request.body_slice()) {
        Ok(body) => body,
        Err(answer) => return answer,
    };
    let text = match property(&body, "text") {
        Ok(text) => text_of(text),
        Err(answer) => return answer,
    };
    let place = app.voice();
    if place.holds_secrets() {
        return Answer::NotPorted(
            "speaking text this server would scrub of saved secrets (scrubHeldSecrets)".to_owned(),
        );
    }
    let text = crate::redact::redact_secrets_in_text(&text);
    let cfg = match place.load() {
        Ok(cfg) => cfg,
        Err(what) => return Answer::NotPorted(what),
    };
    let ready = voice_ready(&place, &cfg, voice_id(&body));
    drop(place);
    match crate::speech_text::to_utterances(
        &text,
        Some(crate::speech_text::VOICE_FIRST_BLOCK_MAX_CHARS),
    ) {
        Ok(utterances) => json_answer(200, json!({ "ready": ready, "utterances": utterances })),
        Err(what) => Answer::NotPorted(what),
    }
}

fn voices(app: &App, _request: Incoming<'_>, _params: &[&str]) -> Answer {
    let place = app.voice();
    let listed = place.load().and_then(|cfg| list_voices(&place, &cfg));
    match listed {
        Ok(voices) => json_answer(200, json!({ "voices": voices })),
        Err(what) => Answer::NotPorted(what),
    }
}

/// `/^[A-Za-z0-9]{1,128}$/`, or "".
fn library_id(value: Option<&Value>) -> &str {
    value
        .and_then(Value::as_str)
        .filter(|id| (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or("")
}

fn add_voice(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    let body = match read_body(request.body_slice()) {
        Ok(body) => body,
        Err(answer) => return answer,
    };
    let owner = match property(&body, "publicOwnerId") {
        Ok(owner) => library_id(owner),
        Err(answer) => return answer,
    };
    let voice = library_id(body.get("voiceId"));
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(|name| slice_utf16(trim(name), 0, 100))
        .unwrap_or_default();
    if owner.is_empty() || voice.is_empty() || name.is_empty() {
        return refuse(400, "publicOwnerId, voiceId and name required");
    }
    let place = app.voice();
    match place.load().and_then(|cfg| add_voice_refusal(&place, &cfg)) {
        Ok(error) => refuse(502, &error),
        Err(what) => Answer::NotPorted(what),
    }
}

fn speak(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    let body = match read_body(request.body_slice()) {
        Ok(body) => body,
        Err(answer) => return answer,
    };
    let text = match property(&body, "text") {
        Ok(text) => trim(&text_of(text)).to_owned(),
        Err(answer) => return answer,
    };
    if text.is_empty() {
        return refuse(400, "text required");
    }
    if utf16_len(&text) > 500 {
        return json_answer(413, user_error("serverError.voice.utteranceTooLong"));
    }
    let place = app.voice();
    match place
        .load()
        .and_then(|cfg| speak_refusal(&place, &cfg, voice_id(&body)))
    {
        Ok((status, body)) => json_answer(status, body),
        Err(what) => Answer::NotPorted(what),
    }
}

fn transcribe(app: &App, request: Incoming<'_>, _params: &[&str]) -> Answer {
    let mime = request
        .content_type
        .as_deref()
        .map(|raw| trim(raw.split(';').next().unwrap_or("")).to_lowercase());
    if mime.as_deref() != Some("audio/wav") {
        return refuse(400, "content-type must be audio/wav");
    }
    let place = app.voice();
    match place
        .load()
        .and_then(|cfg| transcribe_refusal(&place, &cfg))
    {
        Ok(key) => json_answer(409, user_error(key)),
        Err(what) => Answer::NotPorted(what),
    }
}
