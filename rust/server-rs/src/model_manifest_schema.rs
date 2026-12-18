//! `server/model-manifest/schema.ts`: the model manifest (each engine's models, their CLI floors
//! and the list prices) and its check, `parseModelManifest`, written out by hand in zod 4.6.7's
//! order (see [`crate::zod`]). The original stops at zod's first issue and says only that one, as
//! `path: message`; so does this, without checking what follows it.
//!
//! The check reads the clock: an `updatedAt` more than a day past `now_ms` is refused, so that a
//! copy dated ahead does not pin every install until the date passes. `Date.parse` of that time is
//! [`datetime_ms`], written out for the one form the check lets through.
//!
//! What JavaScript does that is kept: lengths in code points (zod's), the `i` flag over ASCII
//! letters only, a record's keys in JavaScript's order (a whole number first) with `__proto__`
//! skipped, and a strict object's unknown keys in that order, `__proto__` among them.
//!
//! Who calls it (not wired here): the bundled manifest (`server/model-manifest/bundled.ts`: strict,
//! `nowMs` = 2⁵³ / 2, and the server refuses to start when it fails), a downloaded or cached copy
//! (`server/model-manifest/manifest.ts`: not strict, `nowMs` from its clock; it also compares two
//! copies by `Date.parse(updatedAt)`), and the CI check `scripts/check-model-manifest.mjs`.
//! [`is_claude_model_id`] is read by the Claude driver's model lists and endpoints
//! (`server/drivers/claude-model-extras.ts`, `claude-endpoints.ts`, `claude-bedrock.ts`,
//! `agent-endpoint-models.ts`, `drivers/claude.ts`), [`ManifestEngine::takes_model_id`] by the
//! Cursor, Grok and Kimi drivers (`server/drivers/acp/*.ts`).

use std::collections::HashSet;

use crate::js_text::{Pattern, pattern};
use crate::memory_upkeep::json::Js;
use crate::zod::{
    INVALID_KEY, Number, code_points, invalid_option, invalid_type, keys, no_match, own, too_big,
    too_small, unknown_keys, unrecognized_keys,
};

/// `MANIFEST_ENGINES`.
pub const MANIFEST_ENGINES: [&str; 5] = ["claude", "cursor", "grok", "kimi", "antigravity"];

/// `ManifestEngine`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ManifestEngine {
    Claude,
    Cursor,
    Grok,
    Kimi,
    Antigravity,
}

pattern!(claude_id, r"^[a-z0-9][a-z0-9._:/-]*(?:\[1m\])?$", true);
pattern!(cursor_id, r"^[a-z0-9][a-z0-9._:+-]*$", true);
pattern!(plain_id, r"^[a-z0-9][a-z0-9._-]*$", true);
pattern!(kimi_id, r"^[a-z0-9][a-z0-9._:/-]*$", true);
pattern!(cli_version, r"^\d{1,6}\.\d{1,6}\.\d{1,6}$", false);
pattern!(price_key, r"^[a-z0-9][a-z0-9._:/+-]*$", false);
pattern!(day, r"^\d{4}-\d{2}-\d{2}$", false);
pattern!(https, r"^https:\/\/", false);
// zod's `z.iso.datetime({ offset: true })`.
pattern!(
    iso_datetime,
    r"^(?:(?:\d\d[2468][048]|\d\d[13579][26]|\d\d0[48]|[02468][048]00|[13579][26]00)-02-29|\d{4}-(?:(?:0[13578]|1[02])-(?:0[1-9]|[12]\d|3[01])|(?:0[469]|11)-(?:0[1-9]|[12]\d|30)|(?:02)-(?:0[1-9]|1\d|2[0-8])))T(?:(?:[01]\d|2[0-3]):[0-5]\d:[0-5]\d(?:\.\d+)?(?:Z|([+-](?:[01]\d|2[0-3]):[0-5]\d)))$",
    false
);

