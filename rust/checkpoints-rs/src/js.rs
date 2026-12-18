//! The JavaScript string and number semantics `server/checkpoints.ts` leans on.

use std::cmp::Ordering;

fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\u{9}'..='\u{d}'
            | ' '
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// `String.prototype.trim()`.
pub fn trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

/// `text.length`.
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `text.slice(0, end)` for `end >= 0`. Half of a surrogate pair cut by `end` is dropped: a Rust
/// string cannot hold it.
pub fn prefix_utf16(text: &str, end: usize) -> &str {
    let mut units = 0;
    for (at, c) in text.char_indices() {
        units += c.len_utf16();
        if units > end {
            return &text[..at];
        }
    }
    text
}

/// `text.slice(0, -cut)`.
pub fn drop_last_utf16(text: &str, cut: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    String::from_utf16_lossy(&units[..units.len().saturating_sub(cut)])
}

/// The order of `Array.prototype.sort()` with no comparator: by UTF-16 code unit.
pub fn compare_utf16(left: &str, right: &str) -> Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

fn radix_digits(digits: &str, radix: u32) -> f64 {
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return f64::NAN;
    }
    digits.chars().fold(0.0, |value, c| {
        value * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))
    })
}

/// `Number(text)` for a string.
pub fn number(text: &str) -> f64 {
    let text = trim(text);
    if text.is_empty() {
        return 0.0;
    }
    if let Some(prefix) = text.get(..2) {
        match prefix {
            "0x" | "0X" => return radix_digits(&text[2..], 16),
            "0o" | "0O" => return radix_digits(&text[2..], 8),
            "0b" | "0B" => return radix_digits(&text[2..], 2),
            _ => {}
        }
    }
    let (negative, body) = match text.as_bytes()[0] {
        b'+' => (false, &text[1..]),
        b'-' => (true, &text[1..]),
        _ => (false, text),
    };
    let sign = if negative { -1.0 } else { 1.0 };
    if body == "Infinity" {
        return sign * f64::INFINITY;
    }
    let (mantissa, exponent) = match body.find(['e', 'E']) {
        Some(at) => (&body[..at], Some(&body[at + 1..])),
        None => (body, None),
    };
    let (whole, fraction) = match mantissa.find('.') {
        Some(at) => (&mantissa[..at], &mantissa[at + 1..]),
        None => (mantissa, ""),
    };
    let digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    if !digits(whole) || !digits(fraction) || (whole.is_empty() && fraction.is_empty()) {
        return f64::NAN;
    }
    let exponent = match exponent {
        None => "0".to_owned(),
        Some(exponent) => {
            let unsigned = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
            if unsigned.is_empty() || !digits(unsigned) {
                return f64::NAN;
            }
            exponent.to_owned()
        }
    };
    format!(
        "{}{whole}.{fraction}0e{exponent}",
        if whole.is_empty() { "0" } else { "" }
    )
    .parse::<f64>()
    .map_or(f64::NAN, |value| sign * value)
}

/// `Number.isSafeInteger(value)`.
pub fn is_safe_integer(value: f64) -> bool {
    value.is_finite() && value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0
}

/// `Number.prototype.toString(36)` for a whole number that is not negative.
pub fn base36(mut value: u64) -> String {
    if value == 0 {
        return "0".to_owned();
    }
    let mut digits = Vec::new();
    while value > 0 {
        digits.push(char::from_digit((value % 36) as u32, 36).unwrap_or('0'));
        value /= 36;
    }
    digits.iter().rev().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_follows_string_to_number() {
        assert_eq!(number(""), 0.0);
        assert_eq!(number("  12 \n"), 12.0);
        assert_eq!(number("0x10"), 16.0);
        assert_eq!(number("1e1"), 10.0);
        assert_eq!(number("5."), 5.0);
        assert_eq!(number(".5"), 0.5);
        assert_eq!(number("-Infinity"), f64::NEG_INFINITY);
        for bad in [
            "abc", "1_0", "inf", "nan", "1e", ".", "+", "0x", "-0x10", "1 2", "infinity",
        ] {
            assert!(number(bad).is_nan(), "{bad}");
        }
    }

    #[test]
    fn slices_and_sorts_by_utf16_unit() {
        assert_eq!(prefix_utf16("a😀b", 2), "a");
        assert_eq!(prefix_utf16("a😀b", 3), "a😀");
        assert_eq!(drop_last_utf16("x/CACHEDIR.TAG", 12), "x/");
        assert_eq!(compare_utf16("😀", "\u{ff46}"), Ordering::Less);
        assert_eq!("😀".cmp("\u{ff46}"), Ordering::Greater);
        assert_eq!(base36(1_764_391_234_567), "mijszhmv");
    }
}
