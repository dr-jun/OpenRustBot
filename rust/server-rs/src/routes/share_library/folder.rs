//! Template folder reader/writer (`shared/share-folder.ts`, `readFolderFromDisk` & `writeFolder`
//! in `server/share.ts`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::js::slice_utf16;
use crate::skills::{is_skill_name, parse_skill_md};

use super::package::{
    AVATAR_MAX_BYTES, BOTMRR_FOLDER_VERSION, PACKAGE_FORMAT, PACKAGE_MAX_BYTES, PackageErrorCode,
    PackageFormatError, SKILL_FILE_MAX_BYTES, decode_base64_js, package_version_for,
    parse_package_document, skill_file_path_problem,
};
use super::yaml::{parse_yaml, stringify_yaml};

pub(super) const SHARE_FOLDER_MAX_FILES: usize = 300;
pub(super) const SHARE_FOLDER_MAX_BYTES: usize = PACKAGE_MAX_BYTES + 1024 * 1024;
pub(super) const MANIFEST_BOT: &str = "bot.md";
pub(super) const MANIFEST_DEPARTMENT: &str = "team.md";
const LEGACY_MARKDOWN: &str = "botmrr.md";
const LEGACY_MANIFEST: &str = "team.mausteam.json";

#[derive(Debug, Clone)]
pub(super) enum FolderContent {
    Text(String),
    Bytes(Vec<u8>),
}

impl FolderContent {
    pub(super) fn byte_len(&self) -> usize {
        match self {
            Self::Text(s) => s.len(),
            Self::Bytes(b) => b.len(),
        }
    }

    fn as_text_lossy(&self) -> String {
        match self {
            Self::Text(s) => s.clone(),
            Self::Bytes(b) => String::from_utf8_lossy(b).into_owned(),
        }
    }

    fn as_picture_bytes(&self) -> Option<Vec<u8>> {
        static DATA_URI: OnceLock<Regex> = OnceLock::new();
        match self {
            Self::Bytes(b) => Some(b.clone()),
            Self::Text(s) => {
                let re = DATA_URI.get_or_init(|| {
                    Regex::new(r"^data:image/(?:png|jpeg|webp);base64,([A-Za-z0-9+/]+={0,2})$")
                        .expect("img data uri")
                });
                let caps = re.captures(s)?;
                decode_base64_js(&caps[1])
            }
        }
    }
}

pub(super) type ShareFolderFiles = Vec<(String, FolderContent)>;

#[derive(Debug, Clone)]
pub(super) enum ShareFolder {
    Package {
        scope: &'static str,
        document: Value,
    },
    Manifest {
        manifest: Value,
    },
}

pub(super) fn manifest_name(scope: &str) -> &'static str {
    if scope == "bot" {
        MANIFEST_BOT
    } else {
        MANIFEST_DEPARTMENT
    }
}

pub(super) fn is_skill_file_path(path: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re =
        RE.get_or_init(|| Regex::new(r"^skills/([a-z0-9][a-z0-9-]{0,63})/(.+)$").expect("sfp"));
    let Some(caps) = re.captures(path) else {
        return false;
    };
    let rest = &caps[2];
    rest != "SKILL.md" && skill_file_path_problem(rest).is_none()
}

pub(super) fn safe_folder_path(path: &str) -> Option<String> {
    let clean = path.strip_prefix("./").unwrap_or(path);
    if clean.is_empty()
        || clean.len() > 300
        || clean.starts_with('/')
        || clean.contains('\\')
        || clean.contains('\0')
    {
        return None;
    }
    if clean
        .split('/')
        .all(|part| !part.is_empty() && part != "." && part != ".." && !part.starts_with('.'))
    {
        Some(clean.to_owned())
    } else {
        None
    }
}

pub(super) fn is_share_folder_path(path: &str) -> bool {
    static OPENMAUS_JSON: OnceLock<Regex> = OnceLock::new();
    static SKILL_PATH: OnceLock<Regex> = OnceLock::new();
    static PICTURE_PATH: OnceLock<Regex> = OnceLock::new();
    path == MANIFEST_BOT
        || path == MANIFEST_DEPARTMENT
        || path == LEGACY_MARKDOWN
        || path == LEGACY_MANIFEST
        || OPENMAUS_JSON
            .get_or_init(|| Regex::new(r"^[\w.-]+\.openmaus\.json$").expect("omjson"))
            .is_match(path)
        || SKILL_PATH
            .get_or_init(|| {
                Regex::new(r"^skills/([a-z0-9][a-z0-9-]{0,63})/SKILL\.md$").expect("sp")
            })
            .is_match(path)
        || PICTURE_PATH
            .get_or_init(|| {
                Regex::new(r"^avatars/([a-z0-9][a-z0-9_-]{0,63})\.(png|jpg|jpeg|webp)$")
                    .expect("pp")
            })
            .is_match(path)
        || is_skill_file_path(path)
}

