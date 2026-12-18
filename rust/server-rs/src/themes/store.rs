//! Each person's themes on this workspace (`server/themes/store.ts`).

use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

use super::history::{
    ChangeKind, Look, LookChange, NewLook, Snapshot, append_history, look_after, read_history,
};
use super::props::Props;
use super::schema::{
    ASSET_BYTES, ASSETS_PER_THEME, LOOK_HISTORY_LIMIT, THEME_BYTES, THEMES_PER_PERSON, ThemeExport,
    ThemeFile, is_asset_name, is_theme_id, parse_theme_file, rehome_theme_css, slug_for,
    theme_asset_type, theme_asset_url, theme_css_problem,
};
use super::write_file_atomic;
use crate::memory_upkeep::json::Js;

/// `Refusal`: what the store will not do, in words for the person or the bot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub refusal: String,
}

fn refused(refusal: impl Into<String>) -> Refusal {
    Refusal {
        refusal: refusal.into(),
    }
}

/// What a store call gives: `Ok(Ok(..))` its answer, `Ok(Err(refusal))` a refusal, and `Err(..)`
/// where the original throws because the file system refused.
pub type Tried<T> = std::io::Result<Result<T, Refusal>>;

/// `isRefusal(value)`: an object that has a `refusal`. In Rust the types say it ([`Tried`]); this
/// is the original's test of an untyped value. Called at `server/themes/store.ts:256`,
/// `server/themes/routes.ts:65, 77, 85, 99, 110` and `server/themes/tool.ts:64, 158`.
pub fn is_refusal(value: &Js) -> bool {
    matches!(value, Js::Obj(entries) if entries.iter().any(|(key, _)| key == "refusal"))
}

/// `personFolder(person)`: the key itself when it is plain (`/^[\w-]{1,64}$/`), a hash otherwise,
/// so no key can name a path.
pub fn person_folder(person: &str) -> String {
    let plain = (1..=64).contains(&person.len())
        && person
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if plain {
        return person.to_owned();
    }
    let digest = Sha256::digest(person.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("h_{}", &hex[..32])
}

/// `RESERVED_IDS`: route words under `/api/themes/`, and the tool's word for no theme.
const RESERVED_IDS: [&str; 4] = ["active", "history", "import", "none"];

fn valid_id(id: &str) -> bool {
    is_theme_id(id) && !RESERVED_IDS.contains(&id)
}

/// Node's `path.join(base, tail)`: the two joined and read as text, `.` and `..` resolved without
/// asking the disk. (Rust's own `join` would let a tail that begins with `/` replace the base.)
pub(crate) fn node_join(base: &Path, tail: &str) -> PathBuf {
    let mut out = PathBuf::new();
    let joined = PathBuf::from(format!("{}/{tail}", base.display()));
    for part in joined.components() {
        match part {
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Whose look to change and how: themes to save, what to wear, the built-in skin the windows put
/// on, and what to call the change when the change alone does not say (`LookWrite`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LookWrite {
    /// `saves`: each theme's id and file.
    pub saves: Vec<(String, ThemeFile)>,
    pub wear: Wear,
    pub skin: Option<String>,
    pub change: Option<LookChange>,
    /// `keep`: themes whose file is kept as it was, without saving them.
    pub keep: Vec<String>,
}

/// `LookWrite.wear`: left out (keep what is worn), `null` (take the theme off), or a theme's id.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Wear {
    #[default]
    Keep,
    Off,
    Id(String),
}

/// `LookHistoryItem`: a kept change, newest first, with the look right after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookHistoryItem {
    /// One for the newest.
    pub index: usize,
    pub at: String,
    pub change: LookChange,
    pub seq: u64,
    /// What was worn right after the change.
    pub look: Look,
    /// That theme's file as it was then; none when no theme was worn or the file is gone.
    pub file: Option<ThemeFile>,
    /// The original keeps themes by id in a plain object, and asks it for the id `constructor`
    /// as for any other: every object has one, so the original takes that for the theme's file
    /// then and leaves `file` out (`undefined`, not `null`). True in that one case.
    pub file_undefined: bool,
}

/// One theme of `ThemeList`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeSummary {
    pub id: String,
    pub name: String,
    pub has_css: bool,
    pub assets: Vec<String>,
}

