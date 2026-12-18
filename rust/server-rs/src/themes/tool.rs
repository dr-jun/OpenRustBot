//! `app_settings`' theme actions (`server/themes/tool.ts`): read the person's themes with the
//! guide, save and wear one, copy a file from the bot's own folders into a theme, and list or go
//! back on their look changes. A theme is the person's who started the turn, so it reaches their
//! windows and no one else's.
//!
//! The original's `createThemeTool(deps)` closes over the store and three functions of the server
//! (`person`, `changed`, `sources`). Here the store is held and each of those is given where it is
//! used: whose turn it is by the caller (`person`), `changed` to [`ThemeEntry::write`], the
//! folders to [`ThemeTool::add_asset`]. The original's `person: deps.person` is that function
//! handed back unchanged, so there is nothing of it to port.

use std::io::Read;
use std::path::PathBuf;

use serde_json::{Value, json};

use super::history::{ChangeKind, LookChange};
use super::schema::{
    ASSET_BYTES, Issue, SKINS, ThemeFile, is_theme_id, parse_theme_file, slug_for,
    string_to_number, theme_css_problem, theme_guide,
};
use super::store::{LookWrite, ThemeStore, Wear as Worn};
use crate::js::{stringify_raw, trim};
use crate::memory_upkeep::json::Js;
use crate::message_file::{MessageFileError, OpenedMessageFile};

/// `Reply`: what a theme action answers the bot: `{ text }` with `200`, or `{ error }`.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: Value,
}

fn reply(status: u16, text: String) -> Reply {
    Reply {
        status,
        body: json!({ "text": text }),
    }
}

fn refuse(status: u16, error: &str) -> Reply {
    Reply {
        status,
        body: json!({ "error": error }),
    }
}

/// `Wear`: what a change writes. Which theme the person wears, a theme's file to save first, and
/// the skin underneath; or, for going back and for Undo on the card, the look history entry to
/// return to the look right after.
#[derive(Debug, Clone, PartialEq)]
pub enum Wear {
    Look {
        id: Option<String>,
        save: Option<Box<(String, ThemeFile)>>,
        skin: Option<String>,
    },
    /// A JavaScript number: the original subtracts one from a change's number to make it.
    UndoTo(f64),
}

impl Wear {
    /// The value as the card keeps it (`JSON.stringify`).
    pub fn to_js(&self) -> Js {
        match self {
            Wear::UndoTo(seq) => Js::Obj(vec![("undoTo".to_owned(), Js::Num(*seq))]),
            Wear::Look { id, save, skin } => {
                let mut entries =
                    vec![("id".to_owned(), id.as_deref().map_or(Js::Null, Js::string))];
                if let Some((save_id, file)) = save.as_deref() {
                    entries.push((
                        "save".to_owned(),
                        Js::Obj(vec![
                            ("id".to_owned(), Js::string(save_id)),
                            ("file".to_owned(), file.to_js()),
                        ]),
                    ));
                }
                if let Some(skin) = skin {
                    entries.push(("skin".to_owned(), Js::string(skin)));
                }
                Js::Obj(entries)
            }
        }
    }

    /// A value a card kept, read back. The original takes any value as it is; this takes what
    /// [`Wear::to_js`] writes (a theme file must fit, a skin must be one) and nothing else.
    pub fn from_js(value: &Js) -> Option<Wear> {
        if let Some(seq) = value.get("undoTo") {
            return seq.as_f64().map(Wear::UndoTo);
        }
        let id = match value.get("id")? {
            Js::Null => None,
            Js::Str(id) => Some(id.clone()),
            _ => return None,
        };
        let save = match value.get("save") {
            None => None,
            Some(save) => Some(Box::new((
                save.get("id")?.as_str()?.to_owned(),
                parse_theme_file(save.get("file")?).ok()?,
            ))),
        };
        let skin = match value.get("skin") {
            None => None,
            Some(Js::Str(skin)) if SKINS.contains(&skin.as_str()) => Some(skin.clone()),
            Some(_) => return None,
        };
        Some(Wear::Look { id, save, skin })
    }
}