fn frontmatter_of(markdown: &str) -> Result<Map<String, Value>, PackageFormatError> {
    if markdown.len() > PACKAGE_MAX_BYTES {
        return Err(PackageFormatError::new(
            PackageErrorCode::TooLarge,
            "This template is larger than 4 MB.",
        ));
    }
    let clean = markdown.strip_prefix('\u{FEFF}').unwrap_or(markdown);
    static FM: OnceLock<Regex> = OnceLock::new();
    let re = FM.get_or_init(|| Regex::new(r"(?s)^---\r?\n(.*?)\r?\n---(?:\r?\n|$)").expect("fm"));
    let Some(caps) = re.captures(clean) else {
        return Err(PackageFormatError::new(
            PackageErrorCode::NotAPackage,
            "This Markdown is missing YAML frontmatter",
        ));
    };
    let parsed = parse_yaml(&caps[1]).map_err(|_| {
        PackageFormatError::new(
            PackageErrorCode::NotAPackage,
            "This Markdown has invalid YAML frontmatter",
        )
    })?;
    let Value::Object(map) = parsed else {
        return Err(PackageFormatError::new(
            PackageErrorCode::NotAPackage,
            "This Markdown is missing its template fields",
        ));
    };
    Ok(map)
}

pub(super) fn named_folder_files(manifest: &str) -> Result<Vec<String>, PackageFormatError> {
    static PICTURE_PATH: OnceLock<Regex> = OnceLock::new();
    let pic_re = PICTURE_PATH.get_or_init(|| {
        Regex::new(r"^avatars/([a-z0-9][a-z0-9_-]{0,63})\.(png|jpg|jpeg|webp)$").expect("pp")
    });
    let metadata = frontmatter_of(manifest)?;
    if metadata.get("botmrr").and_then(Value::as_i64) != Some(BOTMRR_FOLDER_VERSION) {
        return Ok(Vec::new());
    }
    let mut order: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let insert_unique = |seen: &mut HashSet<String>, order: &mut Vec<String>, path: String| {
        if seen.insert(path.clone()) {
            order.push(path);
        }
    };
    if let Some(skills) = metadata.get("skills").and_then(Value::as_array) {
        for name in skills.iter().filter_map(Value::as_str) {
            if is_skill_name(name) {
                insert_unique(&mut seen, &mut order, format!("skills/{name}/SKILL.md"));
            }
        }
    }
    if let Some(agents) = metadata.get("agents").and_then(Value::as_array) {
        for agent in agents {
            let Some(aobj) = agent.as_object() else {
                continue;
            };
            if let Some(skills) = aobj.get("skills").and_then(Value::as_array) {
                for name in skills.iter().filter_map(Value::as_str) {
                    if is_skill_name(name) {
                        insert_unique(&mut seen, &mut order, format!("skills/{name}/SKILL.md"));
                    }
                }
            }
            if let Some(pic) = aobj
                .get("appearance")
                .and_then(|a| a.get("avatar"))
                .and_then(Value::as_str)
                && pic_re.is_match(pic)
            {
                insert_unique(&mut seen, &mut order, pic.to_owned());
            }
        }
    }
    if let Some(listed) = metadata.get("skillFiles").and_then(Value::as_object) {
        for (skill, paths) in listed {
            if !seen.contains(&format!("skills/{skill}/SKILL.md")) {
                continue;
            }
            if let Some(arr) = paths.as_array() {
                for p in arr.iter().filter_map(Value::as_str) {
                    let full = format!("skills/{skill}/{p}");
                    if is_skill_file_path(&full) {
                        insert_unique(&mut seen, &mut order, full);
                    }
                }
            }
        }
    }
    order.truncate(SHARE_FOLDER_MAX_FILES);
    Ok(order)
}

