//! Template sharing host (`server/share.ts`, `server/share-publish.ts`, `server/share-github.ts`,
//! `server/share-github-repo.ts`, `server/team-library.ts` URL checks, `server/skill-export.ts`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::js::{Obj, get_str, now_ms, slice_utf16, trim, truthy, utf16_len};
use crate::section_context::read_section_context;
use crate::skills::{
    library_skill_opt_outs, list_library_skills, list_skills, read_bot_skill_side_files,
    read_library_skill_file, read_skill_file,
};
use crate::store::write_atomic_mode;
use crate::turn::App;
use crate::workspace::workspace_dir;

use super::folder::{
    ShareFolder, path_inside, read_folder_from_disk, read_share_folder, write_folder,
    write_share_folder,
};
use super::package::{
    ExportSkip, ExportableSkill, TeamExportInput, admit_skill_files, create_team_package_export,
    manifest_details, package_details, package_secret_findings, parse_package_document,
    parse_team_manifest, redact_package_secrets, skill_file_refusal_words, slug_of,
    without_skill_files,
};

const PRODUCT_NAME: &str = "MausBot";
const COMMUNITY_MAX_FILES: usize = 200;
const COMMUNITY_MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
pub(super) struct ShareError {
    pub(super) status: u16,
    pub(super) message: String,
}