/// `String(CLAUDE_MODEL_ID)`: Claude Code's `[1m]` suffix selects a model's 1M-token context.
pub const CLAUDE_MODEL_ID: &str = r"/^[a-z0-9][a-z0-9._:/-]*(?:\[1m\])?$/i";
const CLI_VERSION: &str = r"/^\d{1,6}\.\d{1,6}\.\d{1,6}$/";
const DAY: &str = r"/^\d{4}-\d{2}-\d{2}$/";
const VARIANT_ID: &str = r"/^[a-z0-9][a-z0-9._-]*$/i";
const HTTPS: &str = r"/^https:\/\//";

/// `CLAUDE_MODEL_ID.test(id)`.
pub fn is_claude_model_id(id: &str) -> bool {
    claude_id().test(id)
}

impl ManifestEngine {
    /// In `MANIFEST_ENGINES` order.
    pub const ALL: [ManifestEngine; 5] = [
        ManifestEngine::Claude,
        ManifestEngine::Cursor,
        ManifestEngine::Grok,
        ManifestEngine::Kimi,
        ManifestEngine::Antigravity,
    ];

    pub fn as_str(self) -> &'static str {
        MANIFEST_ENGINES[self as usize]
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|engine| engine.as_str() == name)
    }

    fn id_pattern(self) -> &'static Pattern {
        match self {
            ManifestEngine::Claude => claude_id(),
            ManifestEngine::Cursor => cursor_id(),
            ManifestEngine::Grok | ManifestEngine::Antigravity => plain_id(),
            ManifestEngine::Kimi => kimi_id(),
        }
    }

    /// `ENGINE_MODEL_ID[engine].test(id)`: a model id reaches the engine's command line, so each
    /// engine keeps its own rule.
    pub fn takes_model_id(self, id: &str) -> bool {
        self.id_pattern().test(id)
    }

    /// `String(ENGINE_MODEL_ID[engine])`.
    pub fn model_id_rule(self) -> &'static str {
        match self {
            ManifestEngine::Claude => CLAUDE_MODEL_ID,
            ManifestEngine::Cursor => r"/^[a-z0-9][a-z0-9._:+-]*$/i",
            ManifestEngine::Grok | ManifestEngine::Antigravity => r"/^[a-z0-9][a-z0-9._-]*$/i",
            ManifestEngine::Kimi => r"/^[a-z0-9][a-z0-9._:/-]*$/i",
        }
    }
}

const MODEL_ID_MAX: f64 = 160.0;

/// `FUTURE_TOLERANCE_MS`: allows for a slow local clock.
pub const FUTURE_TOLERANCE_MS: f64 = 86_400_000.0;

// ---- the manifest as parsed -----------------------------------------------------------------------

/// A model's `status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelStatus {
    Current,
    Legacy,
}

impl ModelStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ModelStatus::Current => "current",
            ModelStatus::Legacy => "legacy",
        }
    }
}

/// One of a model's `variants`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelVariant {
    pub id: String,
    pub label: String,
}

/// `ManifestModel`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestModel {
    pub id: String,
    pub name: String,
    pub aliases: Option<Vec<String>>,
    pub status: ModelStatus,
    pub context_window: Option<u64>,
    pub min_cli_version: Option<String>,
    pub variants: Option<Vec<ModelVariant>>,
}

/// One engine's part of the manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineSection {
    pub default: String,
    pub models: Vec<ManifestModel>,
}

/// The rates of a price, per million tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PricePeriod {
    pub input_per_million: f64,
    pub cached_input_per_million: Option<f64>,
    pub output_per_million: f64,
}

/// A price change: the rates from a day on.
#[derive(Debug, Clone, PartialEq)]
pub struct PriceChange {
    pub from: String,
    pub rates: PricePeriod,
}

/// `ManifestPrice`.
#[derive(Debug, Clone, PartialEq)]
pub struct ManifestPrice {
    pub rates: PricePeriod,
    pub as_of: String,
    pub source: String,
    pub changes: Option<Vec<PriceChange>>,
}

