//! `server/usage-caps-config.ts`: the shape of `usageCaps` in `config.json`, which is also the body
//! of `PUT /api/usage/caps` (`usageCapsSchema`). A value is checked as the original's zod 4.6.7
//! checks it ([`crate::zod`]): the same issues, in the same order and words, and on success the
//! same parsed value ([`UsageCapsConfig::to_js`]).
//!
//! Every cap is optional and none is set by default; 0 or absent means no cap (the reader's rule,
//! `server/usage-caps.ts`). Days and months are UTC, as the usage ledger's are. Dollars are the
//! ledger's estimate (notional on a subscription sign-in, 0 for a model with no price), so a token
//! cap is the one that always counts.
//!
//! ```text
//! amount = number, min 0, max 1,000,000
//! tokens = number, int (safe), min 0, max 1,000,000,000,000
//! limits = strict { dailyUsd?: amount, monthlyUsd?: amount, dailyTokens?: tokens, monthlyTokens?: tokens }
//! usageCaps = strict { stops?: "unattended" | "everything", server?: limits,
//!                      bots?: record(string of 1 to 128 code points, limits) }
//! ```
//!
//! Who reads it (not wired here): `server/config.ts` (`usageCaps` of `config.json`),
//! `server/routes/usage-caps.ts` (`PUT /api/usage/caps`, whose 400 says the first issue as
//! `schemaIssue` words it: `"<path joined by .> <message>"`, or the message alone at the top).

use crate::memory_upkeep::json::Js;
use crate::zod::{self, INVALID_KEY, Issue, Issues, Number, code_points, own};

/// `amount`: dollars.
const AMOUNT: Number = Number {
    int: false,
    min: Some((0.0, true)),
    max: Some((1_000_000.0, true)),
};

/// `tokens`.
const TOKENS: Number = Number {
    int: true,
    min: Some((0.0, true)),
    max: Some((1_000_000_000_000.0, true)),
};

/// A bot id as a key of `bots`, in code points.
const BOT_ID_MAX: usize = 128;

/// The keys of `limitsSchema`, in its order.
pub const LIMIT_FIELDS: [&str; 4] = ["dailyUsd", "monthlyUsd", "dailyTokens", "monthlyTokens"];

/// The keys of `usageCapsSchema`, in its order.
const CAPS_FIELDS: [&str; 3] = ["stops", "server", "bots"];

/// `stops`: what a reached cap stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapStops {
    /// The default: routines, webhooks, app events, Bot API calls and hand-offs nobody is waiting
    /// on stop, and a person's own message still runs.
    Unattended,
    /// A person's messages stop too.
    Everything,
}

impl CapStops {
    pub const ALL: [&'static str; 2] = ["unattended", "everything"];

    pub fn as_str(self) -> &'static str {
        match self {
            CapStops::Unattended => "unattended",
            CapStops::Everything => "everything",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "unattended" => Some(CapStops::Unattended),
            "everything" => Some(CapStops::Everything),
            _ => None,
        }
    }
}

/// `CapLimits`: the caps of the whole server or of one bot. A token count is a whole number of at
/// most 10¹², so it is kept as one.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CapLimits {
    pub daily_usd: Option<f64>,
    pub monthly_usd: Option<f64>,
    pub daily_tokens: Option<u64>,
    pub monthly_tokens: Option<u64>,
}

impl CapLimits {
    /// The parsed value as zod gives it: the keys that were there, in the schema's order.
    pub fn to_js(&self) -> Js {
        let entries = [
            ("dailyUsd", self.daily_usd),
            ("monthlyUsd", self.monthly_usd),
            ("dailyTokens", self.daily_tokens.map(|n| n as f64)),
            ("monthlyTokens", self.monthly_tokens.map(|n| n as f64)),
        ];
        Js::Obj(
            entries
                .into_iter()
                .filter_map(|(key, value)| value.map(|n| (key.to_owned(), Js::Num(n))))
                .collect(),
        )
    }
}

/// `UsageCapsConfig`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageCapsConfig {
    pub stops: Option<CapStops>,
    pub server: Option<CapLimits>,
    /// By bot id, in the order JavaScript lists the record's keys (a whole number first).
    pub bots: Option<Vec<(String, CapLimits)>>,
}

impl UsageCapsConfig {
    /// The parsed value as zod gives it.
    pub fn to_js(&self) -> Js {
        let mut entries = Vec::new();
        if let Some(stops) = self.stops {
            entries.push(("stops".to_owned(), Js::string(stops.as_str())));
        }
        if let Some(server) = &self.server {
            entries.push(("server".to_owned(), server.to_js()));
        }
        if let Some(bots) = &self.bots {
            entries.push((
                "bots".to_owned(),
                Js::Obj(
                    bots.iter()
                        .map(|(id, limits)| (id.clone(), limits.to_js()))
                        .collect(),
                ),
            ));
        }
        Js::Obj(entries)
    }

    /// The parsed value as `serde_json` holds it (numbers as `JSON.stringify` writes them).
    pub fn to_value(&self) -> serde_json::Value {
        self.to_js().to_value()
    }

    /// The bot's caps, when `bots` names it.
    pub fn bot(&self, bot_id: &str) -> Option<&CapLimits> {
        self.bots
            .as_ref()?
            .iter()
            .find(|(id, _)| id == bot_id)
            .map(|(_, limits)| limits)
    }
}

/// `usageCapsSchema.safeParse(value)`: the parsed caps, or every issue zod says, in its order.
pub fn parse_usage_caps(value: &Js) -> Result<UsageCapsConfig, Vec<Issue>> {
    let mut issues = Issues::new();
    let caps = caps(Some(value), &mut issues);
    match caps {
        Some(caps) if issues.list.is_empty() => Ok(caps),
        _ => Err(issues.list),
    }
}