impl ShareError {
    pub(super) fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

pub(super) fn is_hex16(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn plain_tagline(scope: &str) -> String {
    format!(
        "A {} shared from {PRODUCT_NAME}.",
        if scope == "bot" { "bot" } else { "department" }
    )
}

fn plain_summary(scope: &str) -> String {
    if scope == "bot" {
        format!(
            "Shared from {PRODUCT_NAME}. The bot arrives as a new copy with its skills and routines; routines start paused and chat history never travels."
        )
    } else {
        format!(
            "Shared from {PRODUCT_NAME}. Its bots, skills, group chats and routines arrive as new copies; routines start paused and chat history never travels."
        )
    }
}

fn skip_words(skip: &ExportSkip) -> String {
    let reason = match skip.reason {
        "picture_too_large" => "a picture over 64 KB",
        "picture_invalid" => "a picture that couldn't be read",
        "files_not_shared" => "files attached to a routine",
        "lead_not_in_group_chat" => "a group chat goal whose lead isn't in the chat",
        "skill_changed" => "a skill that changed while it was being shared",
        "skill_conflict" => "a skill two bots have in different versions",
        "bot_skill_limit" => "skills past a bot's limit",
        "team_skill_limit" => "skills past the department's limit",
        _ => "an item that can't be shared",
    };
    format!("{reason} ({})", skip.part)
}

fn first_line(text: Option<&str>, max: usize) -> String {
    let line = text
        .unwrap_or("")
        .split('\n')
        .map(|part| trim(part.strip_suffix('\r').unwrap_or(part)))
        .find(|part| !part.is_empty())
        .unwrap_or("");
    if utf16_len(line) > max {
        format!(
            "{}…",
            slice_utf16(line, 0, max.saturating_sub(1)).trim_end()
        )
    } else {
        line.to_owned()
    }
}

#[derive(Debug, Clone)]
pub(super) struct TemplateRecord {
    pub(super) id: String,
    pub(super) scope: String,
    pub(super) bot_id: Option<String>,
    pub(super) section: Option<String>,
    pub(super) dir: String,
    pub(super) slug: String,
    pub(super) status: String,
    pub(super) link: Option<String>,
    pub(super) pr_url: Option<String>,
    pub(super) error: Option<String>,
    pub(super) redacted: usize,
    pub(super) skipped: Vec<String>,
    pub(super) avatars: Vec<Value>,
    pub(super) cards: Vec<(String, String)>,
    pub(super) updated_at: i64,
}

impl TemplateRecord {
    fn from_value(val: &Value) -> Option<Self> {
        let obj = val.as_object()?;
        let id = obj.get("id").and_then(Value::as_str)?;
        if !is_hex16(id) {
            return None;
        }
        let scope = obj.get("scope").and_then(Value::as_str)?;
        if !matches!(scope, "bot" | "department") {
            return None;
        }
        let dir = obj.get("dir").and_then(Value::as_str)?.to_owned();
        let slug = obj.get("slug").and_then(Value::as_str)?.to_owned();
        let status = obj.get("status").and_then(Value::as_str)?;
        if !matches!(
            status,
            "draft" | "publishing" | "published" | "failed" | "gone"
        ) {
            return None;
        }
        let redacted = obj.get("redacted").and_then(Value::as_u64)? as usize;
        let skipped = obj
            .get("skipped")
            .and_then(Value::as_array)?
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()?;
        let avatars = obj.get("avatars").and_then(Value::as_array)?.clone();
        let cards = obj
            .get("cards")
            .and_then(Value::as_array)?
            .iter()
            .map(|c| {
                Some((
                    c.get("threadId").and_then(Value::as_str)?.to_owned(),
                    c.get("messageId").and_then(Value::as_str)?.to_owned(),
                ))
            })
            .collect::<Option<Vec<_>>>()?;
        let updated_at = obj.get("updatedAt").and_then(Value::as_i64).or_else(|| {
            obj.get("updatedAt")
                .and_then(Value::as_f64)
                .map(|f| f as i64)
        })?;
        Some(Self {
            id: id.to_owned(),
            scope: scope.to_owned(),
            bot_id: obj.get("botId").and_then(Value::as_str).map(str::to_owned),
            section: obj
                .get("section")
                .and_then(Value::as_str)
                .map(str::to_owned),
            dir,
            slug,
            status: status.to_owned(),
            link: obj.get("link").and_then(Value::as_str).map(str::to_owned),
            pr_url: obj.get("prUrl").and_then(Value::as_str).map(str::to_owned),
            error: obj.get("error").and_then(Value::as_str).map(str::to_owned),
            redacted,
            skipped,
            avatars,
            cards,
            updated_at,
        })
    }

    fn to_value(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("id".into(), json!(self.id));
        obj.insert("scope".into(), json!(self.scope));
        if let Some(ref b) = self.bot_id {
            obj.insert("botId".into(), json!(b));
        }
        if let Some(ref s) = self.section {
            obj.insert("section".into(), json!(s));
        }
        obj.insert("dir".into(), json!(self.dir));
        obj.insert("slug".into(), json!(self.slug));
        obj.insert("status".into(), json!(self.status));
        if let Some(ref l) = self.link {
            obj.insert("link".into(), json!(l));
        }
        if let Some(ref p) = self.pr_url {
            obj.insert("prUrl".into(), json!(p));
        }
        if let Some(ref e) = self.error {
            obj.insert("error".into(), json!(e));
        }
        obj.insert("redacted".into(), json!(self.redacted));
        obj.insert("skipped".into(), json!(self.skipped));
        obj.insert("avatars".into(), Value::Array(self.avatars.clone()));
        let cards: Vec<Value> = self
            .cards
            .iter()
            .map(|(t, m)| json!({ "threadId": t, "messageId": m }))
            .collect();
        obj.insert("cards".into(), Value::Array(cards));
        obj.insert("updatedAt".into(), json!(self.updated_at));
        Value::Object(obj)
    }
}

/// Process-local lock serializing `templates.json` mutations per server process.
fn share_io_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn templates_file(data_dir: &Path) -> PathBuf {
    data_dir.join("share").join("templates.json")
}

fn load_records(data_dir: &Path) -> Vec<TemplateRecord> {
    let Ok(text) = fs::read_to_string(templates_file(data_dir)) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    val.get("templates")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(TemplateRecord::from_value).collect())
        .unwrap_or_default()
}

fn save_records(data_dir: &Path, records: &[TemplateRecord]) -> Result<(), ShareError> {
    let values: Vec<Value> = records.iter().map(TemplateRecord::to_value).collect();
    let body = serde_json::to_string(&json!({ "version": 1, "templates": values }))
        .map_err(|e| ShareError::new(500, e.to_string()))?;
    write_atomic_mode(&templates_file(data_dir), &body, 0o600).map_err(|e| ShareError::new(500, e))
}

fn own_folder(data_dir: &Path, record: &TemplateRecord) -> bool {
    let dir = Path::new(&record.dir);
    if path_inside(&data_dir.join("share"), dir) {
        return true;
    }
    if let Some(ref bot_id) = record.bot_id {
        return path_inside(&workspace_dir(data_dir, bot_id).join("templates"), dir);
    }
    false
}

fn card_of(record: &TemplateRecord, document: Option<&Value>) -> Value {
    let pkg = document.and_then(|d| d.get("package"));
    let fallback = matches!(record.status.as_str(), "draft" | "failed").then_some("unavailable");
    let pkg_name = pkg
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .unwrap_or(&record.slug);
    let plain_tag = plain_tagline(&record.scope);
    let tagline = pkg
        .and_then(|p| p.get("tagline"))
        .and_then(Value::as_str)
        .filter(|t| *t != plain_tag)
        .unwrap_or("");
    let bots_count = pkg
        .and_then(|p| p.get("agents"))
        .and_then(Value::as_array)
        .map_or(record.avatars.len(), Vec::len);
    let skills_count = pkg
        .and_then(|p| p.get("skills"))
        .and_then(|s| s.get("entries"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let routines_count = pkg
        .and_then(|p| p.get("routines"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let apps_count = pkg
        .and_then(|p| p.get("requirements"))
        .and_then(|r| r.get("apps"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);

    let mut out = Map::new();
    out.insert("id".into(), json!(record.id));
    out.insert("scope".into(), json!(record.scope));
    out.insert("name".into(), json!(pkg_name));
    out.insert("tagline".into(), json!(tagline));
    out.insert("avatars".into(), Value::Array(record.avatars.clone()));
    out.insert(
        "counts".into(),
        json!({
            "bots": bots_count,
            "skills": skills_count,
            "routines": routines_count,
            "apps": apps_count,
        }),
    );
    out.insert("redacted".into(), json!(record.redacted));
    out.insert("skipped".into(), json!(record.skipped));
    out.insert("status".into(), json!(record.status));
    if let Some(ref l) = record.link {
        out.insert("link".into(), json!(l));
    }
    if let Some(ref p) = record.pr_url {
        out.insert("prUrl".into(), json!(p));
    }
    if let Some(ref e) = record.error {
        out.insert("error".into(), json!(e));
    }
    if let Some(fb) = fallback {
        out.insert("fallback".into(), json!(fb));
    }
    Value::Object(out)
}

fn card_text(card: &Value) -> String {
    let status = card.get("status").and_then(Value::as_str).unwrap_or("");
    let name = card.get("name").and_then(Value::as_str).unwrap_or("");
    if status == "gone" {
        return format!("Deleted the template of {name}.");
    }
    if status == "published"
        && let Some(link) = card.get("link").and_then(Value::as_str)
    {
        return format!("Published the template of {name}: {link}");
    }
    if status == "failed" {
        let err = card.get("error").and_then(Value::as_str).unwrap_or("");
        return format!("Couldn't publish the template of {name}. {err}")
            .trim()
            .to_owned();
    }
    format!("Made a shareable template of {name}. It holds no chats, memory or keys.")
}

fn folder_package(dir: &str, scope: &str) -> Result<Value, ShareError> {
    let disk_files = read_folder_from_disk(dir).map_err(|_| {
        ShareError::new(
            410,
            "This template's folder is gone. Make the template again.",
        )
    })?;
    let folder =
        read_share_folder(&disk_files).map_err(|e| ShareError::new(e.status(), e.message))?;
    let ShareFolder::Package {
        scope: got_scope,
        document,
    } = folder
    else {
        return Err(ShareError::new(
            400,
            format!(
                "This template's folder no longer holds its {}.",
                if scope == "bot" { "bot.md" } else { "team.md" }
            ),
        ));
    };
    if got_scope != scope {
        return Err(ShareError::new(
            400,
            format!(
                "This template's folder no longer holds its {}.",
                if scope == "bot" { "bot.md" } else { "team.md" }
            ),
        ));
    }
    let secrets = package_secret_findings(&document);
    if let Some(first) = secrets.first() {
        return Err(ShareError::new(
            400,
            format!(
                "Something in {first} looks like a key or password. Remove it from the template, then try again."
            ),
        ));
    }
    Ok(document)
}

fn template_document(
    document: &Value,
    bots: &[Obj],
    bot_keys: &HashMap<String, String>,
) -> Result<(Value, usize), ShareError> {
    let mut doc = document.clone();
    let Some(pkg) = doc.get_mut("package").and_then(Value::as_object_mut) else {
        return Err(ShareError::new(400, "Invalid package"));
    };
    let mut apps: Vec<Value> = pkg
        .get("requirements")
        .and_then(|r| r.get("apps"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut slugs: HashSet<String> = apps
        .iter()
        .filter_map(|a| a.get("slug").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let uses = |bot: &Obj| -> Vec<String> {
        let mut out = Vec::new();
        if let Some(arr) = bot.get("mcpServers").and_then(Value::as_array) {
            for v in arr.iter().filter_map(Value::as_str) {
                out.push(v.to_owned());
            }
        }
        if let Some(map) = bot.get("connectorTools").and_then(Value::as_object) {
            for k in map.keys() {
                out.push(k.clone());
            }
        }
        out
    };
    for bot in bots {
        for name in uses(bot) {
            let slug = slice_utf16(&slug_of(&name, "template"), 0, 64);
            if slugs.contains(&slug) || apps.len() >= 30 {
                continue;
            }
            slugs.insert(slug.clone());
            let users: Vec<&str> = bots
                .iter()
                .filter(|each| uses(each).iter().any(|u| u == &name))
                .filter_map(|each| get_str(each, "name"))
                .collect();
            let mut label = String::new();
            let mut chars = name.chars();
            if let Some(first) = chars.next() {
                label.extend(first.to_uppercase());
                label.push_str(chars.as_str());
            }
            apps.push(json!({
                "slug": slug,
                "label": slice_utf16(&label, 0, 100),
                "reason": slice_utf16(&format!("Used by {}", users.join(", ")), 0, 240),
                "optional": true,
            }));
        }
    }
    if let Some(req) = pkg.get_mut("requirements").and_then(Value::as_object_mut) {
        req.insert("apps".into(), Value::Array(apps));
    }
    pkg.remove("connections");

    let key_to_bot: HashMap<&str, &Obj> = bot_keys
        .iter()
        .filter_map(|(id, key)| {
            bots.iter()
                .find(|b| get_str(b, "id") == Some(id.as_str()))
                .map(|b| (key.as_str(), b))
        })
        .collect();
    if let Some(agents) = pkg.get_mut("agents").and_then(Value::as_array_mut) {
        for agent in agents {
            let Some(aobj) = agent.as_object_mut() else {
                continue;
            };
            aobj.remove("connections");
            aobj.remove("seed");
            aobj.remove("approval");
            let akey = aobj.get("key").and_then(Value::as_str).unwrap_or("");
            if let Some(bot) = key_to_bot.get(akey)
                && let Some(off) = bot.get("toolsOff").and_then(Value::as_array)
                && !off.is_empty()
            {
                aobj.insert("tools".into(), json!({ "off": off }));
            }
        }
    }
    if let Some(routines) = pkg.get_mut("routines").and_then(Value::as_array_mut) {
        for r in routines {
            if let Some(robj) = r.as_object_mut() {
                robj.insert("enabledAfterInstall".into(), Value::Bool(false));
            }
        }
    }
    let (redacted_doc, redacted) = redact_package_secrets(&doc);
    let parsed = parse_package_document(&redacted_doc, true)
        .map_err(|e| ShareError::new(e.status(), e.message))?;
    Ok((parsed, redacted.len()))
}

fn read_routines_from_disk(data_dir: &Path) -> Vec<Value> {
    let Ok(text) = fs::read_to_string(data_dir.join("routines.json")) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    if let Some(arr) = val.as_array() {
        arr.clone()
    } else if let Some(arr) = val.get("routines").and_then(Value::as_array) {
        arr.clone()
    } else {
        Vec::new()
    }
}

fn collect_team_skills(
    app: &App,
    bots: &[Obj],
) -> (
    HashMap<String, Vec<ExportableSkill>>,
    Vec<ExportSkip>,
    Vec<String>,
) {
    let data_dir = app.data_dir();
    let mut skills_by_bot: HashMap<String, Vec<ExportableSkill>> = HashMap::new();
    let mut skipped: Vec<ExportSkip> = Vec::new();
    let mut file_skips_order: Vec<String> = Vec::new();
    let mut file_skips_seen: HashSet<String> = HashSet::new();

    for bot in bots {
        let bot_id = get_str(bot, "id").unwrap_or("");
        let assigned_lib: Vec<String> = bot
            .get("assignedSkills")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        struct ListedSkill {
            name: String,
            description: String,
            source: Option<String>,
            license: Option<String>,
            compatibility: Option<String>,
            enabled: bool,
            is_own: bool,
        }
        // Own skills + assigned/everyBot library skills (never native/project)
        let mut listings: Vec<ListedSkill> = Vec::new();
        let mut own_names = HashSet::new();
        for sk in list_skills(data_dir, bot_id) {
            let Some(name) = get_str(&sk, "name").map(str::to_owned) else {
                continue;
            };
            own_names.insert(name.clone());
            listings.push(ListedSkill {
                name,
                description: get_str(&sk, "description").unwrap_or("").to_owned(),
                source: get_str(&sk, "source").map(str::to_owned),
                license: get_str(&sk, "license").map(str::to_owned),
                compatibility: get_str(&sk, "compatibility").map(str::to_owned),
                enabled: sk.get("enabled").and_then(Value::as_bool).unwrap_or(false),
                is_own: true,
            });
        }
        if app.skills_library_enabled {
            let opt_outs = library_skill_opt_outs(data_dir, bot_id);
            for sk in list_library_skills(data_dir) {
                let Some(name) = get_str(&sk, "name").map(str::to_owned) else {
                    continue;
                };
                if own_names.contains(&name) {
                    continue;
                }
                let every_bot = sk.get("everyBot").and_then(Value::as_bool) == Some(true);
                if assigned_lib.iter().any(|a| a == &name)
                    || (every_bot && !opt_outs.contains(&name))
                {
                    listings.push(ListedSkill {
                        name,
                        description: get_str(&sk, "description").unwrap_or("").to_owned(),
                        source: get_str(&sk, "source").map(str::to_owned),
                        license: get_str(&sk, "license").map(str::to_owned),
                        compatibility: get_str(&sk, "compatibility").map(str::to_owned),
                        enabled: true,
                        is_own: false,
                    });
                }
            }
        }

        let mut bot_skills = Vec::new();
        for ListedSkill {
            name,
            description,
            source,
            license,
            compatibility,
            enabled,
            is_own,
        } in listings
        {
            let instructions = if is_own {
                read_skill_file(data_dir, bot_id, &name)
            } else {
                read_library_skill_file(data_dir, &name)
            };
            let Some(instructions) = instructions else {
                let part = format!("skills[{name}]");
                if !skipped.iter().any(|s| s.part == part) {
                    skipped.push(ExportSkip {
                        part,
                        reason: "skill_changed",
                    });
                }
                continue;
            };
            let side_files = match read_bot_skill_side_files(
                data_dir,
                bot_id,
                &name,
                app.skills_library_enabled,
                &assigned_lib,
            ) {
                None => {
                    let msg =
                        format!("the files beside skill {name}, which changed since they came in");
                    if file_skips_seen.insert(msg.clone()) {
                        file_skips_order.push(msg);
                    }
                    Vec::new()
                }
                Some(stored) => {
                    let (kept, refused) = admit_skill_files(&stored);
                    for (rpath, reason) in refused {
                        let msg =
                            format!("{name}/{rpath}, which {}", skill_file_refusal_words(reason));
                        if file_skips_seen.insert(msg.clone()) {
                            file_skips_order.push(msg);
                        }
                    }
                    kept
                }
            };
            bot_skills.push(ExportableSkill {
                name,
                description,
                source,
                license,
                compatibility,
                instructions,
                enabled,
                files: side_files,
            });
        }
        if !bot_skills.is_empty() {
            skills_by_bot.insert(bot_id.to_owned(), bot_skills);
        }
    }

    (skills_by_bot, skipped, file_skips_order)
}

fn bot_picture(app: &App, bot: &Obj) -> Option<String> {
    let avatar_url = get_str(bot, "avatarUrl")?;
    if get_str(bot, "avatarCrop") == Some("mascot") {
        return None;
    }
    let name = avatar_url.rsplit('/').next()?;
    if format!("/api/attachments/{name}") != avatar_url {
        return None;
    }
    let (bytes, mime) = app.attachments().read_attachment(name)?;
    Some(format!("data:{mime};base64,{}", BASE64.encode(&bytes)))
}

fn random_hex16() -> String {
    let mut buf = [0u8; 8];
    let _ = getrandom::fill(&mut buf);
    let mut out = String::with_capacity(16);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub(super) enum ExportTarget<'a> {
    Bot { bot: Obj },
    Department { section: &'a str, bots: Vec<Obj> },
}

pub(super) fn export_template(app: &App, target: ExportTarget<'_>) -> Result<Value, ShareError> {
    let (scope, bots_for_export, bot_id_opt, section_opt, lead_opt): (
        &str,
        Vec<Obj>,
        Option<String>,
        Option<String>,
        Option<Obj>,
    ) = match target {
        ExportTarget::Bot { mut bot } => {
            let id = get_str(&bot, "id").unwrap_or("").to_owned();
            let lead = bot.clone();
            bot.remove("section");
            bot.insert("chiefOfStaff".into(), Value::Bool(false));
            ("bot", vec![bot], Some(id), None, Some(lead))
        }
        ExportTarget::Department { section, bots } => {
            let matched: Vec<Obj> = bots
                .into_iter()
                .filter(|b| {
                    !truthy(b.get("hidden")) && trim(get_str(b, "section").unwrap_or("")) == section
                })
                .collect();
            if matched.is_empty() {
                return Err(ShareError::new(
                    400,
                    "This department has no bots to share.",
                ));
            }
            ("department", matched, None, Some(section.to_owned()), None)
        }
    };

    let (skills_by_bot, skill_skips, file_skips) = collect_team_skills(app, &bots_for_export);
    let mut avatars: HashMap<String, String> = HashMap::new();
    for bot in &bots_for_export {
        if let Some(pic) = bot_picture(app, bot)
            && let Some(id) = get_str(bot, "id")
        {
            avatars.insert(id.to_owned(), pic);
        }
    }

    let brief_owned = section_opt
        .as_deref()
        .and_then(|s| read_section_context(app.data_dir(), Some(s)))
        .map(|rec| trim(&rec.text).to_owned())
        .filter(|s| !s.is_empty());

    let all_routines = read_routines_from_disk(app.data_dir());
    let routines: Vec<Value> = if scope == "bot" {
        let bid = bot_id_opt.as_deref().unwrap_or("");
        all_routines
            .into_iter()
            .filter(|r| {
                r.get("botId").and_then(Value::as_str) == Some(bid)
                    && r.get("target").and_then(Value::as_str) != Some("room-goal")
            })
            .collect()
    } else {
        all_routines
    };

    let tagline_str = lead_opt
        .as_ref()
        .map(|l| {
            let src = get_str(l, "title")
                .filter(|s| !s.is_empty())
                .or_else(|| get_str(l, "description"));
            first_line(src, 160)
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| plain_tagline(scope));

    let summary_str = lead_opt
        .as_ref()
        .and_then(|l| get_str(l, "description"))
        .map(trim)
        .filter(|s| !s.is_empty())
        .map(|s| slice_utf16(s, 0, 2_000))
        .unwrap_or_else(|| plain_summary(scope));

    let export_name = lead_opt
        .as_ref()
        .and_then(|l| get_str(l, "name"))
        .or(section_opt.as_deref());

    let exported = create_team_package_export(TeamExportInput {
        team: section_opt.as_deref().unwrap_or(""),
        name: export_name,
        tagline: &tagline_str,
        summary: &summary_str,
        author_name: &format!("{PRODUCT_NAME} user"),
        bots: &bots_for_export,
        routines: &routines,
        brief: brief_owned.as_deref(),
        skills_by_bot: &skills_by_bot,
        avatars: &avatars,
        skipped: skill_skips,
    })
    .map_err(|e| ShareError::new(400, e))?;

    let (document, tpl_redacted) =
        template_document(&exported.document, &bots_for_export, &exported.bot_keys)?;

    let key_to_id: HashMap<&str, &str> = exported
        .bot_keys
        .iter()
        .map(|(id, key)| (key.as_str(), id.as_str()))
        .collect();
    let avatars_shown: Vec<Value> = document
        .get("package")
        .and_then(|p| p.get("agents"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .take(12)
                .map(|agent| {
                    let akey = agent.get("key").and_then(Value::as_str).unwrap_or("");
                    let bot = key_to_id.get(akey).and_then(|&id| {
                        bots_for_export
                            .iter()
                            .find(|b| get_str(b, "id") == Some(id))
                    });
                    let pic = bot.and_then(|b| {
                        let u = get_str(b, "avatarUrl")?;
                        (get_str(b, "avatarCrop") != Some("mascot")).then_some(u)
                    });
                    let appearance = agent.get("appearance");
                    let mut m = Map::new();
                    m.insert("key".into(), json!(akey));
                    m.insert(
                        "name".into(),
                        json!(agent.get("name").and_then(Value::as_str).unwrap_or("")),
                    );
                    m.insert(
                        "color".into(),
                        json!(
                            appearance
                                .and_then(|a| a.get("color"))
                                .and_then(Value::as_str)
                                .unwrap_or("cyan")
                        ),
                    );
                    if let Some(p) = pic {
                        m.insert("picture".into(), json!(p));
                    }
                    if let Some(expr) = appearance
                        .and_then(|a| a.get("mascotExpression"))
                        .and_then(Value::as_str)
                    {
                        m.insert("mascotExpression".into(), json!(expr));
                    }
                    if let Some(body) = appearance
                        .and_then(|a| a.get("mascotBody"))
                        .and_then(Value::as_str)
                    {
                        m.insert("mascotBody".into(), json!(body));
                    }
                    Value::Object(m)
                })
                .collect()
        })
        .unwrap_or_default();

    let mut all_skipped: Vec<String> = exported.skipped.iter().map(skip_words).collect();
    all_skipped.extend(file_skips);
    let total_redacted = tpl_redacted + exported.redacted.len();

    let _guard = share_io_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let data_dir = app.data_dir();
    let mut records = load_records(data_dir);
    let existing_idx = records.iter().position(|r| {
        r.status != "gone"
            && r.scope == scope
            && if scope == "bot" {
                r.bot_id == bot_id_opt
            } else {
                r.section == section_opt && r.bot_id == bot_id_opt
            }
    });
    let id = existing_idx
        .map(|i| records[i].id.clone())
        .unwrap_or_else(random_hex16);
    let slug = document
        .get("package")
        .and_then(|p| p.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("template")
        .to_owned();
    let dir = match &bot_id_opt {
        Some(bid) => workspace_dir(data_dir, bid).join("templates").join(&slug),
        None => data_dir.join("share").join(&id).join(&slug),
    };
    let dir_str = dir.to_string_lossy().into_owned();

    if let Some(idx) = existing_idx
        && records[idx].dir != dir_str
        && own_folder(data_dir, &records[idx])
    {
        let _ = fs::remove_dir_all(&records[idx].dir);
    }
    if let Some(ref bid) = bot_id_opt {
        let templates_dir = workspace_dir(data_dir, bid).join("templates");
        if let Ok(meta) = fs::symlink_metadata(&templates_dir)
            && meta.file_type().is_symlink()
        {
            let _ = fs::remove_file(&templates_dir);
        }
    }
    let _ = fs::remove_dir_all(&dir);
    let folder_files = write_share_folder(&document, scope);
    write_folder(&dir, &folder_files).map_err(|e| ShareError::new(500, e))?;

    let now = now_ms();
    let record = if let Some(idx) = existing_idx {
        let r = &mut records[idx];
        r.dir = dir_str;
        r.slug = slug;
        r.redacted = total_redacted;
        r.skipped = all_skipped;
        r.avatars = avatars_shown;
        r.status = "draft".to_owned();
        r.error = None;
        r.updated_at = now;
        r.clone()
    } else {
        let rec = TemplateRecord {
            id,
            scope: scope.to_owned(),
            bot_id: bot_id_opt,
            section: section_opt,
            dir: dir_str,
            slug,
            status: "draft".to_owned(),
            link: None,
            pr_url: None,
            error: None,
            redacted: total_redacted,
            skipped: all_skipped,
            avatars: avatars_shown,
            cards: Vec::new(),
            updated_at: now,
        };
        records.push(rec.clone());
        rec
    };
    save_records(data_dir, &records)?;
    let card = card_of(&record, Some(&document));
    patch_shown_cards(app, &record, &card);
    Ok(card)
}

fn patch_shown_cards(app: &App, record: &TemplateRecord, card: &Value) {
    if record.cards.is_empty() {
        return;
    }
    let text = card_text(card);
    let mut store = app.store();
    for (thread_id, message_id) in &record.cards {
        let mut patch = Obj::new();
        patch.insert("text".into(), json!(text));
        patch.insert("template".into(), card.clone());
        let _ = store.patch_message(thread_id, message_id, patch);
    }
}

pub(super) fn lookup_record(data_dir: &Path, id: &str) -> Option<TemplateRecord> {
    let _guard = share_io_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    load_records(data_dir).into_iter().find(|r| r.id == id)
}

pub(super) fn get_template(app: &App, id: &str) -> Result<Value, ShareError> {
    let record = lookup_record(app.data_dir(), id)
        .filter(|r| r.status != "gone")
        .ok_or_else(|| ShareError::new(404, "This template was deleted."))?;
    let document = folder_package(&record.dir, &record.scope)?;
    let card = card_of(&record, Some(&document));
    let details = package_details(&document, Some(&record.scope));
    Ok(json!({ "card": card, "details": details }))
}

pub(super) type TemplateFilesResult = (String, Vec<(String, Vec<u8>)>);

pub(super) fn template_files(app: &App, id: &str) -> Result<TemplateFilesResult, ShareError> {
    let record = lookup_record(app.data_dir(), id)
        .filter(|r| r.status != "gone")
        .ok_or_else(|| ShareError::new(404, "This template was deleted."))?;
    let document = folder_package(&record.dir, &record.scope)?;
    let files = write_share_folder(&document, &record.scope);
    Ok((record.slug, files))
}

pub(super) fn publish_template(app: &App, id: &str) -> Result<Value, ShareError> {
    let _guard = share_io_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let data_dir = app.data_dir();
    let mut records = load_records(data_dir);
    let idx = records
        .iter()
        .position(|r| r.id == id && r.status != "gone")
        .ok_or_else(|| ShareError::new(404, "This template was deleted."))?;
    if records[idx].status == "publishing" {
        return Ok(card_of(&records[idx], None));
    }
    let dir = records[idx].dir.clone();
    let scope = records[idx].scope.clone();
    let document = match folder_package(&dir, &scope) {
        Ok(doc) => doc,
        Err(err) => {
            records[idx].status = "failed".to_owned();
            records[idx].error = Some(err.message);
            records[idx].updated_at = now_ms();
            let rec = records[idx].clone();
            save_records(data_dir, &records)?;
            let card = card_of(&rec, None);
            patch_shown_cards(app, &rec, &card);
            return Ok(card);
        }
    };
    let clean_doc = without_skill_files(&document);
    let files = write_share_folder(&clean_doc, &scope);
    let bytes: usize = files.iter().map(|(_, v)| v.len()).sum();
    if files.len() > COMMUNITY_MAX_FILES {
        records[idx].status = "failed".to_owned();
        records[idx].error = Some(format!(
            "A template can have at most {COMMUNITY_MAX_FILES} files."
        ));
        records[idx].updated_at = now_ms();
        let rec = records[idx].clone();
        save_records(data_dir, &records)?;
        let card = card_of(&rec, Some(&document));
        patch_shown_cards(app, &rec, &card);
        return Ok(card);
    }
    if bytes > COMMUNITY_MAX_BYTES {
        records[idx].status = "failed".to_owned();
        records[idx].error = Some(
            "This template is bigger than 4 MB. Leave out large pictures or skills, then publish again."
                .to_owned(),
        );
        records[idx].updated_at = now_ms();
        let rec = records[idx].clone();
        save_records(data_dir, &records)?;
        let card = card_of(&rec, Some(&document));
        patch_shown_cards(app, &rec, &card);
        return Ok(card);
    }
    // On a self-hosted personal server, community publisher access is null (`availability() == "unavailable"`),
    // so `submit` immediately returns `{ ok: false, reason: "unavailable" }` and `publish` settles back to `draft`.
    records[idx].status = "draft".to_owned();
    records[idx].error = None;
    records[idx].updated_at = now_ms();
    let rec = records[idx].clone();
    save_records(data_dir, &records)?;
    let card = card_of(&rec, Some(&document));
    patch_shown_cards(app, &rec, &card);
    Ok(card)
}

pub(super) fn save_template_to(app: &App, id: &str, target: &str) -> Result<String, ShareError> {
    if !Path::new(target).is_absolute() {
        return Err(ShareError::new(
            400,
            "Choose a folder to save the template in.",
        ));
    }
    let parent = fs::canonicalize(target)
        .map_err(|_| ShareError::new(404, "That folder can't be opened."))?;
    let meta = fs::symlink_metadata(&parent)
        .map_err(|_| ShareError::new(404, "That folder can't be opened."))?;
    if !meta.is_dir() {
        return Err(ShareError::new(400, "Choose a folder, not a file."));
    }
    let (slug, files) = template_files(app, id)?;
    let dir = parent.join(&slug);
    if let Ok(dmeta) = fs::symlink_metadata(&dir)
        && dmeta.file_type().is_symlink()
    {
        return Err(ShareError::new(
            400,
            "A link with the template's name is already in that folder.",
        ));
    }
    write_folder(&dir, &files).map_err(|e| ShareError::new(500, e))?;
    Ok(dir.to_string_lossy().into_owned())
}

pub(super) fn delete_template(app: &App, id: &str) -> Result<(), ShareError> {
    let _guard = share_io_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let data_dir = app.data_dir();
    let mut records = load_records(data_dir);
    let idx = records
        .iter()
        .position(|r| r.id == id)
        .ok_or_else(|| ShareError::new(404, "This template was deleted."))?;
    if own_folder(data_dir, &records[idx]) {
        let _ = fs::remove_dir_all(&records[idx].dir);
    }
    records[idx].status = "gone".to_owned();
    records[idx].updated_at = now_ms();
    let rec = records[idx].clone();
    save_records(data_dir, &records)?;
    let card = card_of(&rec, None);
    patch_shown_cards(app, &rec, &card);
    Ok(())
}

pub(super) fn preview_folder(folder: &ShareFolder) -> Result<Value, ShareError> {
    match folder {
        ShareFolder::Package { scope, document } => Ok(package_details(document, Some(scope))),
        ShareFolder::Manifest { manifest } => {
            let parsed = parse_team_manifest(manifest).map_err(|e| ShareError::new(400, e))?;
            manifest_details(&parsed)
                .ok_or_else(|| ShareError::new(400, "This folder has no bot.md or team.md."))
        }
    }
}

// ---- GitHub URL / repo validation (`share-github.ts`, `share-github-repo.ts`, `team-library.ts`) ----

fn safe_github_segment(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn percent_decode_segment(seg: &str) -> Option<String> {
    let bytes = seg.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Validates a GitHub template URL per `githubTemplateSource` (`server/share-github.ts:29-68`).
pub(super) fn validate_github_template_url(input: &str) -> Result<(), ShareError> {
    let Ok(parsed) = url::Url::parse(trim(input)) else {
        return Err(ShareError::new(
            400,
            "Paste a GitHub link to a template folder.",
        ));
    };
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
    {
        return Err(ShareError::new(
            400,
            "Only public https GitHub links can be imported.",
        ));
    }
    let mut parts = Vec::new();
    for raw in parsed.path().split('/').filter(|s| !s.is_empty()) {
        let Some(decoded) = percent_decode_segment(raw) else {
            return Err(ShareError::new(
                400,
                "That GitHub link isn't one MausBot can read.",
            ));
        };
        if !safe_github_segment(&decoded) {
            return Err(ShareError::new(
                400,
                "That GitHub link isn't one MausBot can read.",
            ));
        }
        parts.push(decoded);
    }
    let check_file = |path: &[String]| -> Result<(), ShareError> {
        let name = path.last().map(String::as_str).unwrap_or("");
        if name == "bot.md" || name == "team.md" || name.ends_with(".md") || name.ends_with(".json")
        {
            Ok(())
        } else {
            Err(ShareError::new(
                400,
                "The link must point to a template folder, a bot.md or a team.md.",
            ))
        }
    };
    let host = parsed.host_str().unwrap_or("");
    if host == "github.com" || host == "www.github.com" {
        if parts.len() == 2 {
            return Ok(());
        }
        if parts.len() >= 4 && parts[2] == "tree" {
            return Ok(());
        }
        if parts.len() >= 5 && (parts[2] == "blob" || parts[2] == "raw") {
            return check_file(&parts[4..]);
        }
    }
    if host == "raw.githubusercontent.com" && parts.len() >= 4 {
        return check_file(&parts[3..]);
    }
    Err(ShareError::new(
        400,
        "Paste a GitHub link to a repository, a template folder, a bot.md or a team.md.",
    ))
}

/// Validates a GitHub team manifest URL per `githubManifestUrls` (`server/team-library.ts:230-268`).
pub(super) fn validate_team_library_github_url(input: &str) -> Result<(), String> {
    let Ok(parsed) = url::Url::parse(trim(input)) else {
        return Err("Enter a valid GitHub URL".to_owned());
    };
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
    {
        return Err("Only public HTTPS GitHub links are supported".to_owned());
    }
    let mut parts = Vec::new();
    for raw in parsed.path().split('/').filter(|s| !s.is_empty()) {
        let Some(decoded) = percent_decode_segment(raw) else {
            return Err("That GitHub path is not supported".to_owned());
        };
        if !safe_github_segment(&decoded) {
            return Err("That GitHub path is not supported".to_owned());
        }
        parts.push(decoded);
    }
    let host = parsed.host_str().unwrap_or("");
    if host == "github.com" || host == "www.github.com" {
        if parts.len() == 2 {
            return Ok(());
        }
        if parts.len() >= 5 && (parts[2] == "blob" || parts[2] == "raw") {
            let last = parts.last().map(String::as_str).unwrap_or("");
            if !last.ends_with(".md") && !last.ends_with(".json") {
                return Err(
                    "The GitHub link must point to a Markdown playbook or JSON team file"
                        .to_owned(),
                );
            }
            return Ok(());
        }
    }
    if host == "raw.githubusercontent.com" && parts.len() >= 4 {
        let last = parts.last().map(String::as_str).unwrap_or("");
        if !last.ends_with(".md") && !last.ends_with(".json") {
            return Err(
                "The GitHub link must point to a Markdown playbook or JSON team file".to_owned(),
            );
        }
        return Ok(());
    }
    Err("Paste a GitHub repository, Markdown playbook, or legacy JSON team link".to_owned())
}

/// Validates `{ repo: "owner/repo", folder?, direct? }` per `repoTarget` (`server/routes/share.ts:156-163`).
pub(super) fn validate_repo_target(body: &Value) -> Result<(), &'static str> {
    static OWNER: OnceLock<Regex> = OnceLock::new();
    static REPO: OnceLock<Regex> = OnceLock::new();
    static SEGMENT: OnceLock<Regex> = OnceLock::new();
    let owner_re =
        OWNER.get_or_init(|| Regex::new(r"^[A-Za-z0-9](?:[A-Za-z0-9-]{0,38})$").expect("ow"));
    let repo_re = REPO.get_or_init(|| Regex::new(r"^[A-Za-z0-9._-]{1,100}$").expect("rp"));
    let seg_re =
        SEGMENT.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}$").expect("sg"));

    let obj = body.as_object();
    let Some(raw_repo) = obj.and_then(|m| m.get("repo")).and_then(Value::as_str) else {
        return Err("Write the repository as owner/repo.");
    };
    let mut cleaned = trim(raw_repo).to_owned();
    if cleaned.len() >= 19 && cleaned[..19].eq_ignore_ascii_case("https://github.com/") {
        cleaned = cleaned[19..].to_owned();
    }
    if cleaned.len() >= 4 && cleaned[cleaned.len() - 4..].eq_ignore_ascii_case(".git") {
        cleaned.truncate(cleaned.len() - 4);
    }
    while cleaned.ends_with('/') {
        cleaned.pop();
    }
    let parts: Vec<&str> = cleaned.split('/').collect();
    if parts.len() != 2
        || !owner_re.is_match(parts[0])
        || !repo_re.is_match(parts[1])
        || parts[1] == "."
        || parts[1] == ".."
    {
        return Err("Write the repository as owner/repo.");
    }
    if let Some(raw_folder) = obj.and_then(|m| m.get("folder")).and_then(Value::as_str) {
        let fparts: Vec<&str> = trim(raw_folder)
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if fparts.len() > 6 || !fparts.iter().all(|p| seg_re.is_match(p)) {
            return Err("The folder must be plain names separated by /.");
        }
    }
    Ok(())
}