/// `ThemeList` (`GET /api/themes`): this person's saved themes and the one their windows wear.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeList {
    pub active: Option<String>,
    pub themes: Vec<ThemeSummary>,
}

/// A theme file to serve.
#[derive(Debug, Clone, PartialEq)]
pub struct AssetFile {
    pub path: PathBuf,
    /// Its media type.
    pub kind: &'static str,
    pub bytes: u64,
    /// `stat.mtimeMs`.
    pub mtime_ms: f64,
}

/// `createThemeStore({ dataDir })` (`server/index.ts:12249`).
#[derive(Debug, Clone)]
pub struct ThemeStore {
    root: PathBuf,
}

impl ThemeStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("themes"),
        }
    }

    fn home(&self, person: &str) -> PathBuf {
        self.root.join(person_folder(person))
    }

    fn folder(&self, person: &str, id: &str) -> PathBuf {
        node_join(&self.home(person), id)
    }

    fn assets_dir(&self, person: &str, id: &str) -> PathBuf {
        node_join(&self.home(person), &format!("{id}/assets"))
    }

    /// `read(person, id)`: the saved theme, or none when the id is not one, or the file is missing,
    /// is not JSON or does not fit. `server/themes/routes.ts:59, 103, 116`;
    /// `server/themes/tool.ts:55, 73, 74, 104, 109, 142`.
    pub fn read(&self, person: &str, id: &str) -> Option<ThemeFile> {
        if !valid_id(id) {
            return None;
        }
        let bytes = std::fs::read(self.folder(person, id).join("theme.json")).ok()?;
        let value = crate::memory_upkeep::json::parse(&String::from_utf8_lossy(&bytes))?;
        parse_theme_file(&value).ok()
    }

    /// `ids(person)`: the folders that could be themes, sorted. A link to a folder is not one.
    fn ids(&self, person: &str) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.home(person)) else {
            return Vec::new();
        };
        let mut ids: Vec<String> = entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| valid_id(name))
            .collect();
        ids.sort();
        ids
    }

    /// `assets(person, id)`: the names in the theme's `assets` folder that a theme file may have,
    /// sorted. The id is not checked here, as it is not in the original.
    fn assets(&self, person: &str, id: &str) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.assets_dir(person, id)) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| is_asset_name(name))
            .collect();
        names.sort();
        names
    }

    /// `active(person)`: the id in `active.json` when it names a theme that can be read.
    /// `server/themes/routes.ts:58, 111, 123`; `server/themes/tool.ts:54`.
    pub fn active(&self, person: &str) -> Option<String> {
        let bytes = std::fs::read(self.home(person).join("active.json")).ok()?;
        let value = crate::memory_upkeep::json::parse(&String::from_utf8_lossy(&bytes))?;
        let id = value.get("id")?.as_str()?;
        self.read(person, id).map(|_| id.to_owned())
    }

    /// `setActive(person, id)`: writes `active.json`. No caller outside `server/themes/store.ts`
    /// (line 153) and its tests.
    pub fn set_active(&self, person: &str, id: Option<&str>) -> Tried<()> {
        if let Some(id) = id
            && self.read(person, id).is_none()
        {
            return Ok(Err(refused(format!("No saved theme has the id {id}."))));
        }
        let home = self.home(person);
        std::fs::create_dir_all(&home)?;
        let wearing = Js::Obj(vec![("id".to_owned(), id.map_or(Js::Null, Js::string))]);
        write_file_atomic(
            &home.join("active.json"),
            wearing.stringify(false).as_bytes(),
        )?;
        Ok(Ok(()))
    }

    fn save_problem(&self, person: &str, id: &str, file: &ThemeFile) -> Option<Refusal> {
        if !valid_id(id) {
            return Some(refused(
                "A theme id is lowercase letters, digits and dashes, up to 48 characters.",
            ));
        }
        if let Some(problem) = file
            .css
            .as_deref()
            .filter(|css| !css.is_empty())
            .and_then(theme_css_problem)
        {
            return Some(refused(problem));
        }
        if self.read(person, id).is_none() && self.ids(person).len() >= THEMES_PER_PERSON {
            return Some(refused(format!(
                "You can keep up to {THEMES_PER_PERSON} themes. Delete one first."
            )));
        }
        None
    }

    fn write_theme(&self, person: &str, id: &str, file: &ThemeFile) -> std::io::Result<()> {
        let folder = self.folder(person, id);
        std::fs::create_dir_all(&folder)?;
        write_file_atomic(
            &folder.join("theme.json"),
            format!("{}\n", file.to_js().stringify(true)).as_bytes(),
        )
    }

    /// `save(person, id, file)`: saves a theme without recording a look change (a copy, an import
    /// or a new name). `server/themes/routes.ts:118`.
    pub fn save(&self, person: &str, id: &str, file: &ThemeFile) -> Tried<()> {
        if let Some(problem) = self.save_problem(person, id, file) {
            return Ok(Err(problem));
        }
        self.write_theme(person, id, file)?;
        Ok(Ok(()))
    }

    fn name_of(&self, person: &str, id: &str) -> String {
        self.read(person, id)
            .map_or_else(|| id.to_owned(), |file| file.name)
    }

    /// `change(person, write)`: saves themes and changes what is worn as one entry in the
    /// person's look history; answers the skin to put on. `now_ms` is the entry's time.
    /// `server/themes/routes.ts:64, 109`; `server/themes/tool.ts:63`.
    pub fn change(&self, person: &str, write: &LookWrite, now_ms: i64) -> Tried<Option<String>> {
        for (id, file) in &write.saves {
            if let Some(problem) = self.save_problem(person, id, file) {
                return Ok(Err(problem));
            }
        }
        if let Wear::Id(wear) = &write.wear
            && !wear.is_empty()
            && self.read(person, wear).is_none()
            && !write.saves.iter().any(|(id, _)| id == wear)
        {
            return Ok(Err(refused(format!("No saved theme has the id {wear}."))));
        }
        let home = self.home(person);
        let known = read_history(&home)
            .last()
            .and_then(|last| last.after.skin.clone());
        let before = Look {
            id: self.active(person),
            skin: known.clone(),
        };
        let mut themes: Props<Snapshot> = Props::new();
        for id in write.saves.iter().map(|(id, _)| id).chain(&write.keep) {
            themes.set(
                id,
                Snapshot {
                    file: self.read(person, id),
                    assets: self.assets(person, id),
                },
            );
        }
        for (id, file) in &write.saves {
            self.write_theme(person, id, file)?;
        }
        // What `setActive` refuses here is not said to anyone: the change goes on.
        match &write.wear {
            Wear::Keep => {}
            Wear::Off => drop(self.set_active(person, None)?),
            Wear::Id(id) => drop(self.set_active(person, Some(id))?),
        }
        let after = Look {
            id: self.active(person),
            skin: write.skin.clone().or(known),
        };
        // `describe`: the first theme whose file is no longer what it was names the change.
        let edited = write.saves.iter().find(|(id, file)| {
            themes
                .get(id)
                .is_none_or(|was| was.file.as_ref().map(ThemeFile::json) != Some(file.json()))
        });
        let said = write.change.clone().or_else(|| {
            if let Some((id, file)) = edited {
                let was = themes.get(id).is_some_and(|was| was.file.is_some());
                return Some(LookChange {
                    kind: if was {
                        ChangeKind::Edited
                    } else {
                        ChangeKind::Made
                    },
                    name: Some(file.name.clone()),
                    count: None,
                });
            }
            if let Some(id) = after
                .id
                .as_deref()
                .filter(|id| after.id != before.id && !id.is_empty())
            {
                return Some(LookChange {
                    kind: ChangeKind::Wore,
                    name: Some(self.name_of(person, id)),
                    count: None,
                });
            }
            if after == before {
                return None;
            }
            Some(match write.skin.as_deref() {
                Some(skin) if skin != "system" => LookChange {
                    kind: ChangeKind::Skin,
                    name: Some(skin.to_owned()),
                    count: None,
                },
                _ => LookChange {
                    kind: ChangeKind::Default,
                    name: None,
                    count: None,
                },
            })
        });
        if let Some(change) = said {
            append_history(
                &home,
                NewLook {
                    change,
                    before,
                    after,
                    themes: (!themes.is_empty()).then_some(themes),
                },
                now_ms,
            )?;
        }
        Ok(Ok(write.skin.clone()))
    }

    /// `history(person)`: the person's kept look changes, newest first, each with the look right
    /// after it. `server/themes/routes.ts:70`; `server/themes/tool.ts:60, 115, 124`.
    pub fn history(&self, person: &str) -> Vec<LookHistoryItem> {
        let mut since: Props<Snapshot> = Props::new();
        let mut entries = read_history(&self.home(person));
        entries.reverse();
        entries
            .into_iter()
            .enumerate()
            .map(|(index, entry)| {
                let mut file_undefined = false;
                let file = match entry.after.id.as_deref() {
                    Some(id) if !id.is_empty() => match since.get(id) {
                        Some(then) => then.file.clone(),
                        None if id == "constructor" => {
                            file_undefined = true;
                            None
                        }
                        None => self.read(person, id),
                    },
                    _ => None,
                };
                for (id, snapshot) in entry.themes.iter().flat_map(Props::iter) {
                    since.set(id, snapshot.clone());
                }
                LookHistoryItem {
                    index: index + 1,
                    at: entry.at,
                    change: entry.change,
                    seq: entry.seq,
                    look: entry.after,
                    file,
                    file_undefined,
                }
            })
            .collect()
    }

    /// `restore(person, seq)`: goes back to how things looked right after change `seq`, as a new
    /// change, so going back on it is a redo. `server/themes/routes.ts:76`;
    /// `server/themes/tool.ts:63`.
    pub fn restore(&self, person: &str, seq: f64, now_ms: i64) -> Tried<Option<String>> {
        let Some(plan) = look_after(&read_history(&self.home(person)), seq) else {
            return Ok(Err(refused(format!(
                "Only the last {LOOK_HISTORY_LIMIT} look changes are kept."
            ))));
        };
        if plan.undone.is_empty() {
            return Ok(Err(refused("That is how it looks now.")));
        }
        let saves = plan
            .themes
            .iter()
            .filter_map(|(id, snapshot)| Some((id.to_owned(), snapshot.file.clone()?)))
            .collect();
        let skin = plan.look.skin.clone().or_else(|| {
            plan.undone
                .iter()
                .any(|entry| entry.before.skin != entry.after.skin)
                .then(|| "system".to_owned())
        });
        self.change(
            person,
            &LookWrite {
                saves,
                wear: plan.look.id.clone().map_or(Wear::Off, Wear::Id),
                skin,
                change: Some(LookChange {
                    kind: ChangeKind::Undid,
                    name: None,
                    count: Some(plan.undone.len() as u64),
                }),
                keep: Vec::new(),
            },
            now_ms,
        )
    }

    /// `missingAssets(person, seq)`: the files a theme had at change `seq` that are gone from its
    /// folder now. `server/themes/tool.ts:135`.
    pub fn missing_assets(&self, person: &str, seq: f64) -> Vec<String> {
        let Some(plan) = look_after(&read_history(&self.home(person)), seq) else {
            return Vec::new();
        };
        plan.themes
            .iter()
            .flat_map(|(id, snapshot)| {
                snapshot
                    .assets
                    .iter()
                    .filter(move |name| self.asset(person, id, name).is_none())
                    .cloned()
            })
            .collect()
    }

    /// `addAsset(person, id, name, bytes)`: stores an image or a font in a theme; answers the
    /// address the theme's CSS names it by. `server/themes/tool.ts:157`.
    pub fn add_asset(&self, person: &str, id: &str, name: &str, bytes: &[u8]) -> Tried<String> {
        let clean = name.to_lowercase();
        if self.read(person, id).is_none() {
            return Ok(Err(refused(format!(
                "Save the theme {id} first, then add files to it."
            ))));
        }
        if !is_asset_name(&clean) {
            return Ok(Err(refused(
                "A theme file name is lowercase letters, digits, - and _, ending in .png, .jpg, .webp, .gif, .avif, .svg, .woff2, .woff, .ttf or .otf.",
            )));
        }
        if bytes.is_empty() {
            return Ok(Err(refused("The file is empty.")));
        }
        if bytes.len() as u64 > ASSET_BYTES {
            return Ok(Err(refused(format!(
                "A theme file may be up to {} MB.",
                ASSET_BYTES / 1024 / 1024
            ))));
        }
        if !looks_like(&clean, bytes) {
            return Ok(Err(refused(format!(
                "{clean} is not the kind of file its name says."
            ))));
        }
        let dir = self.assets_dir(person, id);
        let others: Vec<String> = self
            .assets(person, id)
            .into_iter()
            .filter(|existing| *existing != clean)
            .collect();
        if others.len() >= ASSETS_PER_THEME {
            return Ok(Err(refused(format!(
                "A theme holds up to {ASSETS_PER_THEME} files."
            ))));
        }
        let mut kept = 0u64;
        for existing in &others {
            kept += std::fs::metadata(dir.join(existing))?.len();
        }
        if kept + bytes.len() as u64 > THEME_BYTES {
            return Ok(Err(refused(format!(
                "A theme's files may total up to {} MB.",
                THEME_BYTES / 1024 / 1024
            ))));
        }
        std::fs::create_dir_all(&dir)?;
        write_file_atomic(&dir.join(&clean), bytes)?;
        Ok(Ok(theme_asset_url(id, &clean)))
    }

    /// `asset(person, id, name)`: a theme file to serve, or none; the id and the name are checked
    /// before they near the disk. `server/themes/routes.ts:36`.
    pub fn asset(&self, person: &str, id: &str, name: &str) -> Option<AssetFile> {
        if !valid_id(id) || !is_asset_name(name) {
            return None;
        }
        let path = self.assets_dir(person, id).join(name);
        let kind = theme_asset_type(name)?;
        let meta = std::fs::metadata(&path).ok()?;
        // Node's own sum, so that a caller's `Math.floor(mtimeMs)` lands on the same millisecond.
        let mtime_ms = {
            use std::os::unix::fs::MetadataExt;
            meta.mtime() as f64 * 1e3 + meta.mtime_nsec() as f64 / 1e6
        };
        meta.is_file().then_some(AssetFile {
            path,
            kind,
            bytes: meta.len(),
            mtime_ms,
        })
    }

    /// `freeId(person, wanted)`: the slug of `wanted`, with `-2`, `-3`.. while a folder of that
    /// name exists or the word is reserved. No caller outside `server/themes/store.ts`
    /// (lines 229, 250).
    pub fn free_id(&self, person: &str, wanted: &str) -> String {
        let base = slug_for(wanted);
        let mut id = base.clone();
        let mut n = 2u64;
        while self.folder(person, &id).exists() || RESERVED_IDS.contains(&id.as_str()) {
            id = format!("{base}-{n}");
            n += 1;
        }
        id
    }

    /// `duplicate(person, id, name)`: a copy under a free id, its files copied and its CSS pointed
    /// at them. The name is taken as given: the route checks it. `server/themes/routes.ts:98`.
    pub fn duplicate(&self, person: &str, id: &str, name: &str) -> Tried<String> {
        let Some(file) = self.read(person, id) else {
            return Ok(Err(refused(format!("No saved theme has the id {id}."))));
        };
        if self.ids(person).len() >= THEMES_PER_PERSON {
            return Ok(Err(refused(format!(
                "You can keep up to {THEMES_PER_PERSON} themes. Delete one first."
            ))));
        }
        let copy = self.free_id(person, name);
        let from = self.assets_dir(person, id);
        if from.exists() {
            copy_whole(&from, &self.assets_dir(person, &copy))?;
        }
        let css = file.css.as_deref().map(|css| {
            if css.is_empty() {
                css.to_owned()
            } else {
                rehome_theme_css(css, id, &copy)
            }
        });
        let copied = ThemeFile {
            name: name.to_owned(),
            css,
            ..file
        };
        Ok(self.save(person, &copy, &copied)?.map(|()| copy))
    }

    /// `remove(person, id)`: deletes a theme's folder; one that is worn is taken off first, as a
    /// look change that keeps its file. Nothing happens for an id that is not one, so no id can
    /// name another folder. `server/themes/routes.ts:124`.
    pub fn remove(&self, person: &str, id: &str, now_ms: i64) -> std::io::Result<()> {
        if !valid_id(id) {
            return Ok(());
        }
        if self.active(person).as_deref() == Some(id) {
            // A refusal here is not said to anyone in the original either.
            drop(self.change(
                person,
                &LookWrite {
                    wear: Wear::Off,
                    keep: vec![id.to_owned()],
                    change: Some(LookChange {
                        kind: ChangeKind::Deleted,
                        name: Some(self.name_of(person, id)),
                        count: None,
                    }),
                    ..LookWrite::default()
                },
                now_ms,
            )?);
        }
        crate::move_freeze::remove_whole(&self.folder(person, id))
    }

    /// `exportTheme(person, id)`: the theme with its files inlined, or none when there is no such
    /// theme. `server/themes/routes.ts:92`.
    pub fn export_theme(&self, person: &str, id: &str) -> std::io::Result<Option<ThemeExport>> {
        let Some(theme) = self.read(person, id) else {
            return Ok(None);
        };
        let dir = self.assets_dir(person, id);
        let mut files = Vec::new();
        for name in self.assets(person, id) {
            let bytes = std::fs::read(dir.join(&name))?;
            let kind = theme_asset_type(&name).unwrap_or("undefined");
            files.push((
                name,
                format!("data:{kind};base64,{}", super::base64_encode(&bytes)),
            ));
        }
        Ok(Some(ThemeExport {
            id: Some(id.to_owned()),
            theme,
            assets: (!files.is_empty()).then_some(files),
        }))
    }

    /// `importTheme(person, data)`: saves an exported theme under a new id, with its files stored
    /// again and its CSS pointed at them. A file that is refused takes the new theme away again.
    /// `server/themes/routes.ts:84`.
    pub fn import_theme(&self, person: &str, data: &ThemeExport, now_ms: i64) -> Tried<String> {
        let id = self.free_id(person, data.id.as_deref().unwrap_or(&data.theme.name));
        let mut theme = data.theme.clone();
        if let (Some(from), Some(css)) = (
            data.id.as_deref().filter(|from| !from.is_empty()),
            data.theme.css.as_deref().filter(|css| !css.is_empty()),
        ) {
            theme.css = Some(rehome_theme_css(css, from, &id));
        }
        if let Err(refusal) = self.save(person, &id, &theme)? {
            return Ok(Err(refusal));
        }
        for (name, address) in data.assets.iter().flatten() {
            let encoded = address
                .find(',')
                .map_or(address.as_str(), |at| &address[at + 1..]);
            let added = self.add_asset(person, &id, name, &super::base64_decode(encoded))?;
            if let Err(refusal) = added {
                self.remove(person, &id, now_ms)?;
                return Ok(Err(refusal));
            }
        }
        Ok(Ok(id))
    }

    /// `list(person)`. `server/themes/routes.ts:55`; `server/themes/tool.ts:72`.
    pub fn list(&self, person: &str) -> ThemeList {
        let themes = self
            .ids(person)
            .into_iter()
            .filter_map(|id| {
                let file = self.read(person, &id)?;
                Some(ThemeSummary {
                    name: file.name,
                    has_css: file.css.is_some_and(|css| !css.is_empty()),
                    assets: self.assets(person, &id),
                    id,
                })
            })
            .collect();
        ThemeList {
            active: self.active(person),
            themes,
        }
    }
}