/// `limitsSchema.safeParse(value)`, for a caller that checks one bot's or the server's caps alone.
pub fn parse_cap_limits(value: &Js) -> Result<CapLimits, Vec<Issue>> {
    let mut issues = Issues::new();
    let limits = limits(Some(value), &mut issues);
    match limits {
        Some(limits) if issues.list.is_empty() => Ok(limits),
        _ => Err(issues.list),
    }
}

/// Reads one number of a limits object: none when the key is absent or the value is refused.
fn number(entries: &[(String, Js)], key: &str, check: Number, issues: &mut Issues) -> Option<f64> {
    let value = own(entries, key)?;
    issues.at(key, |issues| {
        let said = check.issues(Some(value));
        let refused = !said.is_empty();
        for message in said {
            issues.say(message);
        }
        match value {
            Js::Num(n) if !refused => Some(*n),
            _ => None,
        }
    })
}

fn strict(entries: &[(String, Js)], known: &[&str], issues: &mut Issues) {
    let unknown = zod::unknown_keys(entries, known);
    if !unknown.is_empty() {
        issues.say(zod::unrecognized_keys(&unknown));
    }
}

/// `limitsSchema`: the caps, or none with what is wrong said.
fn limits(value: Option<&Js>, issues: &mut Issues) -> Option<CapLimits> {
    let Some(Js::Obj(entries)) = value else {
        issues.say(zod::invalid_type("object", value));
        return None;
    };
    let before = issues.count();
    let daily_usd = number(entries, "dailyUsd", AMOUNT, issues);
    let monthly_usd = number(entries, "monthlyUsd", AMOUNT, issues);
    // A whole number of at most 10¹² (or -0, which is 0): exact as a u64.
    let daily_tokens = number(entries, "dailyTokens", TOKENS, issues).map(|n| n as u64);
    let monthly_tokens = number(entries, "monthlyTokens", TOKENS, issues).map(|n| n as u64);
    strict(entries, &LIMIT_FIELDS, issues);
    (issues.count() == before).then_some(CapLimits {
        daily_usd,
        monthly_usd,
        daily_tokens,
        monthly_tokens,
    })
}

/// `stops`.
fn stops(value: &Js, issues: &mut Issues) -> Option<CapStops> {
    let stops = value.as_str().and_then(CapStops::from_name);
    if stops.is_none() {
        issues.say(zod::invalid_option(&CapStops::ALL));
    }
    stops
}

/// `bots`: a record of limits by bot id.
fn bots(value: &Js, issues: &mut Issues) -> Option<Vec<(String, CapLimits)>> {
    let Js::Obj(entries) = value else {
        issues.say(zod::invalid_type("record", Some(value)));
        return None;
    };
    let before = issues.count();
    let mut bots = Vec::new();
    for key in zod::keys(entries) {
        if key == "__proto__" {
            continue;
        }
        let length = code_points(key);
        if !(1..=BOT_ID_MAX).contains(&length) {
            issues.at(key, |issues| issues.say(INVALID_KEY));
            continue;
        }
        if let Some(limits) = issues.at(key, |issues| limits(own(entries, key), issues)) {
            bots.push((key.to_owned(), limits));
        }
    }
    (issues.count() == before).then_some(bots)
}

/// `usageCapsSchema`.
fn caps(value: Option<&Js>, issues: &mut Issues) -> Option<UsageCapsConfig> {
    let Some(Js::Obj(entries)) = value else {
        issues.say(zod::invalid_type("object", value));
        return None;
    };
    let stops = own(entries, "stops").and_then(|value| issues.at("stops", |i| stops(value, i)));
    let server =
        own(entries, "server").and_then(|value| issues.at("server", |i| limits(Some(value), i)));
    let bots = own(entries, "bots").and_then(|value| issues.at("bots", |i| bots(value, i)));
    strict(entries, &CAPS_FIELDS, issues);
    Some(UsageCapsConfig {
        stops,
        server,
        bots,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_upkeep::json::parse;

    fn check(source: &str) -> Result<String, Vec<(String, String)>> {
        parse_usage_caps(&parse(source).expect("JSON"))
            .map(|caps| caps.to_js().stringify(false))
            .map_err(|issues| {
                issues
                    .into_iter()
                    .map(|issue| (issue.path.join("."), issue.message))
                    .collect()
            })
    }

    #[test]
    fn caps_are_read_as_the_original_reads_them() {
        assert_eq!(check("{}"), Ok("{}".to_owned()));
        assert_eq!(
            check(r#"{"bots":{"b":{"monthlyTokens":5},"2":{}},"server":{"dailyUsd":-0},"stops":"everything"}"#),
            Ok(r#"{"stops":"everything","server":{"dailyUsd":0},"bots":{"2":{},"b":{"monthlyTokens":5}}}"#.to_owned())
        );
        assert_eq!(
            check(r#"{"bots":{"":{},"__proto__":{"x":1},"b":{"y":1},"2":{}},"x":1,"0":2}"#),
            Err(vec![
                ("bots.".to_owned(), "Invalid key in record".to_owned()),
                ("bots.b".to_owned(), "Unrecognized key: \"y\"".to_owned()),
                (String::new(), "Unrecognized keys: \"0\", \"x\"".to_owned()),
            ])
        );
        let caps = parse_usage_caps(&parse(r#"{"bots":{"b":{"dailyUsd":1.5}}}"#).unwrap()).unwrap();
        assert_eq!(caps.bot("b").and_then(|limits| limits.daily_usd), Some(1.5));
        assert_eq!(caps.bot("c"), None);
    }
}