/// `ModelManifestData` (its `version` is always 1).
#[derive(Debug, Clone, PartialEq)]
pub struct ModelManifest {
    pub updated_at: String,
    /// The engines the copy has, in [`MANIFEST_ENGINES`] order; `claude` is always there.
    pub engines: Vec<(ManifestEngine, EngineSection)>,
    /// By price key, in JavaScript's order of the keys.
    pub prices: Option<Vec<(String, ManifestPrice)>>,
}

impl ModelManifest {
    pub fn engine(&self, engine: ManifestEngine) -> Option<&EngineSection> {
        self.engines
            .iter()
            .find(|(name, _)| *name == engine)
            .map(|(_, section)| section)
    }

    /// The parsed value as the original's `manifest` holds it: schema order, unknown keys gone.
    pub fn to_js(&self) -> Js {
        let mut out = vec![
            ("version".to_owned(), Js::Num(1.0)),
            ("updatedAt".to_owned(), Js::string(&self.updated_at)),
            (
                "engines".to_owned(),
                Js::Obj(
                    self.engines
                        .iter()
                        .map(|(engine, section)| (engine.as_str().to_owned(), section.to_js()))
                        .collect(),
                ),
            ),
        ];
        if let Some(prices) = &self.prices {
            let table = prices
                .iter()
                .map(|(key, price)| (key.clone(), price.to_js()))
                .collect();
            out.push(("prices".to_owned(), Js::Obj(table)));
        }
        Js::Obj(out)
    }
}

fn strings(items: &[String]) -> Js {
    Js::Arr(items.iter().map(|item| Js::string(item)).collect())
}

impl EngineSection {
    fn to_js(&self) -> Js {
        Js::object([
            ("default", Js::string(&self.default)),
            (
                "models",
                Js::Arr(self.models.iter().map(ManifestModel::to_js).collect()),
            ),
        ])
    }
}

impl ManifestModel {
    fn to_js(&self) -> Js {
        let mut out = vec![
            ("id".to_owned(), Js::string(&self.id)),
            ("name".to_owned(), Js::string(&self.name)),
        ];
        if let Some(aliases) = &self.aliases {
            out.push(("aliases".to_owned(), strings(aliases)));
        }
        out.push(("status".to_owned(), Js::string(self.status.as_str())));
        if let Some(window) = self.context_window {
            out.push(("contextWindow".to_owned(), Js::Num(window as f64)));
        }
        if let Some(version) = &self.min_cli_version {
            out.push(("minCliVersion".to_owned(), Js::string(version)));
        }
        if let Some(variants) = &self.variants {
            let list = variants
                .iter()
                .map(|variant| {
                    Js::object([
                        ("id", Js::string(&variant.id)),
                        ("label", Js::string(&variant.label)),
                    ])
                })
                .collect();
            out.push(("variants".to_owned(), Js::Arr(list)));
        }
        Js::Obj(out)
    }
}

impl PricePeriod {
    fn push_to(&self, out: &mut Vec<(String, Js)>) {
        out.push((
            "inputPerMillion".to_owned(),
            Js::Num(self.input_per_million),
        ));
        if let Some(cached) = self.cached_input_per_million {
            out.push(("cachedInputPerMillion".to_owned(), Js::Num(cached)));
        }
        out.push((
            "outputPerMillion".to_owned(),
            Js::Num(self.output_per_million),
        ));
    }
}

impl ManifestPrice {
    fn to_js(&self) -> Js {
        let mut out = Vec::new();
        self.rates.push_to(&mut out);
        out.push(("asOf".to_owned(), Js::string(&self.as_of)));
        out.push(("source".to_owned(), Js::string(&self.source)));
        if let Some(changes) = &self.changes {
            let list = changes
                .iter()
                .map(|change| {
                    let mut entry = vec![("from".to_owned(), Js::string(&change.from))];
                    change.rates.push_to(&mut entry);
                    Js::Obj(entry)
                })
                .collect();
            out.push(("changes".to_owned(), Js::Arr(list)));
        }
        Js::Obj(out)
    }
}

// ---- the check --------------------------------------------------------------------------------------

/// The first issue: where, and what zod says.
struct Fail {
    path: Vec<String>,
    message: String,
}

