//! Where the person's other bots live (`server/places-elsewhere.ts`, feature F35): what the
//! person's app said of their other places, kept in `places-elsewhere.json`, read back as it was
//! said, and the line a bot is told when the person's words @mention one of those bots.
//!
//! Kept as the original keeps it: `{"v":1,"self":{..},"places":[..],"at":<ms>}`, compact, mode
//! 600, written whole. The file is read once and its reading is kept until the next write, as the
//! original keeps it (`kept`): a file changed by hand meanwhile is not read again.
//!
//! Not ported:
//! - Half of a surrogate pair (a lone `\uD800`..`\uDFFF` escape) in the kept file: the original
//!   answers it as it is, a Rust string cannot hold it. `GET /api/places/elsewhere` answers `501`
//!   for such a file; a turn's mention line reads it as U+FFFD. (A body that would save one is
//!   refused at the route, so this port never writes one.)
//! - `explain` (asked by `coordinate_bots`, not ported) and `missed` (the lines a room's send
//!   leaves, rooms are not ported).

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::js::{Obj, trim};
use crate::js_text::{is_space, json_parse, number_value};

/// `FILE`.
pub const FILE: &str = "places-elsewhere.json";

/// `kind`: what a place is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Computer,
    Server,
    Cloud,
    Team,
}

impl Kind {
    fn parse(value: Option<&Value>) -> Option<Self> {
        match value?.as_str()? {
            "computer" => Some(Self::Computer),
            "server" => Some(Self::Server),
            "cloud" => Some(Self::Cloud),
            "team" => Some(Self::Team),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Computer => "computer",
            Self::Server => "server",
            Self::Cloud => "cloud",
            Self::Team => "team",
        }
    }
}

/// `self`: this place, as the person's app names it.
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    pub name: String,
    pub kind: Kind,
}

/// One of `places`: another place of the person's, and its bots' names.
#[derive(Debug, Clone, PartialEq)]
pub struct Other {
    pub name: String,
    pub kind: Kind,
    pub bots: Vec<String>,
}

/// What the app said (`elsewhereSchema`), with `at` once it is kept (`storedSchema`).
#[derive(Debug, Clone, PartialEq)]
pub struct Elsewhere {
    pub here: Place,
    pub places: Vec<Other>,
    pub at: Option<f64>,
}

impl Elsewhere {
    /// The value as the original's parse gives it: keys in the schema's order, names trimmed.
    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("v".into(), json!(1));
        out.insert(
            "self".into(),
            json!({ "name": self.here.name, "kind": self.here.kind.as_str() }),
        );
        out.insert(
            "places".into(),
            Value::Array(
                self.places
                    .iter()
                    .map(|place| {
                        json!({ "name": place.name, "kind": place.kind.as_str(), "bots": place.bots })
                    })
                    .collect(),
            ),
        );
        if let Some(at) = self.at {
            out.insert("at".into(), number_value(at));
        }
        Value::Object(out)
    }
}

/// A strict object (`.strict()`): an object with no key the schema does not know.
fn strict<'a>(value: &'a Value, known: &[&str]) -> Option<&'a Map<String, Value>> {
    let object = value.as_object()?;
    object
        .keys()
        .all(|key| known.contains(&key.as_str()))
        .then_some(object)
}

/// `z.string().trim().min(1).max(80)`: the trimmed text, 1 to 80 code points.
fn name(value: Option<&Value>) -> Option<String> {
    let trimmed = trim(value?.as_str()?);
    (1..=80)
        .contains(&trimmed.chars().count())
        .then(|| trimmed.to_owned())
}

fn place(value: Option<&Value>) -> Option<Place> {
    let object = strict(value?, &["name", "kind"])?;
    Some(Place {
        name: name(object.get("name"))?,
        kind: Kind::parse(object.get("kind"))?,
    })
}

fn other(value: &Value) -> Option<Other> {
    let object = strict(value, &["name", "kind", "bots"])?;
    let bots = object.get("bots")?.as_array()?;
    if bots.len() > 500 {
        return None;
    }
    Some(Other {
        name: name(object.get("name"))?,
        kind: Kind::parse(object.get("kind"))?,
        bots: bots
            .iter()
            .map(|bot| name(Some(bot)))
            .collect::<Option<_>>()?,
    })
}

fn parse(value: &Value, stored: bool) -> Option<Elsewhere> {
    let known: &[&str] = if stored {
        &["v", "self", "places", "at"]
    } else {
        &["v", "self", "places"]
    };
    let object = strict(value, known)?;
    // `z.literal(1)`.
    if object.get("v")?.as_f64()? != 1.0 {
        return None;
    }
    let here = place(object.get("self"))?;
    let places = object.get("places")?.as_array()?;
    if places.len() > 20 {
        return None;
    }
    let places = places.iter().map(other).collect::<Option<Vec<_>>>()?;
    let at = if stored {
        // `z.number().int().nonnegative()`: a whole number from 0 to 2^53 - 1.
        let at = object.get("at")?.as_f64()?;
        if !at.is_finite()
            || at.fract() != 0.0
            || at.abs() > crate::zod::MAX_SAFE_INTEGER
            || at < 0.0
        {
            return None;
        }
        Some(at)
    } else {
        None
    };
    Some(Elsewhere { here, places, at })
}

