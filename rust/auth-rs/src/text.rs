//! The refusals a person reads (`server/user-errors.ts`): English the server keeps sending for older
//! clients, the language-pack key a newer client translates by, and what fills its blanks.

use serde_json::{Map, Value};

use crate::js;

/// The `serverError.*` lines of `USER_ERROR` (`server/user-errors.ts:6-19`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserErrorKey {
    PairCodeWrong,
    PairTooMany,
    PairEmailCode,
    PairOldCode,
    PairScriptKey,
    PairNotACode,
    PairLinkExpired,
    EmailInvalid,
    EmailCodeFormat,
    EmailTooMany,
    EmailCodeWrong,
    EmailNotAllowed,
    EmailUnavailable,
    EmailNotSetUp,
    SignInTooMany,
    CloudPersonal,
}

impl UserErrorKey {
    pub fn key(self) -> &'static str {
        match self {
            Self::PairCodeWrong => "serverError.pair.codeWrong",
            Self::PairTooMany => "serverError.pair.tooMany",
            Self::PairEmailCode => "serverError.pair.emailCode",
            Self::PairOldCode => "serverError.pair.oldCode",
            Self::PairScriptKey => "serverError.pair.scriptKey",
            Self::PairNotACode => "serverError.pair.notACode",
            Self::PairLinkExpired => "serverError.pair.linkExpired",
            Self::EmailInvalid => "serverError.email.invalid",
            Self::EmailCodeFormat => "serverError.email.codeFormat",
            Self::EmailTooMany => "serverError.email.tooMany",
            Self::EmailCodeWrong => "serverError.email.codeWrong",
            Self::EmailNotAllowed => "serverError.email.notAllowed",
            Self::EmailUnavailable => "serverError.email.unavailable",
            Self::EmailNotSetUp => "serverError.email.notSetUp",
            Self::SignInTooMany => "serverError.signIn.tooMany",
            Self::CloudPersonal => "serverError.cloud.personal",
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Self::PairCodeWrong => {
                "pairing code is wrong or has expired; create a new one on the server"
            }
            Self::PairTooMany => "Too many wrong codes. Try again at {time}.",
            Self::PairEmailCode => {
                "That's a sign-in code from an email. Pairing needs a 12-character code like 7KQ2-M9XD-H4TP."
            }
            Self::PairOldCode => {
                "That code is for the phone app. Pairing here needs a 12-character code like 7KQ2-M9XD-H4TP, made in Settings → Phone & devices on the computer or server you are connecting to."
            }
            Self::PairScriptKey => "That's a script key. Pairing needs a pairing code.",
            Self::PairNotACode => {
                "That isn't a pairing code. Pairing needs a 12-character code like 7KQ2-M9XD-H4TP."
            }
            Self::PairLinkExpired => "this sign-in link has expired or was already used",
            Self::EmailInvalid => "enter a valid email address",
            Self::EmailCodeFormat => "enter the 8-digit code from the email",
            Self::EmailTooMany => "too many attempts; wait a minute and request a new code",
            Self::EmailCodeWrong => "that code is wrong or has expired; request a new one",
            Self::EmailNotAllowed => {
                "this email is not on this server's sign-in list; ask the server's owner to add it"
            }
            Self::EmailUnavailable => {
                "the sign-in service could not be reached ({detail}); try again in a moment"
            }
            Self::EmailNotSetUp => "email sign-in is not set up on this server; use a pairing code",
            Self::SignInTooMany => {
                "too many failed sign-in attempts from your address; try again in {seconds}s"
            }
            Self::CloudPersonal => "My Cloud is personal: only your own devices can connect.",
        }
    }
}

/// `UserError`: `{ error, errorKey, errorParams? }`.
#[derive(Clone, Debug, PartialEq)]
pub struct UserError {
    pub error: String,
    pub error_key: String,
    pub error_params: Option<Map<String, Value>>,
}

impl UserError {
    /// Its fields in the order the original spreads them into an answer.
    pub fn write_into(&self, answer: &mut Map<String, Value>) {
        answer.insert("error".to_owned(), Value::from(self.error.clone()));
        answer.insert("errorKey".to_owned(), Value::from(self.error_key.clone()));
        if let Some(params) = &self.error_params {
            answer.insert("errorParams".to_owned(), Value::Object(params.clone()));
        }
    }

    /// Serializes `{ error, errorKey, errorParams? }` in the original's key order.
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        self.write_into(&mut out);
        Value::Object(out)
    }
}

/// `formatServerText`: each `{name}` the params have is replaced by its value; any other stays.
fn format_server_text(template: &str, params: &Map<String, Value>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let name_len = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(after.len());
        let name = &after[..name_len];
        let value = if name_len > 0 && after[name_len..].starts_with('}') {
            params.get(name)
        } else {
            None
        };
        match value {
            Some(Value::String(text)) => out.push_str(text),
            Some(Value::Number(number)) => {
                out.push_str(&js::number_text(number.as_f64().unwrap_or(f64::NAN)));
            }
            Some(_) | None => {
                out.push('{');
                rest = after;
                continue;
            }
        }
        rest = &after[name_len + 1..];
    }
    out.push_str(rest);
    out
}

/// `userError(key, params)`. The original scrubs secrets out of each text param (`redactParams`); the
/// params given here are a count, an instant and a clock time the server made, so nothing is scrubbed.
pub fn user_error(key: UserErrorKey, params: Option<Vec<(&str, Value)>>) -> UserError {
    let params: Option<Map<String, Value>> = params.map(|params| {
        params
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect()
    });
    UserError {
        error: match &params {
            Some(params) => format_server_text(key.text(), params),
            None => format_server_text(key.text(), &Map::new()),
        },
        error_key: key.key().to_owned(),
        error_params: params,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blank_is_filled_only_by_a_param_of_its_name() {
        let params: Map<String, Value> = [
            ("time".to_owned(), Value::from("12:34 UTC")),
            ("seconds".to_owned(), Value::from(300.0)),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            format_server_text("at {time}, in {seconds}s, {other} {} {time", &params),
            "at 12:34 UTC, in 300s, {other} {} {time"
        );
    }
}
