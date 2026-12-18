//! What zod 4.6.7 (the original's `zod`) says about a value a schema refuses: the words its English
//! locale gives each issue, and the rules a check written out by hand must follow to say the same.
//! The schemas themselves are written out in the modules that port them
//! ([`crate::usage_caps_config`], [`crate::model_manifest_schema`]); this is not a port of zod.
//! [`crate::themes::schema`] keeps an older, private copy of some of these for its own schemas.
//!
//! What zod does that a reader would not guess, and that the recorded cases hold the ports to:
//!
//! - A check that fails says so and the next check of the same value still runs, unless the failed
//!   one stops the value: a wrong type does, and so does a number that is not whole under `int()`.
//!   `int()` also says that a whole number past ±(2⁵³ − 1) is too big or too small, and the value's
//!   own `min` and `max` run after that.
//! - `z.number()` refuses `Infinity` (JSON's `1e999`) as a wrong type ("received Infinity").
//! - A string's length is counted in code points: `max(128)` takes 128 emoji.
//! - An object's keys are checked in the schema's order, then the keys a strict object does not know,
//!   in JavaScript's order and as one issue (`__proto__` among them), then the object's own checks.
//!   A record's keys are checked in JavaScript's order (a whole number first); it skips `__proto__`
//!   without a word. A record's key that fails is one issue, "Invalid key in record", at the key,
//!   and its value is not checked.
//! - A list's items are checked before the list's own length.

use crate::js_text::number_string;
use crate::memory_upkeep::json::Js;

pub use crate::themes::schema::Issue;
pub(crate) use crate::themes::schema::{js_keys as keys, own_value as own, received};

/// `Number.MAX_SAFE_INTEGER`, the bound of `int()`.
pub const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// "Invalid key in record".
pub const INVALID_KEY: &str = "Invalid key in record";

/// `invalid_type`: `expected` is zod's name for the schema (`number`, `object`, `record`, …).
pub fn invalid_type(expected: &str, value: Option<&Js>) -> String {
    format!(
        "Invalid input: expected {expected}, received {}",
        received(value)
    )
}

/// `invalid_value` of `z.enum` (or a `z.literal`) over strings.
pub fn invalid_option(values: &[&str]) -> String {
    let listed = values
        .iter()
        .map(|value| format!("\"{value}\""))
        .collect::<Vec<_>>()
        .join("|");
    if values.len() == 1 {
        format!("Invalid input: expected {listed}")
    } else {
        format!("Invalid option: expected one of {listed}")
    }
}

/// The unit zod counts a length of `origin` in, when it counts one.
fn unit(origin: &str) -> Option<&'static str> {
    match origin {
        "string" => Some("characters"),
        "array" => Some("items"),
        _ => None,
    }
}

/// `too_big`. `origin` is `number`, `int`, `string` or `array`.
pub fn too_big(origin: &str, maximum: f64, inclusive: bool) -> String {
    let adj = if inclusive { "<=" } else { "<" };
    let maximum = number_string(maximum);
    match unit(origin) {
        Some(unit) => format!("Too big: expected {origin} to have {adj}{maximum} {unit}"),
        None => format!("Too big: expected {origin} to be {adj}{maximum}"),
    }
}

/// `too_small`.
pub fn too_small(origin: &str, minimum: f64, inclusive: bool) -> String {
    let adj = if inclusive { ">=" } else { ">" };
    let minimum = number_string(minimum);
    match unit(origin) {
        Some(unit) => format!("Too small: expected {origin} to have {adj}{minimum} {unit}"),
        None => format!("Too small: expected {origin} to be {adj}{minimum}"),
    }
}

/// `invalid_format` of `.regex(pattern)`; `pattern` is the expression as JavaScript prints it
/// (`/source/flags`).
pub fn no_match(pattern: &str) -> String {
    format!("Invalid string: must match pattern {pattern}")
}

