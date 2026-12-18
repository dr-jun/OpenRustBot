//! A person's last look changes (`server/themes/history.ts`): `history.json` beside their themes,
//! oldest first. Each entry says what they wore before and after, and holds every theme file the
//! change rewrote as it was before it, so any kept change can be gone back to.

use std::path::Path;

use super::props::Props;
use super::schema::{
    LOOK_HISTORY_LIMIT, SKINS, ThemeFile, is_asset_name, is_theme_id, js_keys, own_value,
    read_theme_file,
};
use crate::memory_upkeep::json::Js;

const FILE: &str = "history.json";
/// `Number.MAX_SAFE_INTEGER`: zod's `int()` takes no whole number beyond it.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// `LOOK_CHANGE_KINDS`: what one look change did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Made,
    Edited,
    Deleted,
    Wore,
    Skin,
    Default,
    Undid,
}

impl ChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Made => "made",
            Self::Edited => "edited",
            Self::Deleted => "deleted",
            Self::Wore => "wore",
            Self::Skin => "skin",
            Self::Default => "default",
            Self::Undid => "undid",
        }
    }

    fn named(kind: &str) -> Option<Self> {
        Some(match kind {
            "made" => Self::Made,
            "edited" => Self::Edited,
            "deleted" => Self::Deleted,
            "wore" => Self::Wore,
            "skin" => Self::Skin,
            "default" => Self::Default,
            "undid" => Self::Undid,
            _ => return None,
        })
    }
}

/// `LookChange`: the kind, the theme's name or the built-in skin's id, and for `undid` how many
/// changes it went back on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookChange {
    pub kind: ChangeKind,
    pub name: Option<String>,
    pub count: Option<u64>,
}

impl LookChange {
    pub fn to_js(&self) -> Js {
        let mut entries = vec![("kind".to_owned(), Js::string(self.kind.as_str()))];
        if let Some(name) = &self.name {
            entries.push(("name".to_owned(), Js::string(name)));
        }
        if let Some(count) = self.count {
            entries.push(("count".to_owned(), Js::Num(count as f64)));
        }
        Js::Obj(entries)
    }
}

/// `Look`: what a person wears. Their saved theme, or none; and the built-in skin underneath when
/// one is known.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Look {
    pub id: Option<String>,
    pub skin: Option<String>,
}

impl Look {
    pub fn to_js(&self) -> Js {
        let mut entries = vec![(
            "id".to_owned(),
            self.id.as_deref().map_or(Js::Null, Js::string),
        )];
        if let Some(skin) = &self.skin {
            entries.push(("skin".to_owned(), Js::string(skin)));
        }
        Js::Obj(entries)
    }
}

/// `Snapshot`: a theme file as it was; none when the theme did not exist yet. Its pictures and
/// fonts stay in the theme's folder, so only their names are kept.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Snapshot {
    pub file: Option<ThemeFile>,
    pub assets: Vec<String>,
}

impl Snapshot {
    pub fn to_js(&self) -> Js {
        Js::Obj(vec![
            (
                "file".to_owned(),
                self.file.as_ref().map_or(Js::Null, ThemeFile::to_js),
            ),
            (
                "assets".to_owned(),
                Js::Arr(self.assets.iter().map(|name| Js::string(name)).collect()),
            ),
        ])
    }
}

pub(crate) fn themes_js(themes: &Props<Snapshot>) -> Js {
    Js::Obj(
        themes
            .iter()
            .map(|(id, snapshot)| (id.to_owned(), snapshot.to_js()))
            .collect(),
    )
}

/// What a change is before it has its number and time (`Omit<LookEntry, "seq" | "at">`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLook {
    pub change: LookChange,
    pub before: Look,
    pub after: Look,
    pub themes: Option<Props<Snapshot>>,
}

/// `LookEntry`: one kept change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookEntry {
    pub seq: u64,
    pub at: String,
    pub change: LookChange,
    pub before: Look,
    pub after: Look,
    pub themes: Option<Props<Snapshot>>,
}

