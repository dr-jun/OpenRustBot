//! The Rust port of `packages/phone-protocol/src/mention-boundary.ts`.
//!
//! Pure Rust implementation matching OpenMausBot v0.1.177 (`f02fb41`) UTF-16 offset
//! and Unicode mention boundary semantics.

#![forbid(unsafe_code)]

use std::sync::OnceLock;

use regex::Regex;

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

fn is_opening_mention_boundary(c: char) -> bool {
    matches!(
        c,
        '(' | '*'
            | '_'
            | '~'
            | '['
            | '{'
            | '<'
            | '\''
            | '"'
            | '\u{2018}'
            | '\u{201C}'
            | '\u{3008}'
            | '\u{300A}'
            | '\u{300C}'
            | '\u{300E}'
            | '\u{3010}'
            | '\u{FF08}'
    )
}

fn continuation_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: static constant regex pattern verified at compile/test time.
    RE.get_or_init(|| Regex::new(r"^[\p{L}\p{N}\p{M}_]").expect("valid mention continuation regex"))
}

/// Port of `isMentionBoundary` (`packages/phone-protocol/src/mention-boundary.ts:7`).
pub fn is_mention_boundary(text: String, at: f64) -> Result<bool, String> {
    if at == 0.0 {
        return Ok(true);
    }
    if !at.is_finite() || at < 1.0 || at.fract() != 0.0 {
        return Ok(false);
    }
    let idx = (at - 1.0) as usize;
    let code_unit = match text.encode_utf16().nth(idx) {
        Some(unit) => unit,
        None => return Ok(false),
    };
    let Some(ch) = char::from_u32(u32::from(code_unit)) else {
        return Ok(false);
    };
    Ok(is_js_whitespace(ch) || is_opening_mention_boundary(ch))
}

/// Port of `isMentionNameContinuation` (`packages/phone-protocol/src/mention-boundary.ts:14`).
pub fn is_mention_name_continuation(value: Option<String>) -> Result<bool, String> {
    let Some(s) = value else {
        return Ok(false);
    };
    Ok(continuation_re().is_match(&s))
}