type Check<T> = Result<T, Fail>;

fn fail<T>(message: impl Into<String>) -> Check<T> {
    Err(Fail {
        path: Vec::new(),
        message: message.into(),
    })
}

/// The check of the value at `key`.
fn at<T>(key: &str, check: Check<T>) -> Check<T> {
    check.map_err(|mut fail| {
        fail.path.insert(0, key.to_owned());
        fail
    })
}

/// An optional field: absent is none; present is checked.
fn optional<'a, T>(
    entries: &'a [(String, Js)],
    key: &str,
    check: impl FnOnce(&'a Js) -> Check<T>,
) -> Check<Option<T>> {
    own(entries, key)
        .map(|value| at(key, check(value)))
        .transpose()
}

/// A required field.
fn required<'a, T>(
    entries: &'a [(String, Js)],
    key: &str,
    check: impl FnOnce(Option<&'a Js>) -> Check<T>,
) -> Check<T> {
    at(key, check(own(entries, key)))
}

fn object(value: Option<&Js>) -> Check<&[(String, Js)]> {
    match value {
        Some(Js::Obj(entries)) => Ok(entries),
        other => fail(invalid_type("object", other)),
    }
}

/// A strict object's keys it does not know, as one issue; nothing when not strict.
fn known_keys(entries: &[(String, Js)], known: &[&str], strict: bool) -> Check<()> {
    if strict {
        let unknown = unknown_keys(entries, known);
        if !unknown.is_empty() {
            return fail(unrecognized_keys(&unknown));
        }
    }
    Ok(())
}

fn string(value: Option<&Js>) -> Check<&str> {
    match value {
        Some(Js::Str(text)) => Ok(text),
        other => fail(invalid_type("string", other)),
    }
}

/// `z.array(item)` with its `min` and `max`: the items first, then the length.
fn array<'a, T>(
    value: Option<&'a Js>,
    min: Option<usize>,
    max: usize,
    item: impl Fn(&'a Js) -> Check<T>,
) -> Check<Vec<T>> {
    let Some(Js::Arr(items)) = value else {
        return fail(invalid_type("array", value));
    };
    let out = items
        .iter()
        .enumerate()
        .map(|(index, value)| at(&index.to_string(), item(value)))
        .collect::<Check<Vec<T>>>()?;
    if let Some(min) = min
        && items.len() < min
    {
        return fail(too_small("array", min as f64, true));
    }
    if items.len() > max {
        return fail(too_big("array", max as f64, true));
    }
    Ok(out)
}

fn number(rule: Number, value: Option<&Js>) -> Check<f64> {
    match rule.issues(value).into_iter().next() {
        Some(message) => fail(message),
        None => Ok(value.and_then(Js::as_f64).unwrap_or_default()),
    }
}

/// `z.string().regex(pattern)`.
fn matching(value: Option<&Js>, pattern: &Pattern, rule: &str) -> Check<String> {
    let text = string(value)?;
    if !pattern.test(text) {
        return fail(no_match(rule));
    }
    Ok(text.to_owned())
}

/// `CONTROL.test(value)`: `/[\u0000-\u001f\u007f]/u`.
fn has_control(text: &str) -> bool {
    text.chars().any(|c| c <= '\u{1f}' || c == '\u{7f}')
}

/// `label(max)`.
fn label(value: Option<&Js>, max: f64) -> Check<String> {
    let text = string(value)?;
    let length = code_points(text) as f64;
    if length < 1.0 {
        return fail(too_small("string", 1.0, true));
    }
    if length > max {
        return fail(too_big("string", max, true));
    }
    if has_control(text) {
        return fail("control characters");
    }
    Ok(text.to_owned())
}

/// `modelId(engine)`.
fn model_id(engine: ManifestEngine, value: Option<&Js>) -> Check<String> {
    let text = string(value)?;
    if code_points(text) as f64 > MODEL_ID_MAX {
        return fail(too_big("string", MODEL_ID_MAX, true));
    }
    if !engine.takes_model_id(text) {
        return fail(no_match(engine.model_id_rule()));
    }
    if text == "default" {
        return fail("reserved id");
    }
    Ok(text.to_owned())
}