impl LookEntry {
    /// The entry as it is read back from the file: its keys in the schema's order. A change just
    /// made (`fresh`) is written once with its number and time last, as the original builds it.
    pub fn to_js(&self, fresh: bool) -> Js {
        let stamp = [
            ("seq".to_owned(), Js::Num(self.seq as f64)),
            ("at".to_owned(), Js::string(&self.at)),
        ];
        let mut entries = Vec::new();
        if !fresh {
            entries.extend(stamp.clone());
        }
        entries.push(("change".to_owned(), self.change.to_js()));
        entries.push(("before".to_owned(), self.before.to_js()));
        entries.push(("after".to_owned(), self.after.to_js()));
        if let Some(themes) = &self.themes {
            entries.push(("themes".to_owned(), themes_js(themes)));
        }
        if fresh {
            entries.extend(stamp);
        }
        Js::Obj(entries)
    }
}

/// A strict object: its entries when every key is one of `known`.
fn strict<'a>(value: Option<&'a Js>, known: &[&str]) -> Option<&'a [(String, Js)]> {
    match value {
        Some(Js::Obj(entries)) if js_keys(entries).iter().all(|key| known.contains(key)) => {
            Some(entries)
        }
        _ => None,
    }
}

/// `z.number().int().positive()`.
fn whole(value: Option<&Js>) -> Option<u64> {
    match value {
        Some(Js::Num(n)) if n.fract() == 0.0 && *n > 0.0 && *n <= MAX_SAFE_INTEGER => {
            Some(*n as u64)
        }
        _ => None,
    }
}

fn look(value: Option<&Js>) -> Option<Look> {
    let entries = strict(value, &["id", "skin"])?;
    let id = match own_value(entries, "id")? {
        Js::Null => None,
        Js::Str(id) if is_theme_id(id) => Some(id.clone()),
        _ => return None,
    };
    let skin = match own_value(entries, "skin") {
        None => None,
        Some(Js::Str(skin)) if SKINS.contains(&skin.as_str()) => Some(skin.clone()),
        Some(_) => return None,
    };
    Some(Look { id, skin })
}

fn change(value: Option<&Js>) -> Option<LookChange> {
    let entries = strict(value, &["kind", "name", "count"])?;
    let kind = ChangeKind::named(own_value(entries, "kind")?.as_str()?)?;
    let name = match own_value(entries, "name") {
        None => None,
        // `max(60)`, in code points
        Some(Js::Str(name)) if name.chars().count() <= 60 => Some(name.clone()),
        Some(_) => return None,
    };
    let count = match own_value(entries, "count") {
        None => None,
        Some(count) => Some(whole(Some(count))?),
    };
    Some(LookChange { kind, name, count })
}