/// `elsewhereSchema.safeParse(body)`: what a `PUT` may say.
pub fn parse_input(body: &Value) -> Option<Elsewhere> {
    parse(body, false)
}

/// `storedSchema.safeParse(JSON.parse(file))`.
pub fn parse_stored(value: &Value) -> Option<Elsewhere> {
    parse(value, true)
}

/// Whether JSON text holds half of a surrogate pair as a `\u` escape: `JSON.parse` keeps it, and
/// a Rust string cannot.
pub fn lone_surrogate_escape(text: &str) -> bool {
    let bytes = text.as_bytes();
    let unit = |at: usize| -> Option<u16> {
        if bytes.get(at) != Some(&b'\\') || bytes.get(at + 1) != Some(&b'u') {
            return None;
        }
        let hex = std::str::from_utf8(bytes.get(at + 2..at + 6)?).ok()?;
        u16::from_str_radix(hex, 16).ok()
    };
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'\\' {
            at += 1;
            continue;
        }
        let Some(first) = unit(at) else {
            // Any other escape is two characters.
            at += 2;
            continue;
        };
        match first {
            0xD800..=0xDBFF => {
                if unit(at + 6).is_some_and(|second| (0xDC00..=0xDFFF).contains(&second)) {
                    at += 12;
                } else {
                    return true;
                }
            }
            0xDC00..=0xDFFF => return true,
            _ => at += 6,
        }
    }
    false
}

/// The file as it was read: nothing usable, what it says, or a text this port cannot hold.
#[derive(Debug, Clone, PartialEq)]
pub enum Kept {
    None,
    Said(Elsewhere),
    /// It says something, with half of a surrogate pair in it (read here as U+FFFD).
    Unheld(Elsewhere),
}

impl Kept {
    fn said(&self) -> Option<&Elsewhere> {
        match self {
            Self::None => None,
            Self::Said(said) | Self::Unheld(said) => Some(said),
        }
    }
}

/// `createPlacesElsewhere({ dataDir })`.
#[derive(Debug)]
pub struct PlacesElsewhere {
    file: PathBuf,
    kept: Option<Kept>,
}

impl PlacesElsewhere {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            file: data_dir.join(FILE),
            kept: None,
        }
    }

    /// `read()`: the file once, then what it said.
    pub fn read(&mut self) -> &Kept {
        let file = &self.file;
        self.kept.get_or_insert_with(|| {
            let Ok(bytes) = std::fs::read(file) else {
                return Kept::None;
            };
            let text = String::from_utf8_lossy(&bytes);
            match json_parse(&text).as_ref().and_then(parse_stored) {
                Some(said) if lone_surrogate_escape(&text) => Kept::Unheld(said),
                Some(said) => Kept::Said(said),
                None => Kept::None,
            }
        })
    }

    /// `write(input)`: `{ ...input, at: now() }`, kept and saved.
    pub fn write(&mut self, input: &Elsewhere, now: f64) -> Result<(), String> {
        let next = Elsewhere {
            at: Some(now),
            ..input.clone()
        };
        crate::store::write_atomic(&self.file, &crate::js::stringify_raw(&next.to_json()))?;
        self.kept = Some(Kept::Said(next));
        Ok(())
    }

    /// `mentioned(text, here)`: for each bot of the person's other places that `text` @mentions
    /// (none named like a bot `here`), where it lives, as the bot answering is told it.
    pub fn mentioned(&mut self, text: &str, here: &[Obj]) -> String {
        self.read()
            .said()
            .map_or_else(String::new, |known| mentioned_in(known, text, here))
    }
}

/// `mentioned(text, here)` of what the app said.
pub fn mentioned_in(known: &Elsewhere, text: &str, here: &[Obj]) -> String {
    mentions_of(known, text, here)
        .into_iter()
        .map(|(bot, place)| {
            format!(
                " The user named @{bot}, a bot of theirs that is not here: {}",
                lives_elsewhere(&bot, place, &known.here)
            )
        })
        .collect()
}

