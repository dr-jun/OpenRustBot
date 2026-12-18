//! The Rust port of `packages/phone-protocol/src/pairing-link.ts`.
//!
//! Pure Rust implementation matching OpenMausBot v0.1.177 (`f02fb41`) `openmausbot://pair`
//! QR/link builder, endpoint filter, P-256 secret key validator, and E2E descriptor encoder.

#![forbid(unsafe_code)]

use std::collections::HashSet;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::{Map, Value, json};
use url::Url;

const MAX_PAIRING_HOSTS: usize = 8;

fn is_js_undefined(v: &Value) -> bool {
    v.as_object()
        .is_some_and(|m| m.len() == 1 && m.get("$undefined") == Some(&Value::Bool(true)))
}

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

fn is_b64u_field(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_relay_host(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("relay") else {
        return false;
    };
    let Some(num) = rest.strip_suffix(".openmausbot.com") else {
        return false;
    };
    let bytes = num.as_bytes();
    match bytes.len() {
        1 => (b'1'..=b'9').contains(&bytes[0]),
        2 => (b'1'..=b'9').contains(&bytes[0]) && bytes[1].is_ascii_digit(),
        _ => false,
    }
}

fn is_js_integer(v: &Value) -> Option<i64> {
    let n = v.as_number()?;
    if let Some(i) = n.as_i64() {
        return Some(i);
    }
    let f = n.as_f64()?;
    if f.is_finite() && f.fract() == 0.0 && f >= (i64::MIN as f64) && f <= (i64::MAX as f64) {
        Some(f as i64)
    } else {
        None
    }
}

fn encode_uri_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len() + 16);
    for b in input.bytes() {
        let unescaped = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if unescaped {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

fn is_valid_token(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("omb_pair_") else {
        return false;
    };
    rest.len() == 43 && is_b64u_field(rest)
}

fn valid_secret_public_key(value: Option<&str>) -> Option<String> {
    let v = value?;
    if v.len() != 87 || !is_b64u_field(v) {
        return None;
    }
    let mut b64 = String::with_capacity(88);
    for ch in v.chars() {
        match ch {
            '-' => b64.push('+'),
            '_' => b64.push('/'),
            _ => b64.push(ch),
        }
    }
    b64.push('=');
    let decoded = STANDARD.decode(&b64).ok()?;
    if decoded.len() != 65 || decoded[0] != 4 {
        return None;
    }
    let reencoded = URL_SAFE_NO_PAD.encode(&decoded);
    if reencoded == v {
        Some(v.to_string())
    } else {
        None
    }
}

fn link_address(address: &str, port: Option<i64>) -> Option<String> {
    let value = js_trim(address);
    if value.is_empty() {
        return None;
    }
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let parsed = Url::parse(value).ok()?;
        if !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.path() != "/"
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return None;
        }
        return Some(parsed.origin().ascii_serialization());
    }
    let p = port?;
    if !(1..=65_535).contains(&p) {
        return None;
    }
    let authority = if value.contains(':') && !value.starts_with('[') {
        format!("[{value}]")
    } else {
        value.to_string()
    };
    Some(format!("{authority}:{p}"))
}

/// Port of `encodePairingE2E` (`packages/phone-protocol/src/pairing-link.ts:25`).
pub fn encode_pairing_e2_e(descriptor: Option<Value>) -> Result<Option<String>, String> {
    let Some(val) = descriptor else {
        return Ok(None);
    };
    let Some(obj) = val.as_object() else {
        return Ok(None);
    };
    if is_js_undefined(&val) {
        return Ok(None);
    }
    if obj.get("v").and_then(is_js_integer) != Some(1) {
        return Ok(None);
    }
    let Some(k) = obj.get("k").and_then(Value::as_str) else {
        return Ok(None);
    };
    if k.len() != 87 || !is_b64u_field(k) {
        return Ok(None);
    }

    let mut payload = Map::new();
    payload.insert("v".to_string(), Value::from(1));
    payload.insert("k".to_string(), Value::from(k));

    if let Some(h) = obj.get("h").and_then(Value::as_str)
        && h.len() == 22
        && is_b64u_field(h)
        && let Some(r_arr) = obj.get("r").and_then(Value::as_array)
        && !r_arr.is_empty()
        && r_arr.len() <= 4
        && r_arr
            .iter()
            .all(|node| node.as_str().is_some_and(is_relay_host))
    {
        payload.insert("h".to_string(), Value::from(h));
        payload.insert("r".to_string(), Value::Array(r_arr.clone()));
    }

    let json_str = serde_json::to_string(&Value::Object(payload)).map_err(|e| e.to_string())?;
    let encoded = URL_SAFE_NO_PAD.encode(json_str.as_bytes());
    if encoded.len() <= 1024 {
        Ok(Some(encoded))
    } else {
        Ok(None)
    }
}