const RATE: Number = Number {
    int: false,
    min: Some((0.0, true)),
    max: Some((100_000.0, true)),
};

const CONTEXT_WINDOW: Number = Number {
    int: true,
    min: Some((0.0, false)),
    max: Some((100_000_000.0, true)),
};

const MODEL_KEYS: [&str; 7] = [
    "id",
    "name",
    "aliases",
    "status",
    "contextWindow",
    "minCliVersion",
    "variants",
];

fn variant(value: &Js, strict: bool) -> Check<ModelVariant> {
    let entries = object(Some(value))?;
    let id = required(entries, "id", |value| {
        let text = string(value)?;
        let length = code_points(text) as f64;
        if length < 1.0 {
            return fail(too_small("string", 1.0, true));
        }
        if length > 40.0 {
            return fail(too_big("string", 40.0, true));
        }
        if !plain_id().test(text) {
            return fail(no_match(VARIANT_ID));
        }
        Ok(text.to_owned())
    })?;
    let label = required(entries, "label", |value| label(value, 40.0))?;
    known_keys(entries, &["id", "label"], strict)?;
    Ok(ModelVariant { id, label })
}

fn model(engine: ManifestEngine, value: &Js, strict: bool) -> Check<ManifestModel> {
    let entries = object(Some(value))?;
    let id = required(entries, "id", |value| model_id(engine, value))?;
    let name = required(entries, "name", |value| label(value, 120.0))?;
    let aliases = optional(entries, "aliases", |value| {
        array(Some(value), None, 20, |item| model_id(engine, Some(item)))
    })?;
    let status = required(entries, "status", |value| match value {
        Some(Js::Str(text)) if text == "current" => Ok(ModelStatus::Current),
        Some(Js::Str(text)) if text == "legacy" => Ok(ModelStatus::Legacy),
        _ => fail(invalid_option(&["current", "legacy"])),
    })?;
    let context_window = optional(entries, "contextWindow", |value| {
        number(CONTEXT_WINDOW, Some(value)).map(|n| n as u64)
    })?;
    let min_cli_version = optional(entries, "minCliVersion", |value| {
        matching(Some(value), cli_version(), CLI_VERSION)
    })?;
    let variants = optional(entries, "variants", |value| {
        array(Some(value), None, 20, |item| variant(item, strict))
    })?;
    known_keys(entries, &MODEL_KEYS, strict)?;
    Ok(ManifestModel {
        id,
        name,
        aliases,
        status,
        context_window,
        min_cli_version,
        variants,
    })
}

/// `engineSchema(engine)`, with its own check: no name twice, and a default that is current.
fn engine_section(
    engine: ManifestEngine,
    value: Option<&Js>,
    strict: bool,
) -> Check<EngineSection> {
    let entries = object(value)?;
    let default = required(entries, "default", |value| model_id(engine, value))?;
    let models = required(entries, "models", |value| {
        array(value, Some(1), 200, |item| model(engine, item, strict))
    })?;
    known_keys(entries, &["default", "models"], strict)?;
    let mut names = HashSet::new();
    for entry in &models {
        let aliases = entry.aliases.iter().flatten();
        for name in std::iter::once(&entry.id).chain(aliases) {
            if !names.insert(name) {
                return fail(format!("{}: {name} is listed twice", engine.as_str()));
            }
        }
    }
    let chosen = models.iter().find(|entry| entry.id == default);
    if chosen.map(|entry| entry.status) != Some(ModelStatus::Current) {
        return fail(format!(
            "{}: the default must be a current model",
            engine.as_str()
        ));
    }
    Ok(EngineSection { default, models })
}

fn rates(entries: &[(String, Js)]) -> Check<PricePeriod> {
    let input_per_million = required(entries, "inputPerMillion", |value| number(RATE, value))?;
    let cached_input_per_million = optional(entries, "cachedInputPerMillion", |value| {
        number(RATE, Some(value))
    })?;
    let output_per_million = required(entries, "outputPerMillion", |value| number(RATE, value))?;
    Ok(PricePeriod {
        input_per_million,
        cached_input_per_million,
        output_per_million,
    })
}