/// `fold(value)`: a name as names are compared, without a leading `@`, with dashes, underscores
/// and white space as one space, trimmed and in lower case.
fn fold(value: &str) -> String {
    let value = value.strip_prefix('@').unwrap_or(value);
    let mut out = String::with_capacity(value.len());
    let mut dashes = false;
    for c in value.chars() {
        if c == '-' || c == '_' {
            if !dashes {
                out.push(' ');
            }
            dashes = true;
        } else {
            dashes = false;
            out.push(c);
        }
    }
    let mut spaced = String::with_capacity(out.len());
    let mut space = false;
    for c in out.chars() {
        if is_space(c) {
            if !space {
                spaced.push(' ');
            }
            space = true;
        } else {
            space = false;
            spaced.push(c);
        }
    }
    trim(&spaced).to_lowercase()
}

/// `mentionsOf(known, text, here)`.
fn mentions_of<'a>(known: &'a Elsewhere, text: &str, here: &[Obj]) -> Vec<(String, &'a Other)> {
    if !text.contains('@') {
        return Vec::new();
    }
    let local: std::collections::HashSet<String> = here
        .iter()
        .map(|bot| fold(crate::js::get_str(bot, "name").unwrap_or("")))
        .collect();
    let mut names: Vec<(Obj, &Other)> = Vec::new();
    for place in &known.places {
        for bot in &place.bots {
            if local.contains(&fold(bot)) {
                continue;
            }
            let mut named = Obj::new();
            named.insert("name".into(), Value::String(bot.clone()));
            names.push((named, place));
        }
    }
    let peers: Vec<&Obj> = names.iter().map(|(named, _)| named).collect();
    crate::roster::mentioned_bots(text, &peers)
        .into_iter()
        .filter_map(|hit| {
            names
                .iter()
                .find(|(named, _)| std::ptr::eq(named, hit))
                .map(|(named, place)| {
                    (
                        crate::js::get_str(named, "name").unwrap_or("").to_owned(),
                        *place,
                    )
                })
        })
        .collect()
}

/// `moveToTeam(place, self, "bot")`.
fn move_to_team(place: &Other, here: &Place) -> String {
    let name = &place.name;
    let move_it = if here.kind == Kind::Cloud {
        format!(
            "or move this bot to {name}: in the app, open the bot's menu in the sidebar and choose \"Move to {name}\""
        )
    } else {
        format!("or, from My Cloud, move a bot to {name}")
    };
    format!("Tell the person they can ask it in {name}, {move_it}.")
}

/// `bringTogether(place, self, "bot")` for a place that is not a team.
fn bring_together(place: &Other, here: &Place) -> String {
    let home: Option<(&str, Kind)> = if place.kind == Kind::Computer {
        Some((&here.name, here.kind))
    } else if here.kind == Kind::Computer {
        Some((&place.name, place.kind))
    } else {
        None
    };
    let Some((home, kind)) = home.filter(|(_, kind)| *kind != Kind::Computer) else {
        return "To bring their bots together by hand, export a backup in Settings → Import & export on one place and import it on the other.".to_owned();
    };
    let how = if kind == Kind::Cloud {
        "in the app, choose \"Bring them together\", or turn off \"Keep this computer's bots on this computer\" in Settings → Import & export → Move to My Cloud".to_owned()
    } else {
        format!(
            "in the app, right-click {home}'s icon on the left of the app and choose \"Make {home} my home\""
        )
    };
    format!("Offer to bring their bots together on {home}: {how}.")
}

/// `livesElsewhere(bot, place, self)`: what a bot is told when `bot` lives in another of the
/// person's places.
pub fn lives_elsewhere(bot: &str, place: &Other, here: &Place) -> String {
    let name = &place.name;
    if place.kind == Kind::Team {
        return format!(
            "{bot} lives in {name}, the person's team, not here. Bots work together only within one place, so it can't be reached from here. {}",
            move_to_team(place, here)
        );
    }
    let at = if place.kind == Kind::Computer {
        format!("on {name}, the person's computer")
    } else {
        format!("on {name}")
    };
    format!(
        "{bot} lives {at}, not here. Bots work together only within one place, so it can't be reached from here. Tell the person plainly. {}",
        bring_together(place, here)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lone_surrogate_escapes_are_found() {
        assert!(!lone_surrogate_escape(r#"{"a":"😀"}"#));
        assert!(lone_surrogate_escape(r#"{"a":"\ud83d"}"#));
        assert!(lone_surrogate_escape(r#"{"a":"\ude00x"}"#));
        assert!(lone_surrogate_escape(r#"{"a":"\ud83dA"}"#));
        assert!(!lone_surrogate_escape(r#"{"a":"\\ud83d"}"#));
        assert!(!lone_surrogate_escape(r#"{"a":"\"A"}"#));
        assert!(lone_surrogate_escape(r#"{"a":"\\\ud83d"}"#));
    }

    #[test]
    fn fold_reads_names_as_the_original_compares_them() {
        assert_eq!(fold("@Ada_-Lovelace  Bot"), "ada lovelace bot");
        assert_eq!(fold("  @x"), "@x");
        assert_eq!(fold("a\u{3000}\u{feff}b"), "a b");
    }
}