/// What `set_theme` or `undo_theme` asks for: the change to make and the line its card shows.
#[derive(Debug, Clone, PartialEq)]
pub struct Asked {
    pub wear: Wear,
    pub change: String,
}

/// `said(change)`: a look change in a few words, as the bot reads it in `theme_history` and on a
/// card. A name or a count the file left out reads `undefined`, as it does in the original.
fn said(change: &LookChange) -> String {
    let name = change.name.as_deref().unwrap_or("undefined");
    match change.kind {
        ChangeKind::Made => format!("made {name}"),
        ChangeKind::Edited => format!("edited {name}"),
        ChangeKind::Deleted => format!("deleted {name} while wearing it"),
        ChangeKind::Wore => format!("wore {name}"),
        ChangeKind::Skin => format!("wore the built-in {name} skin"),
        ChangeKind::Default => "back to default".to_owned(),
        ChangeKind::Undid => match change.count {
            Some(1) => "went back 1 change".to_owned(),
            Some(count) => format!("went back {count} changes"),
            None => "went back undefined changes".to_owned(),
        },
    }
}

/// `entry(person)`: the person's current theme as a setting (`WritableEntry` of
/// `server/app-settings/registry.ts`), so the applied card and its Undo work as every other
/// setting's do. Its `value` is `z.unknown()` in the original: anything.
pub struct ThemeEntry<'a> {
    store: &'a ThemeStore,
    person: String,
}

impl ThemeEntry<'_> {
    pub const ID: &'static str = "appearance.theme";
    pub const LABEL: &'static str = "Theme";
    pub const HELP: &'static str = "A custom look for the app.";
    pub const WHERE: &'static str = "theme";
    pub const SYNONYMS: [&'static str; 0] = [];
    pub const TIER: &'static str = "safe";
    pub const ALLOWED: &'static str = "a theme";

    /// `read()`: the worn theme's name, or nothing.
    pub fn read(&self) -> String {
        match self.store.active(&self.person) {
            Some(id) => self
                .store
                .read(&self.person, &id)
                .map_or(id, |file| file.name),
            None => String::new(),
        }
    }

    /// `current()`: the newest look change's number, which Undo returns to.
    pub fn current(&self) -> Wear {
        Wear::UndoTo(
            self.store
                .history(&self.person)
                .first()
                .map_or(0.0, |newest| newest.seq as f64),
        )
    }

    /// `write(value)`: makes the change; a refusal's words, or none when it was made and
    /// `changed(person, skin)` was told. `now_ms` is the time of the look change.
    pub fn write(
        &self,
        wear: &Wear,
        now_ms: i64,
        changed: &mut dyn FnMut(&str, Option<&str>),
    ) -> std::io::Result<Option<String>> {
        let done = match wear {
            Wear::UndoTo(seq) => self.store.restore(&self.person, *seq, now_ms)?,
            Wear::Look { id, save, skin } => self.store.change(
                &self.person,
                &LookWrite {
                    saves: save.iter().map(|save| (**save).clone()).collect(),
                    wear: id.clone().map_or(Worn::Off, Worn::Id),
                    skin: skin.clone(),
                    change: None,
                    keep: Vec::new(),
                },
                now_ms,
            )?,
        };
        Ok(match done {
            Err(refusal) => Some(refusal.refusal),
            Ok(skin) => {
                changed(&self.person, skin.as_deref());
                None
            }
        })
    }
}

/// `openMessageFile` as the tool calls it: a path, the folders it may be in, the most bytes.
pub type Open<'a> =
    &'a dyn Fn(&str, &[PathBuf], u64) -> Result<OpenedMessageFile, MessageFileError>;

/// `createThemeTool(deps)` (`server/index.ts:12249`).
pub struct ThemeTool<'a> {
    store: &'a ThemeStore,
}

/// `whole(value)` of `undo`: a number as it is, a string of ASCII digits (white space around it
/// allowed) as that number, anything else not a number.
fn whole(value: &Js) -> f64 {
    match value {
        Js::Num(n) => *n,
        Js::Str(text)
            if !trim(text).is_empty() && trim(text).bytes().all(|b| b.is_ascii_digit()) =>
        {
            string_to_number(text)
        }
        _ => f64::NAN,
    }
}