fn normalize_share_folder(
    input: &ShareFolderFiles,
) -> Result<(Vec<String>, HashMap<String, FolderContent>), PackageFormatError> {
    if input.len() > SHARE_FOLDER_MAX_FILES * 4 {
        return Err(PackageFormatError::invalid(
            "This folder has too many files to be a template.",
        ));
    }
    let safe: Vec<(String, &FolderContent)> = input
        .iter()
        .filter_map(|(path, val)| safe_folder_path(path).map(|clean| (clean, val)))
        .collect();
    let at_root = |path: &str| is_share_folder_path(path) && !path.contains('/');
    let mut prefix = String::new();
    if !safe.iter().any(|(p, _)| at_root(p)) {
        let tops: HashSet<&str> = safe
            .iter()
            .filter_map(|(p, _)| p.split('/').next())
            .collect();
        if tops.len() == 1
            && let Some(&top) = tops.iter().next()
            && !top.is_empty()
            && safe
                .iter()
                .any(|(p, _)| p.contains('/') && at_root(&p[top.len() + 1..]))
        {
            prefix = format!("{top}/");
        }
    }
    let inside: Vec<(String, &FolderContent)> = safe
        .into_iter()
        .filter_map(|(path, val)| {
            let inner = path.strip_prefix(&prefix)?;
            is_share_folder_path(inner).then(|| (inner.to_owned(), val))
        })
        .collect();
    let named: HashSet<String> = inside
        .iter()
        .find(|(p, _)| p == MANIFEST_BOT || p == MANIFEST_DEPARTMENT)
        .and_then(|(_, val)| named_folder_files(&val.as_text_lossy()).ok())
        .map(|list| list.into_iter().filter(|p| is_skill_file_path(p)).collect())
        .unwrap_or_default();

    let mut order = Vec::new();
    let mut kept: HashMap<String, FolderContent> = HashMap::new();
    let mut total = 0usize;
    let mut count = 0usize;
    for (inner, val) in inside {
        if is_skill_file_path(&inner) && !named.contains(&inner) {
            continue;
        }
        total += val.byte_len();
        count += 1;
        if count > SHARE_FOLDER_MAX_FILES {
            return Err(PackageFormatError::invalid(
                "This folder has too many files to be a template.",
            ));
        }
        if total > SHARE_FOLDER_MAX_BYTES {
            return Err(PackageFormatError::new(
                PackageErrorCode::TooLarge,
                "This folder is larger than 4 MB.",
            ));
        }
        if !kept.contains_key(&inner) {
            order.push(inner.clone());
        }
        kept.insert(inner, val.clone());
    }
    Ok((order, kept))
}

fn folder_skill_files(
    files: &HashMap<String, FolderContent>,
    name: &str,
    listed: Option<&Value>,
) -> Result<Option<Vec<Value>>, PackageFormatError> {
    let Some(lv) = listed else {
        return Ok(None);
    };
    let Some(arr) = lv.as_array() else {
        return Err(PackageFormatError::invalid(format!(
            "skillFiles for {name} must be a list of paths."
        )));
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(p) = item.as_str() else {
            return Err(PackageFormatError::invalid(format!(
                "skillFiles for {name} must be a list of paths."
            )));
        };
        let key = format!("skills/{name}/{p}");
        let Some(val) = files.get(&key) else {
            return Err(PackageFormatError::invalid(format!(
                "This template names skills/{name}/{}, but the file is missing.",
                slice_utf16(p, 0, 120)
            )));
        };
        out.push(json!({ "path": p, "content": val.as_text_lossy() }));
    }
    Ok(Some(out))
}