crate::js_text::pattern!(
    svg_start,
    r"^(<\?xml[^>]*>\s*)?(<!--[\s\S]*?-->\s*)*(<!DOCTYPE svg[^>]*>\s*)?<svg[\s>]",
    true
);

/// `looksLike(name, bytes)`: a file's first bytes must match its ending, so a theme file is only
/// ever the image or font it claims.
fn looks_like(name: &str, bytes: &[u8]) -> bool {
    let ending = name.rfind('.').map_or(name, |dot| &name[dot + 1..]);
    let ascii = |at: usize, text: &str| bytes.get(at..at + text.len()) == Some(text.as_bytes());
    match ending {
        "png" => bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47]),
        "jpg" | "jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "gif" => ascii(0, "GIF8"),
        "webp" => ascii(0, "RIFF") && ascii(8, "WEBP"),
        "avif" => ascii(4, "ftyp"),
        "woff" => ascii(0, "wOFF"),
        "woff2" => ascii(0, "wOF2"),
        "ttf" => bytes.starts_with(&[0x00, 0x01, 0x00, 0x00]) || ascii(0, "true"),
        "otf" => ascii(0, "OTTO"),
        "svg" => {
            let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
            // `.replace(/^﻿/, "").trimStart()`: the mark is white space to `trimStart` too.
            svg_start().test(head.trim_start_matches(crate::js::is_ws))
        }
        _ => false,
    }
}

