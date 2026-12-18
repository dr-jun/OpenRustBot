//! The link between a person's computer and their Cloud (`server/bot-link/link.ts`,
//! `server/bot-link/dial.ts`, `server/routes/bot-link.ts`, feature F35), in the one state a place
//! this port owns is in: off. A place that keeps a link (`bot-link.json`) stays with the original
//! (`config::Settings::unported`), so here no computer is ever dialled, no Cloud takes a
//! computer's link, and no link sign-in is issued.
//!
//! What the off link still answers: its switch's word (`{ on: false }`, with the Clouds whose
//! link was turned off before they could be told, from `bot-link-ended.json`), the bodies the
//! switch and the pairing take, and the refusals of the routes that need a link.
//!
//! Not ported (the routes answer `501`, see `routes/bot_link.rs`):
//! - Turning the link on (`PUT /api/bot-link` `{ on: true, .. }` with an `https` or loopback
//!   address): the computer would dial the Cloud.
//! - `PUT /api/bot-link` `{ cloud: "awake", origin }` while a link to that Cloud ended untold: the
//!   computer would tell it (`bye`, a request to the Cloud).
//! - Pairing a computer (`POST /api/bot-link/pair` with a body it takes, by the owner): issuing
//!   the link's own sign-in and taking the computer's link.
//! - A `bot-link-ended.json` with half of a surrogate pair in it.

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::bot_link_protocol::{LINK_EXPIRES_MS, place_valid};
use crate::js::trim;
use crate::js_text::{is_space, json_parse};
use crate::places_elsewhere::lone_surrogate_escape;

/// `ENDED_FILE`.
pub const ENDED_FILE: &str = "bot-link-ended.json";

/// One of `bot-link-ended.json`: a link turned off while its Cloud could not be told.
#[derive(Debug, Clone, PartialEq)]
pub struct Ended {
    pub origin: String,
    pub token: String,
    pub at: f64,
}

/// `endedSchema`: at most ten `{ origin, token, at }` (other keys dropped).
fn parse_ended(value: &Value) -> Option<Vec<Ended>> {
    let items = value.as_array()?;
    if items.len() > 10 {
        return None;
    }
    items
        .iter()
        .map(|item| {
            let item = item.as_object()?;
            Some(Ended {
                origin: item.get("origin")?.as_str()?.to_owned(),
                token: item.get("token")?.as_str()?.to_owned(),
                at: item.get("at")?.as_f64().filter(|at| at.is_finite())?,
            })
        })
        .collect()
}

/// `readEnded()`: the links that ended untold within the link's term. `Err` names a file this port
/// cannot read as the original does.
pub fn read_ended(data_dir: &Path, now: f64) -> Result<Vec<Ended>, String> {
    let Ok(bytes) = std::fs::read(data_dir.join(ENDED_FILE)) else {
        return Ok(Vec::new());
    };
    let text = String::from_utf8_lossy(&bytes);
    let Some(ended) = json_parse(&text).as_ref().and_then(parse_ended) else {
        return Ok(Vec::new());
    };
    if lone_surrogate_escape(&text) {
        return Err(format!(
            "a {ENDED_FILE} with half of a surrogate pair in it"
        ));
    }
    Ok(ended
        .into_iter()
        .filter(|one| now - one.at <= LINK_EXPIRES_MS)
        .collect())
}

/// `link.status()` of a link that is off: `{ on: false }`, with each Cloud still to be told once.
pub fn off_status(ended: &[Ended]) -> Value {
    let mut origins: Vec<&str> = Vec::new();
    for one in ended {
        if !origins.contains(&one.origin.as_str()) {
            origins.push(&one.origin);
        }
    }
    let mut out = Map::new();
    out.insert("on".into(), Value::Bool(false));
    if !origins.is_empty() {
        out.insert("ended".into(), json!(origins));
    }
    Value::Object(out)
}

/// What a `PUT /api/bot-link` body says (`switchBody`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Switch {
    /// `{ on: true, origin, token, name, cloud, account? }`.
    On { origin: String },
    /// `{ on: false }`.
    Off,
    /// `{ cloud: "asleep" | "awake", origin }`.
    Cloud { awake: bool, origin: String },
}

/// `z.string().trim().min(1).max(120)`.
fn name_valid(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|text| (1..=120).contains(&trim(text).chars().count()))
}

/// `z.string().max(300).regex(/^https?:\/\/[^/\s]+$/u)`.
fn origin(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    if text.chars().count() > 300 {
        return None;
    }
    let rest = text
        .strip_prefix("https://")
        .or_else(|| text.strip_prefix("http://"))?;
    (!rest.is_empty() && !rest.chars().any(|c| c == '/' || is_space(c))).then(|| text.to_owned())
}