fn folder_skill(
    files: &HashMap<String, FolderContent>,
    name_val: &Value,
    listed: Option<&Value>,
) -> Result<Value, PackageFormatError> {
    let Some(name) = name_val.as_str() else {
        let shown = name_val.to_string();
        return Err(PackageFormatError::invalid(format!(
            "A skill name in this template is not valid: {}",
            slice_utf16(&shown, 0, 80)
        )));
    };
    if !is_skill_name(name) {
        return Err(PackageFormatError::invalid(format!(
            "A skill name in this template is not valid: {}",
            slice_utf16(name, 0, 80)
        )));
    }
    let key = format!("skills/{name}/SKILL.md");
    let Some(raw) = files.get(&key) else {
        return Err(PackageFormatError::invalid(format!(
            "This template names the skill {name}, but skills/{name}/SKILL.md is missing."
        )));
    };
    let text = raw.as_text_lossy();
    if text.len() > SKILL_FILE_MAX_BYTES {
        return Err(PackageFormatError::new(
            PackageErrorCode::TooLarge,
            format!("skills/{name}/SKILL.md is larger than 256 KB."),
        ));
    }
    let parsed = parse_skill_md(&text)
        .map_err(|e| PackageFormatError::invalid(format!("skills/{name}/SKILL.md: {e}")))?;
    if parsed.name != name {
        return Err(PackageFormatError::invalid(format!(
            "skills/{name}/SKILL.md is named {} inside.",
            parsed.name
        )));
    }
    let beside = folder_skill_files(files, name, listed)?;
    let mut out = Map::new();
    out.insert("name".into(), json!(name));
    out.insert("description".into(), json!(parsed.description));
    out.insert("instructions".into(), json!(text));
    if let Some(lic) = parsed.license {
        out.insert("license".into(), json!(lic));
    }
    if let Some(compat) = parsed.compatibility {
        out.insert("compatibility".into(), json!(compat));
    }
    if let Some(b) = beside
        && !b.is_empty()
    {
        out.insert("files".into(), Value::Array(b));
    }
    Ok(Value::Object(out))
}

fn folder_picture(
    files: &HashMap<String, FolderContent>,
    value: &Value,
    crop: Option<&Value>,
) -> Result<Value, PackageFormatError> {
    static PICTURE_PATH: OnceLock<Regex> = OnceLock::new();
    let Some(path) = value.as_str() else {
        return Ok(value.clone());
    };
    let re = PICTURE_PATH.get_or_init(|| {
        Regex::new(r"^avatars/([a-z0-9][a-z0-9_-]{0,63})\.(png|jpg|jpeg|webp)$").expect("pp")
    });
    let Some(caps) = re.captures(path) else {
        return Err(PackageFormatError::invalid(format!(
            "A picture in this template must be avatars/<name>.png, .jpg or .webp: {}",
            slice_utf16(path, 0, 80)
        )));
    };
    let Some(raw) = files.get(path) else {
        return Err(PackageFormatError::invalid(format!(
            "This template names the picture {path}, but the file is missing."
        )));
    };
    let Some(bytes) = raw.as_picture_bytes() else {
        return Err(PackageFormatError::invalid(format!(
            "{path} could not be read as a picture."
        )));
    };
    if bytes.len() > AVATAR_MAX_BYTES {
        return Err(PackageFormatError::new(
            PackageErrorCode::TooLarge,
            format!("{path} is larger than 64 KB."),
        ));
    }
    let mime = match &caps[2] {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "image/png",
    };
    let crop_str = match crop.and_then(Value::as_str) {
        Some("rounded") => "rounded",
        Some("square") => "square",
        _ => "circle",
    };
    Ok(json!({
        "mime": mime,
        "data": BASE64.encode(&bytes),
        "crop": crop_str,
    }))
}