fn snapshot(value: Option<&Js>) -> Option<Snapshot> {
    let entries = strict(value, &["file", "assets"])?;
    let file = match own_value(entries, "file")? {
        Js::Null => None,
        file => Some(read_theme_file(Some(file))?),
    };
    let assets = own_value(entries, "assets")?
        .as_array()?
        .iter()
        .map(|name| {
            name.as_str()
                .filter(|name| is_asset_name(name))
                .map(str::to_owned)
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Snapshot { file, assets })
}

fn entry(value: &Js) -> Option<LookEntry> {
    let entries = strict(
        Some(value),
        &["seq", "at", "change", "before", "after", "themes"],
    )?;
    let themes = match own_value(entries, "themes") {
        None => None,
        Some(Js::Obj(by_id)) => {
            let mut themes = Props::new();
            for id in js_keys(by_id) {
                // zod drops this key of a record without a word
                if id == "__proto__" {
                    continue;
                }
                if !is_theme_id(id) {
                    return None;
                }
                themes.set(id, snapshot(own_value(by_id, id))?);
            }
            Some(themes)
        }
        Some(_) => return None,
    };
    Some(LookEntry {
        seq: whole(own_value(entries, "seq"))?,
        at: own_value(entries, "at")?.as_str()?.to_owned(),
        change: change(own_value(entries, "change"))?,
        before: look(own_value(entries, "before"))?,
        after: look(own_value(entries, "after"))?,
        themes,
    })
}

/// `historySchema.safeParse(value)`: the entries, or none when anything in the file does not fit.
pub(crate) fn parse_history(value: &Js) -> Option<Vec<LookEntry>> {
    let entries = strict(Some(value), &["entries"])?;
    own_value(entries, "entries")?
        .as_array()?
        .iter()
        .map(entry)
        .collect()
}

/// `readHistory(folder)`: the kept changes, oldest first; none at all when the file is missing, is
/// not JSON, or holds anything that does not fit. Called at
/// `server/themes/store.ts:149, 165, 175, 185` and by [`append_history`].
pub fn read_history(folder: &Path) -> Vec<LookEntry> {
    std::fs::read(folder.join(FILE))
        .ok()
        .and_then(|bytes| crate::memory_upkeep::json::parse(&String::from_utf8_lossy(&bytes)))
        .and_then(|value| parse_history(&value))
        .unwrap_or_default()
}

/// `appendHistory(folder, entry, now)`: the change gets the next number and the time `now_ms`, and
/// the last thirty are written. Called at `server/themes/store.ts:158`.
pub fn append_history(folder: &Path, change: NewLook, now_ms: i64) -> std::io::Result<()> {
    let mut entries: Vec<Js> = Vec::new();
    let kept = read_history(folder);
    let seq = kept.last().map_or(0, |last| last.seq) + 1;
    entries.extend(kept.iter().map(|entry| entry.to_js(false)));
    entries.push(
        LookEntry {
            seq,
            at: crate::js::iso(now_ms),
            change: change.change,
            before: change.before,
            after: change.after,
            themes: change.themes,
        }
        .to_js(true),
    );
    let from = entries.len().saturating_sub(LOOK_HISTORY_LIMIT);
    let file = Js::Obj(vec![(
        "entries".to_owned(),
        Js::Arr(entries.split_off(from)),
    )]);
    super::write_file_atomic(
        &folder.join(FILE),
        format!("{}\n", file.stringify(false)).as_bytes(),
    )
}

/// What [`look_after`] answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookPlan {
    /// What was worn right after the change.
    pub look: Look,
    /// Every theme file changed since, as it was then.
    pub themes: Props<Snapshot>,
    /// The changes made since; empty when the change is the latest.
    pub undone: Vec<LookEntry>,
}

/// `lookAfter(entries, seq)`: how things looked right after change `seq`. None when that change is
/// no longer kept. `seq` is a JavaScript number: the callers subtract from it and a bot may send
/// anything. Called at `server/themes/store.ts:175, 185`.
pub fn look_after(entries: &[LookEntry], seq: f64) -> Option<LookPlan> {
    let (first, last) = (entries.first()?, entries.last()?);
    if seq < first.seq as f64 - 1.0 || seq > last.seq as f64 {
        return None;
    }
    let undone: Vec<LookEntry> = entries
        .iter()
        .filter(|entry| entry.seq as f64 > seq)
        .cloned()
        .collect();
    let mut themes = Props::new();
    for entry in &undone {
        for (id, snapshot) in entry.themes.iter().flat_map(Props::iter) {
            // `themes[id] ??= snapshot` on a plain object: `constructor` is never missing there
            // (every object has one), so a theme of that id is never kept. The original's quirk.
            if id != "constructor" && !themes.contains(id) {
                themes.set(id, snapshot.clone());
            }
        }
    }
    let look = undone
        .first()
        .map_or_else(|| last.after.clone(), |entry| entry.before.clone());
    Some(LookPlan {
        look,
        themes,
        undone,
    })
}