/// The keys of a strict object.
fn only(object: &Map<String, Value>, known: &[&str]) -> bool {
    object.keys().all(|key| known.contains(&key.as_str()))
}

/// `switchBody.safeParse(body)`: the first of its three shapes the body fits.
pub fn parse_switch(body: &Value) -> Option<Switch> {
    let object = body.as_object()?;
    let on = object.get("on");
    if on == Some(&Value::Bool(true))
        && only(
            object,
            &["on", "origin", "token", "name", "cloud", "account"],
        )
        && let Some(address) = origin(object.get("origin"))
        && object
            .get("token")
            .and_then(Value::as_str)
            .is_some_and(|token| (16..=512).contains(&token.chars().count()))
        && name_valid(object.get("name"))
        && object.get("cloud").is_some_and(place_valid)
        && object
            .get("account")
            .is_none_or(|account| account.as_str().is_some_and(|a| a.chars().count() <= 200))
    {
        return Some(Switch::On { origin: address });
    }
    if on == Some(&Value::Bool(false)) && only(object, &["on"]) {
        return Some(Switch::Off);
    }
    if only(object, &["cloud", "origin"]) {
        let awake = match object.get("cloud").and_then(Value::as_str) {
            Some("asleep") => false,
            Some("awake") => true,
            _ => return None,
        };
        return Some(Switch::Cloud {
            awake,
            origin: origin(object.get("origin"))?,
        });
    }
    None
}

/// `pairBody.safeParse(body).success`: `{ computer: { id, name }, name }`.
pub fn pair_valid(body: &Value) -> bool {
    body.as_object().is_some_and(|object| {
        only(object, &["computer", "name"])
            && object.get("computer").is_some_and(place_valid)
            && name_valid(object.get("name"))
    })
}

/// Where turning the link on to an address would go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// To the Cloud: an `https` address, or a loopback one.
    Dials,
    /// Nowhere: `The Cloud's address must be https.`
    Nowhere,
    /// `new URL(origin)` throws: `Invalid URL`.
    InvalidUrl,
    /// A host this port's URL parser refuses and the original's (ada) may take: one with a
    /// Punycode label (`xn--`) or a character that is not ASCII. Not ported.
    Unknown,
}

/// Where turning the link on to `origin` would go (the `https` check and `loopbackHost`).
pub fn origin_reach(origin: &str) -> Reach {
    if origin.starts_with("https://") {
        return Reach::Dials;
    }
    // `loopbackHost(value)`: `/^(?:localhost|127\.0\.0\.1|\[::1\])$/u.test(new URL(value).hostname)`.
    match url::Url::parse(origin) {
        Ok(url) if matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) => {
            Reach::Dials
        }
        Ok(_) => Reach::Nowhere,
        Err(_) => {
            let decoded = percent_decode(origin).to_ascii_lowercase();
            if decoded.contains("xn--") || !decoded.is_ascii() {
                Reach::Unknown
            } else {
                Reach::InvalidUrl
            }
        }
    }
}

/// `%XX` decoded, as the URL parser decodes a host before it reads it.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%'
            && let Some(byte) = bytes
                .get(at + 1..at + 3)
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ended_origins_are_listed_once_in_order() {
        let ended = [
            Ended {
                origin: "https://b".into(),
                token: "1".into(),
                at: 0.0,
            },
            Ended {
                origin: "https://a".into(),
                token: "2".into(),
                at: 0.0,
            },
            Ended {
                origin: "https://b".into(),
                token: "3".into(),
                at: 0.0,
            },
        ];
        assert_eq!(
            crate::js::stringify_raw(&off_status(&ended)),
            r#"{"on":false,"ended":["https://b","https://a"]}"#
        );
        assert_eq!(
            crate::js::stringify_raw(&off_status(&[])),
            r#"{"on":false}"#
        );
    }

    #[test]
    fn loopback_addresses_dial() {
        assert_eq!(origin_reach("https://x"), Reach::Dials);
        assert_eq!(origin_reach("http://LOCALHOST:9"), Reach::Dials);
        assert_eq!(origin_reach("http://127.1"), Reach::Dials);
        assert_eq!(origin_reach("http://[0::1]"), Reach::Dials);
        assert_eq!(origin_reach("http://example.com"), Reach::Nowhere);
        assert_eq!(origin_reach("http://a%"), Reach::InvalidUrl);
        assert_eq!(origin_reach("http://xn--"), Reach::Unknown);
        assert_eq!(origin_reach("http://%78n--a"), Reach::Unknown);
    }
}