fn package_from_folder(
    mut metadata: Map<String, Value>,
    files: &HashMap<String, FolderContent>,
) -> Result<Value, PackageFormatError> {
    metadata.remove("botmrr");
    let skill_names = metadata.remove("skills");
    let skill_files = metadata.remove("skillFiles");
    let listed_files = skill_files.as_ref().and_then(Value::as_object);

    let agents = metadata
        .get("agents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut named: Vec<Value> = Vec::new();
    let mut seen_str = HashSet::new();
    let mut push_named = |v: &Value| {
        if let Some(s) = v.as_str() {
            if seen_str.insert(s.to_owned()) {
                named.push(v.clone());
            }
        } else {
            named.push(v.clone());
        }
    };
    if let Some(arr) = skill_names.as_ref().and_then(Value::as_array) {
        for v in arr {
            push_named(v);
        }
    }
    for agent in &agents {
        if let Some(arr) = agent.get("skills").and_then(Value::as_array) {
            for v in arr {
                push_named(v);
            }
        }
    }

    let mut entries = Vec::with_capacity(named.len());
    for name_val in &named {
        let listed = name_val
            .as_str()
            .and_then(|s| listed_files.and_then(|lf| lf.get(s)));
        entries.push(folder_skill(files, name_val, listed)?);
    }

    let mut with_pictures = Vec::with_capacity(agents.len());
    for raw in agents {
        let Value::Object(mut aobj) = raw else {
            with_pictures.push(raw);
            continue;
        };
        if let Some(Value::Object(mut look)) = aobj.remove("appearance") {
            if let Some(av) = look.remove("avatar") {
                let crop = look.remove("avatarCrop");
                let pic = folder_picture(files, &av, crop.as_ref())?;
                look.insert("avatar".into(), pic);
            }
            aobj.insert("appearance".into(), Value::Object(look));
        }
        with_pictures.push(Value::Object(aobj));
    }

    metadata.insert("agents".into(), Value::Array(with_pictures));
    if !entries.is_empty() {
        metadata.insert("skills".into(), json!({ "version": 1, "entries": entries }));
    }
    let version = package_version_for(&metadata);
    Ok(json!({
        "format": PACKAGE_FORMAT,
        "version": version,
        "package": Value::Object(metadata),
    }))
}

pub(super) fn read_share_folder(
    input: &ShareFolderFiles,
) -> Result<ShareFolder, PackageFormatError> {
    let (order, files) = normalize_share_folder(input)?;
    let bot = files.get(MANIFEST_BOT).map(FolderContent::as_text_lossy);
    let team = files
        .get(MANIFEST_DEPARTMENT)
        .map(FolderContent::as_text_lossy);
    if bot.is_some() && team.is_some() {
        return Err(PackageFormatError::invalid(
            "A template folder holds bot.md or team.md, not both.",
        ));
    }
    if let Some(manifest) = bot.as_deref().or(team.as_deref()) {
        let scope = if bot.is_some() { "bot" } else { "department" };
        let metadata = frontmatter_of(manifest)?;
        let botmrr = metadata.get("botmrr").and_then(Value::as_i64);
        if botmrr == Some(1) {
            return Ok(ShareFolder::Package {
                scope,
                document: parse_package_document(&Value::String(manifest.to_owned()), true)?,
            });
        }
        if botmrr != Some(BOTMRR_FOLDER_VERSION) {
            return Err(PackageFormatError::new(
                PackageErrorCode::UnsupportedVersion,
                "This template was made by a newer MausBot. Update the app, then import it again.",
            ));
        }
        let raw_pkg = package_from_folder(metadata, &files)?;
        return Ok(ShareFolder::Package {
            scope,
            document: parse_package_document(&raw_pkg, true)?,
        });
    }
    if let Some(legacy) = files.get(LEGACY_MARKDOWN).map(FolderContent::as_text_lossy) {
        return Ok(ShareFolder::Package {
            scope: "department",
            document: parse_package_document(&Value::String(legacy), true)?,
        });
    }
    if let Some(json_name) = order
        .iter()
        .find(|p| p.as_str() == LEGACY_MANIFEST || p.ends_with(".openmaus.json"))
    {
        let raw_text = files[json_name].as_text_lossy();
        let value: Value = serde_json::from_str(&raw_text).map_err(|_| {
            PackageFormatError::new(
                PackageErrorCode::NotAPackage,
                format!("{json_name} is not valid JSON."),
            )
        })?;
        let is_pkg = value
            .as_object()
            .is_some_and(|m| m.get("format").and_then(Value::as_str) == Some(PACKAGE_FORMAT));
        return if is_pkg {
            Ok(ShareFolder::Package {
                scope: "department",
                document: parse_package_document(&value, true)?,
            })
        } else {
            Ok(ShareFolder::Manifest { manifest: value })
        };
    }
    Err(PackageFormatError::new(
        PackageErrorCode::NotAPackage,
        "This folder has no bot.md or team.md.",
    ))
}

fn bullet(lines: &[String], none: &str) -> String {
    if lines.is_empty() {
        none.to_owned()
    } else {
        lines
            .iter()
            .map(|l| format!("- {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn readable_body(doc: &Value, scope: &str) -> String {
    let pkg = doc.get("package").and_then(Value::as_object);
    let agents = pkg
        .and_then(|p| p.get("agents"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let leader_key = pkg
        .and_then(|p| p.get("team"))
        .and_then(|t| t.get("leader"))
        .and_then(Value::as_str);
    let leader_name = leader_key.and_then(|lk| {
        agents
            .iter()
            .find(|a| a.get("key").and_then(Value::as_str) == Some(lk))
            .and_then(|a| a.get("name").and_then(Value::as_str))
    });

    let bots_md: Vec<String> = agents
        .iter()
        .map(|a| {
            let name = a.get("name").and_then(Value::as_str).unwrap_or("");
            let title = a.get("title").and_then(Value::as_str).unwrap_or("");
            let mut parts = vec![if !title.is_empty() {
                format!("### {name} ({title})")
            } else {
                format!("### {name}")
            }];
            if let Some(d) = a.get("description").and_then(Value::as_str)
                && !d.is_empty()
            {
                parts.push(d.to_owned());
            }
            if let Some(s) = a.get("soul").and_then(Value::as_str)
                && !s.is_empty()
            {
                parts.push(s.to_owned());
            }
            if let Some(sk) = a.get("skills").and_then(Value::as_array)
                && !sk.is_empty()
            {
                let names: Vec<&str> = sk.iter().filter_map(Value::as_str).collect();
                parts.push(format!("Skills: {}", names.join(", ")));
            }
            parts.join("\n\n")
        })
        .collect();

    let outcomes: Vec<String> = pkg
        .and_then(|p| p.get("outcomes"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let apps: Vec<String> = pkg
        .and_then(|p| p.get("requirements"))
        .and_then(|r| r.get("apps"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|app| {
                    format!(
                        "{}: {}",
                        app.get("label").and_then(Value::as_str).unwrap_or(""),
                        app.get("reason").and_then(Value::as_str).unwrap_or("")
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let routines: Vec<String> = pkg
        .and_then(|p| p.get("routines"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|r| {
                    let rname = r.get("name").and_then(Value::as_str).unwrap_or("");
                    let prompt = r.get("prompt").and_then(Value::as_str).unwrap_or("");
                    let first = prompt.split('\n').next().unwrap_or("");
                    format!(
                        "{rname} (paused until you turn it on): {}",
                        slice_utf16(first, 0, 200)
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    let pkg_name = pkg
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let tagline = pkg
        .and_then(|p| p.get("tagline"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let summary = pkg
        .and_then(|p| p.get("summary"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut sections = vec![
        format!("# {pkg_name}"),
        tagline.to_owned(),
        "## Activation".to_owned(),
        format!(
            "Add this {} in MausBot with + → Import… and this folder's link, or give this file and its skills folder to any AI agent and ask it to work as {}.",
            if scope == "bot" { "bot" } else { "department" },
            if scope == "bot" {
                "this bot"
            } else {
                "these bots"
            }
        ),
        "## Mission".to_owned(),
        summary.to_owned(),
    ];
    if let Some(brief) = pkg
        .and_then(|p| p.get("team"))
        .and_then(|t| t.get("brief"))
        .and_then(Value::as_str)
        && !brief.is_empty()
    {
        sections.push("### Department brief".to_owned());
        sections.push(brief.to_owned());
    }
    sections.push("## Outcomes".to_owned());
    sections.push(bullet(&outcomes, "None listed."));
    sections.push("## Connections".to_owned());
    sections.push(bullet(
        &apps,
        "None. Each person connects their own accounts.",
    ));
    sections.push("## Team".to_owned());
    sections.push(bots_md.join("\n\n"));
    sections.push("## Chief of Staff".to_owned());
    sections.push(leader_name.unwrap_or("None.").to_owned());
    sections.push("## Routines".to_owned());
    sections.push(bullet(&routines, "None."));
    sections.push("## Completion rule".to_owned());
    sections.push("Nothing here holds chats, memory, keys or passwords. Routines arrive paused, and each app is connected with the person's own account.".to_owned());
    sections.join("\n\n")
}

/// `writeShareFolder` (`shared/share-folder.ts:284-306`).
pub(super) fn write_share_folder(doc: &Value, scope: &str) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let pkg = doc
        .get("package")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let agents_raw = pkg
        .get("agents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut agents = Vec::with_capacity(agents_raw.len());
    for agent_val in agents_raw {
        let Value::Object(mut aobj) = agent_val else {
            agents.push(agent_val);
            continue;
        };
        let akey = aobj
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or("bot")
            .to_owned();
        if let Some(Value::Object(look)) = aobj.get_mut("appearance")
            && look.get("avatar").and_then(Value::as_object).is_some()
            && let Some(Value::Object(av)) = look.remove("avatar")
            && let (Some(mime), Some(data)) = (
                av.get("mime").and_then(Value::as_str),
                av.get("data").and_then(Value::as_str),
            )
        {
            let ext = match mime {
                "image/jpeg" => "jpg",
                "image/webp" => "webp",
                _ => "png",
            };
            let path = format!("avatars/{akey}.{ext}");
            if let Some(bytes) = decode_base64_js(data) {
                files.push((path.clone(), bytes));
            }
            look.insert("avatar".into(), json!(path));
            if let Some(crop) = av.get("crop").and_then(Value::as_str)
                && crop != "circle"
            {
                look.insert("avatarCrop".into(), json!(crop));
            }
        }
        agents.push(Value::Object(aobj));
    }

    let mut skill_names: Vec<Value> = Vec::new();
    let mut skill_files_map = Map::new();
    if let Some(entries) = pkg
        .get("skills")
        .and_then(|s| s.get("entries"))
        .and_then(Value::as_array)
    {
        for sk in entries {
            let sname = sk.get("name").and_then(Value::as_str).unwrap_or("");
            let instr = sk.get("instructions").and_then(Value::as_str).unwrap_or("");
            skill_names.push(json!(sname));
            files.push((
                format!("skills/{sname}/SKILL.md"),
                instr.as_bytes().to_vec(),
            ));
            if let Some(sfiles) = sk.get("files").and_then(Value::as_array)
                && !sfiles.is_empty()
            {
                let mut paths = Vec::with_capacity(sfiles.len());
                for f in sfiles {
                    let fp = f.get("path").and_then(Value::as_str).unwrap_or("");
                    let fc = f.get("content").and_then(Value::as_str).unwrap_or("");
                    files.push((format!("skills/{sname}/{fp}"), fc.as_bytes().to_vec()));
                    paths.push(json!(fp));
                }
                skill_files_map.insert(sname.to_owned(), Value::Array(paths));
            }
        }
    }

    let mut metadata = Map::new();
    metadata.insert("botmrr".into(), json!(BOTMRR_FOLDER_VERSION));
    for (k, v) in pkg {
        if k == "skills" || k == "agents" {
            continue;
        }
        metadata.insert(k, v);
    }
    metadata.insert("agents".into(), Value::Array(agents));
    if !skill_names.is_empty() {
        metadata.insert("skills".into(), Value::Array(skill_names));
    }
    if !skill_files_map.is_empty() {
        metadata.insert("skillFiles".into(), Value::Object(skill_files_map));
    }

    let yaml_text = stringify_yaml(&Value::Object(metadata));
    let body = readable_body(doc, scope);
    let md = format!("---\n{}\n---\n\n{body}\n", yaml_text.trim_end());
    files.push((manifest_name(scope).to_owned(), md.into_bytes()));
    files
}

// ---- Disk folder I/O (`readFolderFromDisk`, `writeFolder` in `server/share.ts`) --------------

pub(super) fn path_inside(root: &Path, candidate: &Path) -> bool {
    candidate.strip_prefix(root).is_ok()
}

pub(super) struct DiskFolderError {
    pub(super) status: u16,
    pub(super) message: String,
}

pub(super) fn read_folder_from_disk(chosen: &str) -> Result<ShareFolderFiles, DiskFolderError> {
    let root = fs::canonicalize(chosen).map_err(|_| DiskFolderError {
        status: 404,
        message: "That folder can't be opened.".to_owned(),
    })?;
    let meta = fs::symlink_metadata(&root).map_err(|_| DiskFolderError {
        status: 404,
        message: "That folder can't be opened.".to_owned(),
    })?;
    if !meta.is_dir() {
        return Err(DiskFolderError {
            status: 400,
            message: "Choose a folder, not a file.".to_owned(),
        });
    }

    struct DiskCollector {
        root: PathBuf,
        files: ShareFolderFiles,
        file_map: HashMap<String, String>,
        total: usize,
        count: usize,
    }

    impl DiskCollector {
        fn join_rel(prefix: &str, tail: &str) -> String {
            if prefix.is_empty() {
                tail.to_owned()
            } else {
                format!("{prefix}/{tail}")
            }
        }

        fn dir_for(&self, rel: &str) -> PathBuf {
            if rel.is_empty() {
                self.root.clone()
            } else {
                let mut d = self.root.clone();
                for s in rel.split('/') {
                    d.push(s);
                }
                d
            }
        }

        fn list_dirs(&self, rel: &str) -> Vec<String> {
            let Ok(rd) = fs::read_dir(self.dir_for(rel)) else {
                return Vec::new();
            };
            rd.flatten()
                .filter_map(|e| {
                    let ft = e.file_type().ok()?;
                    let name = e.file_name().to_str()?.to_owned();
                    (ft.is_dir() && !name.starts_with('.')).then_some(name)
                })
                .collect()
        }

        fn list_files(&self, rel: &str) -> Vec<String> {
            let Ok(rd) = fs::read_dir(self.dir_for(rel)) else {
                return Vec::new();
            };
            rd.flatten()
                .filter_map(|e| {
                    let ft = e.file_type().ok()?;
                    let name = e.file_name().to_str()?.to_owned();
                    ft.is_file().then_some(name)
                })
                .collect()
        }

        fn take(&mut self, rel: &str) -> Result<(), DiskFolderError> {
            let mut full = self.root.clone();
            for seg in rel.split('/') {
                if !seg.is_empty() {
                    full.push(seg);
                }
            }
            let Ok(stat) = fs::symlink_metadata(&full) else {
                return Ok(());
            };
            if !stat.is_file() {
                return Ok(());
            }
            let Ok(real) = fs::canonicalize(&full) else {
                return Ok(());
            };
            if !path_inside(&self.root, &real) {
                return Ok(());
            }
            self.count += 1;
            if self.count > SHARE_FOLDER_MAX_FILES {
                return Err(DiskFolderError {
                    status: 400,
                    message: "This folder has too many files to be a template.".to_owned(),
                });
            }
            self.total = self.total.saturating_add(stat.len() as usize);
            if self.total > SHARE_FOLDER_MAX_BYTES {
                return Err(DiskFolderError {
                    status: 413,
                    message: "This folder is larger than 4 MB.".to_owned(),
                });
            }
            let bytes = fs::read(&full).map_err(|_| DiskFolderError {
                status: 404,
                message: "That folder can't be opened.".to_owned(),
            })?;
            let norm = rel.to_owned();
            if norm.ends_with(".md") || norm.ends_with(".json") {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                self.file_map.insert(norm.clone(), text.clone());
                self.files.push((norm, FolderContent::Text(text)));
            } else {
                self.files.push((norm, FolderContent::Bytes(bytes)));
            }
            Ok(())
        }

        fn collect(&mut self, prefix: &str) -> Result<(), DiskFolderError> {
            for name in self.list_files(prefix) {
                if is_share_folder_path(&name) {
                    self.take(&Self::join_rel(prefix, &name))?;
                }
            }
            let dirs = self.list_dirs(prefix);
            if dirs.iter().any(|d| d == "skills") {
                let skills_rel = Self::join_rel(prefix, "skills");
                for skill in self
                    .list_dirs(&skills_rel)
                    .into_iter()
                    .take(SHARE_FOLDER_MAX_FILES)
                {
                    let check = format!("skills/{skill}/SKILL.md");
                    if is_share_folder_path(&check) {
                        self.take(&Self::join_rel(prefix, &check))?;
                    }
                }
            }
            if dirs.iter().any(|d| d == "avatars") {
                let av_rel = Self::join_rel(prefix, "avatars");
                for name in self
                    .list_files(&av_rel)
                    .into_iter()
                    .take(SHARE_FOLDER_MAX_FILES)
                {
                    let check = format!("avatars/{name}");
                    if is_share_folder_path(&check) {
                        self.take(&Self::join_rel(prefix, &check))?;
                    }
                }
            }
            let manifest = [MANIFEST_BOT, MANIFEST_DEPARTMENT]
                .iter()
                .find_map(|m| self.file_map.get(&Self::join_rel(prefix, m)).cloned());
            if let Some(m_text) = manifest
                && let Ok(named) = named_folder_files(&m_text)
            {
                for p in named {
                    if is_skill_file_path(&p) {
                        self.take(&Self::join_rel(prefix, &p))?;
                    }
                }
            }
            Ok(())
        }
    }

    let mut collector = DiskCollector {
        root,
        files: Vec::new(),
        file_map: HashMap::new(),
        total: 0,
        count: 0,
    };

    collector.collect("")?;
    if !collector.files.iter().any(|(p, _)| !p.contains('/')) {
        let below: Vec<String> = collector
            .list_dirs("")
            .into_iter()
            .filter(|n| n != "skills" && n != "avatars")
            .collect();
        if below.len() == 1 {
            collector.collect(&below[0])?;
        }
    }
    Ok(collector.files)
}

pub(super) fn write_folder(dir: &Path, files: &[(String, Vec<u8>)]) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    for (rel, data) in files {
        let mut target = PathBuf::from(dir);
        for seg in rel.split('/') {
            target.push(seg);
        }
        if !path_inside(dir, &target) {
            continue;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::write(&target, data).map_err(|e| e.to_string())?;
    }
    Ok(())
}