const RATE_KEYS: [&str; 3] = [
    "inputPerMillion",
    "cachedInputPerMillion",
    "outputPerMillion",
];

fn price_change(value: &Js, strict: bool) -> Check<PriceChange> {
    let entries = object(Some(value))?;
    let from = required(entries, "from", |value| matching(value, day(), DAY))?;
    let rates = rates(entries)?;
    let mut known = vec!["from"];
    known.extend(RATE_KEYS);
    known_keys(entries, &known, strict)?;
    Ok(PriceChange { from, rates })
}

/// `priceEntry`, with its own check: changes in date order.
fn price_entry(value: &Js, strict: bool) -> Check<ManifestPrice> {
    let entries = object(Some(value))?;
    let rates = rates(entries)?;
    let as_of = required(entries, "asOf", |value| matching(value, day(), DAY))?;
    let source = required(entries, "source", |value| {
        let text = string(value)?;
        if code_points(text) > 300 {
            return fail(too_big("string", 300.0, true));
        }
        if !https().test(text) {
            return fail(no_match(HTTPS));
        }
        Ok(text.to_owned())
    })?;
    let changes = optional(entries, "changes", |value| {
        array(Some(value), None, 40, |item| price_change(item, strict))
    })?;
    let mut known = RATE_KEYS.to_vec();
    known.extend(["asOf", "source", "changes"]);
    known_keys(entries, &known, strict)?;
    if let Some(changes) = &changes
        && changes.windows(2).any(|pair| pair[0].from >= pair[1].from)
    {
        return fail("price changes must be in date order");
    }
    Ok(ManifestPrice {
        rates,
        as_of,
        source,
        changes,
    })
}

/// `z.record(z.string().max(160).regex(PRICE_KEY), priceEntry)`.
fn prices(value: &Js, strict: bool) -> Check<Vec<(String, ManifestPrice)>> {
    let Js::Obj(entries) = value else {
        return fail(invalid_type("record", Some(value)));
    };
    let mut out = Vec::new();
    for key in keys(entries) {
        if key == "__proto__" {
            continue;
        }
        if code_points(key) as f64 > MODEL_ID_MAX || !price_key().test(key) {
            return at(key, fail(INVALID_KEY));
        }
        let entry = own(entries, key).unwrap_or(&Js::Undefined);
        out.push((key.to_owned(), at(key, price_entry(entry, strict))?));
    }
    Ok(out)
}

/// `Date.parse(text)` of a time zod's ISO datetime check (with an offset) lets through: none for
/// any other text. A fraction of a second past the millisecond is cut, as V8 does.
pub fn datetime_ms(text: &str) -> Option<f64> {
    if !iso_datetime().test(text) {
        return None;
    }
    let bytes = text.as_bytes();
    let digits = |range: std::ops::Range<usize>| {
        bytes[range]
            .iter()
            .fold(0i64, |n, digit| n * 10 + i64::from(digit - b'0'))
    };
    let (year, month, date) = (digits(0..4), digits(5..7), digits(8..10));
    let (hours, minutes, seconds) = (digits(11..13), digits(14..16), digits(17..19));
    let mut at = 19;
    let mut millis = 0;
    if bytes[at] == b'.' {
        at += 1;
        let start = at;
        while bytes[at].is_ascii_digit() {
            at += 1;
        }
        let mut scale = 100;
        for digit in &bytes[start..at.min(start + 3)] {
            millis += i64::from(digit - b'0') * scale;
            scale /= 10;
        }
    }
    let offset_minutes = match bytes[at] {
        b'Z' => 0,
        sign => {
            let minutes = digits(at + 1..at + 3) * 60 + digits(at + 4..at + 6);
            if sign == b'-' { -minutes } else { minutes }
        }
    };
    // Days since 1970-01-01 (Howard Hinnant's days_from_civil).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + date - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let ms = days * 86_400_000
        + ((hours * 60 + minutes - offset_minutes) * 60 + seconds) * 1000
        + millis;
    Some(ms as f64)
}