/// `cpSync(from, to, { recursive: true })` as Node 24 does it: folders and files with their
/// modes, a link made again (never followed), anything else left out.
fn copy_whole(from: &Path, to: &Path) -> std::io::Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let meta = std::fs::symlink_metadata(from)?;
    if meta.file_type().is_symlink() {
        // The link named itself: its target read from where the link is, without asking the disk.
        let target = std::fs::read_link(from)?;
        let resolved = if target.is_absolute() {
            target
        } else {
            node_join(
                from.parent().unwrap_or(Path::new("/")),
                &target.to_string_lossy(),
            )
        };
        std::os::unix::fs::symlink(resolved, to)
    } else if meta.is_dir() {
        copy_folder(from, to)
    } else {
        std::fs::copy(from, to).map(drop)
    }
}

fn copy_folder(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let (source, copy) = (entry.path(), to.join(entry.file_name()));
        if kind.is_symlink() {
            // A link inside the folder is made again pointing at the whole path of what it named:
            // as far as that exists the real path, the rest read as text.
            let target = std::fs::read_link(&source)?;
            std::os::unix::fs::symlink(weakly_canonical(&from.join(target)), &copy)?;
        } else if kind.is_dir() {
            copy_folder(&source, &copy)?;
        } else if kind.is_file() {
            std::fs::copy(&source, &copy)?;
        }
    }
    std::fs::set_permissions(to, std::fs::metadata(from)?.permissions())
}

/// C++ `std::filesystem::weakly_canonical`: the leading parts that exist as the disk names them,
/// then the rest with `.` and `..` resolved as text.
fn weakly_canonical(path: &Path) -> PathBuf {
    let mut head = PathBuf::new();
    let mut parts = path.components().peekable();
    while let Some(part) = parts.peek() {
        let next = head.join(part);
        if !next.exists() {
            break;
        }
        head = next;
        parts.next();
    }
    let mut out = std::fs::canonicalize(&head).unwrap_or(head);
    for part in parts {
        match part {
            Component::ParentDir => drop(out.pop()),
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}