/// Port of `qrEndpoints` (`packages/phone-protocol/src/pairing-link.ts:68`).
pub fn qr_endpoints(endpoints: Option<Value>) -> Result<Vec<Value>, String> {
    let list = match endpoints {
        None => return Ok(Vec::new()),
        Some(v) if v.is_null() || is_js_undefined(&v) => return Ok(Vec::new()),
        // Strings are iterable in JS, yielding 1-char strings that never satisfy the endpoint check.
        Some(Value::String(_)) => return Ok(Vec::new()),
        Some(Value::Array(arr)) => arr,
        Some(_) => return Err("(endpoints ?? []) is not iterable".to_string()),
    };
    let mut seen = HashSet::new();
    let mut valid: Vec<(i64, Value)> = Vec::new();

    for endpoint in list {
        let Some(obj) = endpoint.as_object() else {
            continue;
        };
        if is_js_undefined(&endpoint) {
            continue;
        }
        let Some(kind) = obj.get("kind").and_then(Value::as_str) else {
            continue;
        };
        if !matches!(kind, "hosted" | "tailnet" | "lan" | "bonjour") {
            continue;
        }
        let Some(priority) = obj.get("priority").and_then(is_js_integer) else {
            continue;
        };
        if !(0..=1_000_000).contains(&priority) {
            continue;
        }
        let Some(raw_url) = obj.get("url").and_then(Value::as_str) else {
            continue;
        };
        let Ok(parsed) = Url::parse(raw_url) else {
            continue;
        };
        let expected_scheme = if kind == "hosted" { "https" } else { "http" };
        if parsed.scheme() != expected_scheme {
            continue;
        }
        let Some(host_raw) = parsed.host_str() else {
            continue;
        };
        let hostname = host_raw.to_ascii_lowercase();
        let hostname = hostname.strip_suffix('.').unwrap_or(&hostname);
        if hostname.split('.').any(|label| label.is_empty()) {
            continue;
        }
        if kind == "tailnet" && !hostname.ends_with(".ts.net") {
            continue;
        }
        if parsed.port() == Some(0) {
            continue;
        }
        if !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.path() != "/"
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            continue;
        }
        let origin = parsed.origin().ascii_serialization();
        if !seen.insert(origin.clone()) {
            continue;
        }
        valid.push((
            priority,
            json!({
                "url": origin,
                "kind": kind,
                "priority": priority,
            }),
        ));
    }

    valid.sort_by_key(|(p, _)| *p);
    Ok(valid
        .into_iter()
        .take(MAX_PAIRING_HOSTS)
        .map(|(_, v)| v)
        .collect())
}

/// Port of `phonePairingLink` (`packages/phone-protocol/src/pairing-link.ts:165`).
pub fn phone_pairing_link(arg0: Value) -> Result<Option<String>, String> {
    if arg0.is_null() {
        return Err(
            "Cannot destructure property 'address' of 'object null' as it is null.".to_string(),
        );
    }
    if is_js_undefined(&arg0) {
        return Err(
            "Cannot destructure property 'address' of 'undefined' as it is undefined.".to_string(),
        );
    }

    let obj = arg0.as_object();
    let address_val = obj.and_then(|m| m.get("address"));
    let Some(address) = address_val.and_then(Value::as_str) else {
        return Err("Cannot read properties of undefined (reading 'trim')".to_string());
    };

    let port = obj
        .and_then(|m| m.get("port"))
        .filter(|v| !v.is_null() && !is_js_undefined(v))
        .and_then(is_js_integer);
    let Some(dial) = link_address(address, port) else {
        return Ok(None);
    };

    let token_ok = obj
        .and_then(|m| m.get("token"))
        .and_then(Value::as_str)
        .filter(|t| is_valid_token(t));
    let Some(token) = token_ok else {
        return Ok(None);
    };

    let code_val = obj
        .and_then(|m| m.get("code"))
        .filter(|v| !is_js_undefined(v));
    let code = if let Some(cv) = code_val {
        let Some(cs) = cv.as_str() else {
            return Ok(None);
        };
        if cs.len() != 6 || !cs.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(None);
        }
        Some(cs.to_string())
    } else {
        None
    };

    let mut fields: Vec<(&str, String)> = vec![("address", dial), ("token", token.to_string())];
    if let Some(c) = code {
        fields.push(("code", c));
    }
    if let Some(name_str) = obj.and_then(|m| m.get("name")).and_then(Value::as_str) {
        let trimmed = js_trim(name_str);
        if !trimmed.is_empty() {
            fields.push(("name", trimmed.to_string()));
        }
    }

    if let Some(hosts_arr) = obj.and_then(|m| m.get("hosts")).and_then(Value::as_array) {
        let candidates: Vec<String> = hosts_arr
            .iter()
            .filter_map(Value::as_str)
            .map(js_trim)
            .filter(|s| {
                !s.is_empty()
                    && !s.chars().any(|c| {
                        is_js_whitespace(c) || matches!(c, '/' | '?' | '#' | ',' | '[' | ']')
                    })
            })
            .take(MAX_PAIRING_HOSTS)
            .map(str::to_string)
            .collect();
        if !candidates.is_empty() {
            fields.push(("hosts", candidates.join(",")));
        }
    }

    if let Some(ep_val) = obj
        .and_then(|m| m.get("endpoints"))
        .filter(|v| !v.is_null() && !is_js_undefined(v))
    {
        let routes = qr_endpoints(Some(ep_val.clone()))?;
        if !routes.is_empty() {
            let routes_json =
                serde_json::to_string(&Value::Array(routes)).map_err(|e| e.to_string())?;
            fields.push(("endpoints", URL_SAFE_NO_PAD.encode(routes_json.as_bytes())));
        }
    }

    if let Some(sk) = valid_secret_public_key(
        obj.and_then(|m| m.get("secretPublicKey"))
            .and_then(Value::as_str),
    ) {
        fields.push(("secretKey", sk));
    }

    if let Some(e2e_val) = obj.and_then(|m| m.get("e2e")).cloned()
        && let Some(desc) = encode_pairing_e2_e(Some(e2e_val))?
    {
        fields.push(("e2e", desc));
    }

    let query: String = fields
        .into_iter()
        .map(|(k, v)| format!("{k}={}", encode_uri_component(&v)))
        .collect::<Vec<_>>()
        .join("&");

    Ok(Some(format!("openmausbot://pair?{query}")))
}