/// `unrecognized_keys`: the keys as zod lists them, each in double quotes as it is.
pub fn unrecognized_keys(keys: &[&str]) -> String {
    let listed = keys
        .iter()
        .map(|key| format!("\"{key}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Unrecognized key{}: {listed}",
        if keys.len() > 1 { "s" } else { "" }
    )
}

/// The keys of an object a strict schema does not know, in the order zod lists them.
pub fn unknown_keys<'a>(entries: &'a [(String, Js)], known: &[&str]) -> Vec<&'a str> {
    keys(entries)
        .into_iter()
        .filter(|key| !known.contains(key))
        .collect()
}

/// A string's length as zod counts it: in code points.
pub fn code_points(text: &str) -> usize {
    text.chars().count()
}

/// The checks of one `z.number()` schema, in the order every schema ported here adds them:
/// `int()`, then `min` or `positive`, then `max`. A bound is `(value, inclusive)`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Number {
    pub int: bool,
    pub min: Option<(f64, bool)>,
    pub max: Option<(f64, bool)>,
}

impl Number {
    /// What zod says of `value`, in order: nothing when it passes.
    pub fn issues(&self, value: Option<&Js>) -> Vec<String> {
        let n = match value {
            Some(Js::Num(n)) if n.is_finite() => *n,
            _ => return vec![invalid_type("number", value)],
        };
        let mut said = Vec::new();
        if self.int {
            if n.fract() != 0.0 {
                return vec!["Invalid input: expected int, received number".to_owned()];
            }
            if n > MAX_SAFE_INTEGER {
                said.push(too_big("int", MAX_SAFE_INTEGER, true));
            } else if n < -MAX_SAFE_INTEGER {
                said.push(too_small("int", -MAX_SAFE_INTEGER, true));
            }
        }
        if let Some((min, inclusive)) = self.min {
            let fits = if inclusive { n >= min } else { n > min };
            if !fits {
                said.push(too_small("number", min, inclusive));
            }
        }
        if let Some((max, inclusive)) = self.max {
            let fits = if inclusive { n <= max } else { n < max };
            if !fits {
                said.push(too_big("number", max, inclusive));
            }
        }
        said
    }
}

/// The issues of one parse, each at the path of the value being checked when it was said.
#[derive(Debug, Default)]
pub struct Issues {
    path: Vec<String>,
    pub list: Vec<Issue>,
}

impl Issues {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn say(&mut self, message: impl Into<String>) {
        self.list.push(Issue {
            path: self.path.clone(),
            message: message.into(),
        });
    }

    /// Runs `check` on the value at `key` of the current one.
    pub fn at<T>(&mut self, key: &str, check: impl FnOnce(&mut Self) -> T) -> T {
        self.path.push(key.to_owned());
        let out = check(self);
        self.path.pop();
        out
    }

    /// How many issues have been said so far.
    pub fn count(&self) -> usize {
        self.list.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_are_zods() {
        assert_eq!(
            too_big("number", 1e12, true),
            "Too big: expected number to be <=1000000000000"
        );
        assert_eq!(
            too_small("number", 0.0, false),
            "Too small: expected number to be >0"
        );
        assert_eq!(
            too_big("string", 160.0, true),
            "Too big: expected string to have <=160 characters"
        );
        assert_eq!(
            too_small("array", 1.0, true),
            "Too small: expected array to have >=1 items"
        );
        assert_eq!(
            unrecognized_keys(&["a"]),
            "Unrecognized key: \"a\"".to_owned()
        );
        assert_eq!(
            invalid_option(&["a", "b"]),
            "Invalid option: expected one of \"a\"|\"b\""
        );
        let tokens = Number {
            int: true,
            min: Some((0.0, true)),
            max: Some((1e12, true)),
        };
        assert_eq!(
            tokens.issues(Some(&Js::Num(1e20))),
            [
                "Too big: expected int to be <=9007199254740991",
                "Too big: expected number to be <=1000000000000"
            ]
        );
        assert_eq!(
            tokens.issues(Some(&Js::Num(-1.5))),
            ["Invalid input: expected int, received number"]
        );
        assert_eq!(
            tokens.issues(Some(&Js::Num(f64::INFINITY))),
            ["Invalid input: expected number, received Infinity"]
        );
        assert!(tokens.issues(Some(&Js::Num(-0.0))).is_empty());
    }
}
