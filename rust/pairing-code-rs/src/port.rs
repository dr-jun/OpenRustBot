//! The Rust port of `packages/phone-protocol/src/pairing-code.ts`.
//!
//! Pure Rust implementation matching OpenMausBot v0.1.177 (`f02fb41`) pairing-code semantics.

#![forbid(unsafe_code)]

use serde_json::{Value, json};
use url::Url;

const PAIRING_CODE_ALPHABET: &str = "23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const PAIRING_CODE_LENGTH: usize = 12;
const PAIRING_CREDENTIAL_PREFIX: &str = "omb_pair_";

fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

fn has_scheme_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    let Some(colon_slash) = s.find("://") else {
        return false;
    };
    if colon_slash == 0 {
        return false;
    }
    if !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    bytes[1..colon_slash]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
}

fn is_valid_pairing_credential(s: &str) -> bool {
    let Some(rest) = s.strip_prefix(PAIRING_CREDENTIAL_PREFIX) else {
        return false;
    };
    rest.len() == 43
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn from_link(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    let mut token_param: Option<String> = None;
    let mut code_param: Option<String> = None;
    for (k, v) in url.query_pairs() {
        if k == "token" && token_param.is_none() {
            token_param = Some(v.into_owned());
        } else if k == "code" && code_param.is_none() {
            code_param = Some(v.into_owned());
        }
    }
    if let Some(t) = token_param {
        return Some(t);
    }
    if let Some(c) = code_param {
        return Some(c);
    }
    if let Some(fragment) = url.fragment() {
        for (k, v) in url::form_urlencoded::parse(fragment.as_bytes()) {
            if k == "code" {
                return Some(v.into_owned());
            }
        }
    }
    None
}

/// Port of `normalizePairingCode` (`packages/phone-protocol/src/pairing-code.ts:9`).
pub fn normalize_pairing_code(input: String) -> Result<String, String> {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        for up in ch.to_uppercase() {
            match up {
                'A'..='Z' | '2'..='9' => out.push(up),
                '0' => out.push('O'),
                '1' => out.push('I'),
                _ => {}
            }
        }
    }
    Ok(out)
}

/// Port of `formatPairingCode` (`packages/phone-protocol/src/pairing-code.ts:17`).
pub fn format_pairing_code(code: String) -> Result<String, String> {
    let normalized = normalize_pairing_code(code.clone())?;
    if normalized.is_empty() {
        return Ok(code);
    }
    let bytes = normalized.as_bytes();
    let mut out = String::with_capacity(normalized.len() + normalized.len() / 4);
    for (idx, chunk) in bytes.chunks(4).enumerate() {
        if idx > 0 {
            out.push('-');
        }
        // INFALLIBLE: `normalized` contains only ASCII uppercase letters and digits.
        out.push_str(std::str::from_utf8(chunk).unwrap_or(""));
    }
    Ok(out)
}

/// Port of `readPairingInput` (`packages/phone-protocol/src/pairing-code.ts:95`).
pub fn read_pairing_input(raw: String) -> Result<Value, String> {
    let owned;
    let mut value = js_trim(&raw);
    if value.is_empty() {
        return Ok(json!({ "kind": "empty" }));
    }
    if has_scheme_prefix(value) {
        let Some(carried) = from_link(value) else {
            return Ok(json!({ "kind": "wrong", "problem": "notACode" }));
        };
        if carried.is_empty() {
            return Ok(json!({ "kind": "wrong", "problem": "notACode" }));
        }
        owned = carried;
        value = js_trim(&owned);
    }
    if value.starts_with("omb_sess_") {
        return Ok(json!({ "kind": "wrong", "problem": "scriptKey" }));
    }
    if value.starts_with(PAIRING_CREDENTIAL_PREFIX) {
        return if is_valid_pairing_credential(value) {
            Ok(json!({ "kind": "credential", "credential": value }))
        } else {
            Ok(json!({ "kind": "wrong", "problem": "notACode" }))
        };
    }
    let digits: String = value
        .chars()
        .filter(|&c| !is_js_whitespace(c) && c != '-')
        .collect();
    if digits.len() == 8 && digits.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(json!({ "kind": "wrong", "problem": "emailCode" }));
    }
    if digits.len() == 6 && digits.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(json!({ "kind": "wrong", "problem": "oldCode" }));
    }
    let code = normalize_pairing_code(value.to_string())?;
    if code.len() != PAIRING_CODE_LENGTH
        || code
            .chars()
            .any(|symbol| !PAIRING_CODE_ALPHABET.contains(symbol))
    {
        return Ok(json!({ "kind": "wrong", "problem": "notACode" }));
    }
    Ok(json!({ "kind": "code", "code": code }))
}