fn manifest(value: &Js, strict: bool, now_ms: f64) -> Check<ModelManifest> {
    let entries = object(Some(value))?;
    required(entries, "version", |value| match value {
        Some(Js::Num(n)) if *n == 1.0 => Ok(()),
        _ => fail("Invalid input: expected 1"),
    })?;
    let updated_at = required(entries, "updatedAt", |value| {
        let text = string(value)?;
        let Some(ms) = datetime_ms(text) else {
            return fail("Invalid ISO datetime");
        };
        // `Date.parse(updatedAt) <= now + FUTURE_TOLERANCE_MS`: a clock that is not a number
        // refuses every copy.
        let fits = ms <= now_ms + FUTURE_TOLERANCE_MS;
        if !fits {
            return fail("updatedAt is in the future");
        }
        Ok(text.to_owned())
    })?;
    let engines = required(entries, "engines", |value| {
        let entries = object(value)?;
        let mut found = Vec::new();
        for engine in ManifestEngine::ALL {
            let section = own(entries, engine.as_str());
            if section.is_none() && engine != ManifestEngine::Claude {
                continue;
            }
            let checked = at(engine.as_str(), engine_section(engine, section, strict))?;
            found.push((engine, checked));
        }
        known_keys(entries, &MANIFEST_ENGINES, strict)?;
        Ok(found)
    })?;
    let prices = optional(entries, "prices", |value| prices(value, strict))?;
    known_keys(
        entries,
        &["version", "updatedAt", "engines", "prices"],
        strict,
    )?;
    Ok(ModelManifest {
        updated_at,
        engines,
        prices,
    })
}

/// `parseModelManifest(value, { strict, nowMs })`: the manifest, or the first issue as
/// `path: message` (`manifest: message` at the top). `strict` refuses unknown keys (the bundled file
/// and CI); otherwise they are left out, so that a new field never freezes an older install.
/// `now_ms` is the original's `nowMs ?? Date.now()`.
pub fn parse_model_manifest(
    value: &Js,
    strict: bool,
    now_ms: f64,
) -> Result<ModelManifest, String> {
    manifest(value, strict, now_ms).map_err(|fail| {
        let path = fail.path.join(".");
        let path = if path.is_empty() { "manifest" } else { &path };
        format!("{path}: {}", fail.message)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_upkeep::json::parse;

    #[test]
    fn a_manifest_says_its_first_problem() {
        let base = r#"{"version":1,"updatedAt":"2026-11-17T12:30:00Z","engines":{"claude":{"default":"a","models":[{"id":"a","name":"A","status":"current","extra":1}]}}}"#;
        let now = 1_796_256_000_000.0;
        let value = parse(base).unwrap();
        let parsed = parse_model_manifest(&value, false, now).unwrap();
        assert_eq!(
            parsed.to_js().stringify(false),
            r#"{"version":1,"updatedAt":"2026-11-17T12:30:00Z","engines":{"claude":{"default":"a","models":[{"id":"a","name":"A","status":"current"}]}}}"#
        );
        assert_eq!(
            parse_model_manifest(&value, true, now).unwrap_err(),
            r#"engines.claude.models.0: Unrecognized key: "extra""#
        );
        assert_eq!(
            parse_model_manifest(&value, false, 1_700_000_000_000.0).unwrap_err(),
            "updatedAt: updatedAt is in the future"
        );
        assert_eq!(
            datetime_ms("0000-02-29T23:59:59.999-23:59"),
            Some(-62_161_948_860_001.0)
        );
        assert_eq!(
            datetime_ms("2026-01-01T00:00:00.123456789+05:30"),
            Some(1_767_205_800_123.0)
        );
        assert!(is_claude_model_id("claude-opus-5-5[1m]"));
        assert!(!ManifestEngine::Grok.takes_model_id("x/y"));
    }
}