/// Node's `path.dirname` on a POSIX host.
fn dirname(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return if path.starts_with('/') { "/" } else { "." }.to_owned();
    }
    match trimmed.rfind('/') {
        None => ".".to_owned(),
        Some(at) => {
            let parent = trimmed[..at].trim_end_matches('/');
            if parent.is_empty() { "/" } else { parent }.to_owned()
        }
    }
}

/// Node's `path.extname` of a file's own name: from its last dot, unless that is its first
/// character.
fn extname(name: &str) -> &str {
    match name.rfind('.') {
        Some(dot) if dot > 0 && name != ".." => &name[dot..],
        _ => "",
    }
}

impl<'a> ThemeTool<'a> {
    pub fn new(store: &'a ThemeStore) -> Self {
        Self { store }
    }

    /// `entry(person)`. `server/app-settings/host.ts:186`.
    pub fn entry(&self, person: &str) -> ThemeEntry<'a> {
        ThemeEntry {
            store: self.store,
            person: person.to_owned(),
        }
    }

    /// `overview(person, id)`: the worn theme, the built-in skins, the saved themes, the theme
    /// asked for by `id` when it is one, and the guide; as one JSON text.
    /// `server/app-settings/host.ts:180`.
    pub fn overview(&self, person: &str, id: Option<&Js>) -> Reply {
        let list = self.store.list(person);
        let asked = id
            .and_then(Js::as_str)
            .filter(|id| is_theme_id(id))
            .and_then(|id| Some((id, self.store.read(person, id)?)));
        let mut text = vec![(
            "current".to_owned(),
            match &list.active {
                Some(active) => Js::Obj(vec![
                    ("id".to_owned(), Js::string(active)),
                    (
                        "theme".to_owned(),
                        self.store
                            .read(person, active)
                            .map_or(Js::Null, |file| file.to_js()),
                    ),
                ]),
                None => Js::string("none: the person's built-in skin"),
            },
        )];
        text.push((
            "builtIn".to_owned(),
            Js::Arr(SKINS.iter().map(|skin| Js::string(skin)).collect()),
        ));
        text.push((
            "saved".to_owned(),
            Js::Arr(
                list.themes
                    .iter()
                    .map(|theme| {
                        Js::Obj(vec![
                            ("id".to_owned(), Js::string(&theme.id)),
                            ("name".to_owned(), Js::string(&theme.name)),
                            ("hasCss".to_owned(), Js::Bool(theme.has_css)),
                            (
                                "assets".to_owned(),
                                Js::Arr(theme.assets.iter().map(|name| Js::string(name)).collect()),
                            ),
                        ])
                    })
                    .collect(),
            ),
        ));
        if let Some((id, file)) = asked {
            let mut theme = vec![("id".to_owned(), Js::string(id))];
            if let Js::Obj(entries) = file.to_js() {
                theme.extend(entries);
            }
            text.push(("theme".to_owned(), Js::Obj(theme)));
        }
        text.push(("guide".to_owned(), Js::string(&theme_guide())));
        reply(200, Js::Obj(text).stringify(false))
    }

    /// `wanted(person, body)`: what `set_theme` asks for, as the change to make and the line its
    /// card shows; or why it cannot. `body` is the call's arguments.
    /// `server/app-settings/host.ts:182`.
    pub fn wanted(&self, person: &str, body: &Js) -> Result<Asked, String> {
        let id = body.get("id").and_then(Js::as_str).map_or("", trim);
        if let Some(theme) = body.get("theme") {
            let parsed;
            let raw = match theme {
                Js::Str(text) => {
                    parsed = crate::memory_upkeep::json::parse(text).ok_or(
                        "theme must be the theme as JSON: {\"name\", \"canvas\", \"accent\", \"colors\", \"css\", ...}.",
                    )?;
                    &parsed
                }
                other => other,
            };
            let file = parse_theme_file(raw).map_err(|issues| {
                let said: Vec<String> = issues.iter().take(6).map(issue_line).collect();
                format!("The theme does not fit: {}.", said.join("; "))
            })?;
            let theme_id = if id.is_empty() {
                slug_for(&file.name)
            } else {
                id.to_owned()
            };
            if SKINS.contains(&theme_id.as_str()) || !is_theme_id(&theme_id) || theme_id == "none" {
                return Err(format!(
                    "{theme_id} cannot be a saved theme's id. Use lowercase letters, digits and dashes, not a built-in skin's name."
                ));
            }
            if let Some(problem) = file
                .css
                .as_deref()
                .filter(|css| !css.is_empty())
                .and_then(theme_css_problem)
            {
                return Err(format!("Nothing changed. {problem}"));
            }
            let existed = self.store.read(person, &theme_id).is_some();
            return Ok(Asked {
                change: format!(
                    "{} the theme {} and wear it",
                    if existed { "Update" } else { "Save" },
                    file.name
                ),
                wear: Wear::Look {
                    id: Some(theme_id.clone()),
                    save: Some(Box::new((theme_id, file))),
                    skin: None,
                },
            });
        }
        if id == "none" {
            return Ok(Asked {
                wear: Wear::Look {
                    id: None,
                    save: None,
                    skin: None,
                },
                change: "Take off the custom theme".to_owned(),
            });
        }
        if SKINS.contains(&id) {
            return Ok(Asked {
                wear: Wear::Look {
                    id: None,
                    save: None,
                    skin: Some(id.to_owned()),
                },
                change: if id == "system" {
                    "Go back to the built-in look that follows the computer".to_owned()
                } else {
                    format!("Go back to the built-in {id} skin")
                },
            });
        }
        let saved = is_theme_id(id)
            .then(|| self.store.read(person, id))
            .flatten();
        match saved {
            None => Err(format!(
                "No saved theme or built-in skin is called {}. Call theme to list them, or send theme to save a new one.",
                stringify_raw(&Value::String(id.to_owned()))
            )),
            Some(saved) => Ok(Asked {
                wear: Wear::Look {
                    id: Some(id.to_owned()),
                    save: None,
                    skin: None,
                },
                change: format!("Wear the theme {}", saved.name),
            }),
        }
    }

    /// `history(person)`: `theme_history`, the kept changes newest first with the look right after
    /// each, as one JSON text; `now_ms` is the `now` it carries.
    /// `server/app-settings/host.ts:181`.
    pub fn history(&self, person: &str, now_ms: i64) -> Reply {
        let items: Vec<Js> = self
            .store
            .history(person)
            .iter()
            .map(|item| {
                let look = match &item.file {
                    Some(file) => {
                        let mut look = vec![("theme".to_owned(), Js::string(&file.name))];
                        for (key, value) in [("canvas", &file.canvas), ("accent", &file.accent)] {
                            if let Some(value) = value.as_deref().filter(|value| !value.is_empty())
                            {
                                look.push((key.to_owned(), Js::string(value)));
                            }
                        }
                        Js::Obj(look)
                    }
                    None => match item.look.skin.as_deref() {
                        Some(skin) if skin != "system" => Js::Str(format!("built-in {skin}")),
                        _ => Js::string("default"),
                    },
                };
                Js::Obj(vec![
                    ("index".to_owned(), Js::number(item.index)),
                    ("at".to_owned(), Js::string(&item.at)),
                    ("what".to_owned(), Js::Str(said(&item.change))),
                    ("look".to_owned(), look),
                ])
            })
            .collect();
        if items.is_empty() {
            return reply(200, "No look changes yet.".to_owned());
        }
        let text = Js::Obj(vec![
            ("now".to_owned(), Js::Str(crate::js::iso(now_ms))),
            ("changes".to_owned(), Js::Arr(items)),
        ]);
        reply(200, text.stringify(false))
    }

    /// `undo(person, body)`: what `undo_theme` asks for. `steps` back (default 1), or `index` from
    /// `theme_history` to return to the look right after it. `server/app-settings/host.ts:182`.
    pub fn undo(&self, person: &str, body: &Js) -> Result<Asked, String> {
        let items = self.store.history(person);
        let given = |key: &str| {
            body.get(key)
                .filter(|value| !matches!(value, Js::Str(text) if text.is_empty()))
        };
        let by_index = given("index").is_some();
        let count = match (given("index"), given("steps")) {
            (Some(index), _) => whole(index) - 1.0,
            (None, Some(steps)) => whole(steps),
            (None, None) => 1.0,
        };
        if items.is_empty() {
            return Err("There are no look changes to go back on.".to_owned());
        }
        let (least, most) = if by_index {
            (0.0, items.len() as f64 - 1.0)
        } else {
            (1.0, items.len() as f64)
        };
        if count.fract() != 0.0 || !count.is_finite() || count < least || count > most {
            return Err(format!(
                "{} must be a whole number from 1 to {}. Call theme_history to see the changes.",
                if by_index { "index" } else { "steps" },
                items.len()
            ));
        }
        if count == 0.0 {
            return Err("That is how it looks now.".to_owned());
        }
        let count = count as usize;
        let target = if by_index {
            &items[count]
        } else {
            &items[count - 1]
        };
        let undo_to = if by_index {
            target.seq as f64
        } else {
            target.seq as f64 - 1.0
        };
        let missing = self.store.missing_assets(person, undo_to);
        let back = if by_index {
            format!("Go back to the look after: {}", said(&target.change))
        } else if count == 1 {
            format!("Undo the last look change ({})", said(&items[0].change))
        } else {
            format!("Undo the last {count} look changes")
        };
        Ok(Asked {
            wear: Wear::UndoTo(undo_to),
            change: if missing.is_empty() {
                back
            } else {
                format!("{back}; files no longer there: {}", missing.join(", "))
            },
        })
    }

    /// `addAsset(turn, person, body)`: `add_theme_asset`, a file of the bot's own folders or of
    /// this conversation's attached files copied into a theme. `roots` and `attachments` are what
    /// the original's `sources(turn)` gives; `open` is `openMessageFile`
    /// ([`crate::message_file::open_message_file`]). `server/app-settings/host.ts:186`.
    pub fn add_asset(
        &self,
        person: &str,
        body: &Js,
        roots: &[String],
        attachments: &[String],
        open: Open<'_>,
    ) -> std::io::Result<Reply> {
        let id = body.get("id").and_then(Js::as_str).unwrap_or("");
        if !is_theme_id(id) || self.store.read(person, id).is_none() {
            return Ok(refuse(
                404,
                "Name a saved theme in id: save it with set_theme first.",
            ));
        }
        let path = body.get("path").and_then(Js::as_str).map_or("", trim);
        if path.is_empty() {
            return Ok(refuse(
                400,
                "path is the file in your workspace or this conversation's attachments.",
            ));
        }
        let attached = attachments.iter().any(|attachment| attachment == path);
        let allowed_roots: Vec<PathBuf> = if attached {
            vec![PathBuf::from(dirname(path))]
        } else {
            roots.iter().map(PathBuf::from).collect()
        };
        let mut file = match open(path, &allowed_roots, ASSET_BYTES) {
            Ok(file) => file,
            Err(MessageFileError { status: 413, .. }) => {
                return Ok(refuse(
                    413,
                    &format!(
                        "A theme file may be up to {} MB.",
                        ASSET_BYTES / 1024 / 1024
                    ),
                ));
            }
            Err(MessageFileError { status, .. }) => {
                return Ok(refuse(
                    status,
                    "That file is not in your workspace or this conversation's attachments, or it cannot be read.",
                ));
            }
        };
        let mut bytes = Vec::with_capacity(file.bytes as usize);
        file.file.read_to_end(&mut bytes)?;
        let ending = extname(&file.name);
        let stem = slug_for(&file.name[..file.name.len() - ending.len()]);
        let name = format!(
            "{stem}.{}",
            ending.strip_prefix('.').unwrap_or("").to_lowercase()
        );
        Ok(match self.store.add_asset(person, id, &name, &bytes)? {
            Err(refusal) => refuse(400, &refusal.refusal),
            Ok(url) => reply(
                200,
                format!(
                    "Added. In the theme's css write url(\"{url}\"). Then call set_theme with the theme to use it."
                ),
            ),
        })
    }
}

/// One issue as `set_theme` says it: `<path>: <message>`, and `theme` for the theme itself.
fn issue_line(issue: &Issue) -> String {
    let path = issue.path.join(".");
    format!(
        "{}: {}",
        if path.is_empty() { "theme" } else { &path },
        issue.message
    )
}
