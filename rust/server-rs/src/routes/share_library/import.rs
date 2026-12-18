//! Package and legacy team manifest importer (`server/package-import.ts`, `addTemplate` in
//! `server/routes/share.ts`).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::js::{Obj, get_str, now_ms, trim};
use crate::section_context::write_section_context;
use crate::skills::install_skill_with_files;
use crate::store::{Store, write_atomic_mode};
use crate::turn::App;
use crate::workspace::{ensure_workspace, workspace_dir};

use super::folder::ShareFolder;
use super::package::{bot_body_id, decode_base64_js, parse_team_manifest, take_import_name};

const MAX_WORKSPACE_BOTS: usize = 100;
const NO_PRESETS_MESSAGE: &str = "This file has no bots or preset bots to add. Its skills can be added from your organization's shelf.";

pub(super) struct ImportOptions<'a> {
    pub(super) mode: &'a str,
    pub(super) visibility: Option<&'a Value>,
    pub(super) no_department: bool,
}

pub(super) struct ImportedSummary {
    pub(super) name: String,
    pub(super) section: String,
    pub(super) bots: Vec<Value>,
    pub(super) offered_skills: Vec<String>,
    pub(super) brief: bool,
    pub(super) notes: usize,
}

pub(super) enum ImportOutcome {
    Ok(ImportedSummary),
    Error {
        status: u16,
        code: Option<&'static str>,
        message: String,
    },
    NotPorted(String),
}

pub(super) fn import_package_document(
    app: &App,
    store: &mut Store,
    doc: &Value,
    options: &ImportOptions<'_>,
) -> ImportOutcome {
    let Some(pkg) = doc.get("package").and_then(Value::as_object) else {
        return ImportOutcome::Error {
            status: 400,
            code: Some("invalid_package"),
            message: "This is not an OpenMaus package".to_owned(),
        };
    };
    let agents = pkg
        .get("agents")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let is_library = agents.is_empty() || pkg.get("team").is_none();
    if is_library {
        let has_presets = pkg
            .get("presets")
            .and_then(Value::as_array)
            .is_some_and(|p| !p.is_empty());
        if !has_presets {
            return ImportOutcome::Error {
                status: 400,
                code: Some("no_bots"),
                message: NO_PRESETS_MESSAGE.to_owned(),
            };
        }
        return ImportOutcome::NotPorted(
            "importing a library-only package with presets".to_owned(),
        );
    }

    if store.bots.len() + agents.len() > MAX_WORKSPACE_BOTS {
        return ImportOutcome::Error {
            status: 409,
            code: Some("too_many_bots"),
            message: format!(
                "This adds {} bots, and this workspace is limited to {MAX_WORKSPACE_BOTS} bots.",
                agents.len()
            ),
        };
    }

    if pkg
        .get("rooms")
        .and_then(Value::as_array)
        .is_some_and(|r| !r.is_empty())
    {
        return ImportOutcome::NotPorted("importing a package with rooms (groups)".to_owned());
    }
    if pkg
        .get("routines")
        .and_then(Value::as_array)
        .is_some_and(|r| !r.is_empty())
    {
        return ImportOutcome::NotPorted("importing a package with routines".to_owned());
    }
    if pkg
        .get("presets")
        .and_then(Value::as_array)
        .is_some_and(|p| !p.is_empty())
    {
        return ImportOutcome::NotPorted("importing a package with presets".to_owned());
    }
    if pkg
        .get("connections")
        .and_then(Value::as_array)
        .is_some_and(|c| !c.is_empty())
    {
        return ImportOutcome::NotPorted(
            "importing a package with MCP connection slots".to_owned(),
        );
    }

    let name = get_str(pkg, "name").unwrap_or("").to_owned();
    let team_name = pkg
        .get("team")
        .and_then(|t| t.get("name"))
        .and_then(Value::as_str)
        .unwrap_or(&name)
        .to_owned();
    let install_id = uuid::Uuid::new_v4().to_string();

    let mut taken_names: HashSet<String> = store
        .bots
        .iter()
        .filter_map(|b| get_str(b, "name").map(|s| trim(s).to_lowercase()))
        .collect();
    let mut existing_sections: HashSet<String> = store
        .sections()
        .into_iter()
        .map(|s| trim(&s).to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    for b in &store.bots {
        if let Some(s) = get_str(b, "section").map(trim)
            && !s.is_empty()
        {
            existing_sections.insert(s.to_lowercase());
        }
    }
    let section = if options.no_department {
        None
    } else {
        Some(take_import_name(&team_name, &mut existing_sections, 60))
    };

    let playbook_by_key: HashMap<&str, &Value> = pkg
        .get("playbooks")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|p| Some((p.get("key")?.as_str()?, p)))
                .collect()
        })
        .unwrap_or_default();
    let skill_by_name: HashMap<&str, &Value> = pkg
        .get("skills")
        .and_then(|s| s.get("entries"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|s| Some((s.get("name")?.as_str()?, s)))
                .collect()
        })
        .unwrap_or_default();
    let pkg_id = get_str(pkg, "id").unwrap_or("");
    let pkg_release = get_str(pkg, "release").unwrap_or("1.0.0");
    let req_apps = pkg
        .get("requirements")
        .and_then(|r| r.get("apps"))
        .cloned()
        .unwrap_or_else(|| json!([]));

    let data_dir = app.data_dir();
    let mut imported_ids: Vec<String> = Vec::new();
    let mut bot_ids_by_key: HashMap<String, String> = HashMap::new();
    let mut notes = 0usize;

    let res = (|| -> Result<bool, String> {
        for agent in agents {
            let aobj = agent.as_object().ok_or("invalid agent")?;
            let akey = get_str(aobj, "key").unwrap_or("").to_owned();
            let aname =
                take_import_name(get_str(aobj, "name").unwrap_or(""), &mut taken_names, 100);
            let appearance = aobj.get("appearance").and_then(Value::as_object);
            let mut profile = Obj::new();
            profile.insert("name".into(), json!(aname));
            profile.insert("title".into(), json!(get_str(aobj, "title").unwrap_or("")));
            profile.insert(
                "description".into(),
                json!(get_str(aobj, "description").unwrap_or("")),
            );
            if let Some(soul) = get_str(aobj, "soul") {
                profile.insert("soul".into(), json!(soul));
            }
            profile.insert(
                "color".into(),
                json!(
                    appearance
                        .and_then(|a| get_str(a, "color"))
                        .unwrap_or("cyan")
                ),
            );
            if let Some(expr) = appearance.and_then(|a| get_str(a, "mascotExpression")) {
                profile.insert("mascotExpression".into(), json!(expr));
            }
            if let Some(body) = appearance.and_then(|a| get_str(a, "mascotBody")) {
                profile.insert("mascotBody".into(), json!(bot_body_id(Some(body))));
            }
            if let Some(ref sec) = section {
                profile.insert("section".into(), json!(sec));
            }
            if let Some(vis) = options.visibility {
                profile.insert("visibility".into(), vis.clone());
            }

            let created = store.create_bot(&profile, false, None)?;
            let created_id = get_str(&created, "id").unwrap_or("").to_owned();
            imported_ids.push(created_id.clone());
            bot_ids_by_key.insert(akey.clone(), created_id.clone());

            let playbooks: Vec<Value> = aobj
                .get("playbooks")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .filter_map(|k| playbook_by_key.get(k).copied().cloned())
                        .collect()
                })
                .unwrap_or_default();

            let mut avatar_url: Option<String> = None;
            let mut avatar_crop: Option<String> = None;
            if let Some(av) = appearance
                .and_then(|a| a.get("avatar"))
                .and_then(Value::as_object)
                && let (Some(mime), Some(data)) = (get_str(av, "mime"), get_str(av, "data"))
            {
                let bytes = decode_base64_js(data)
                    .ok_or_else(|| format!("The picture for {aname} could not be read"))?;
                let saved = app
                    .attachments()
                    .save_image_upload(&bytes, mime, None)
                    .map_err(|_| "A picture in this package could not be stored".to_owned())?;
                let fname = Path::new(&saved.path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| "A picture in this package could not be stored".to_owned())?;
                avatar_url = Some(format!("/api/attachments/{fname}"));
                avatar_crop = get_str(av, "crop").map(str::to_owned);
            }

            let mut installed = Map::new();
            installed.insert("id".into(), json!(pkg_id));
            installed.insert("name".into(), json!(name));
            installed.insert("release".into(), json!(pkg_release));
            installed.insert("requiredApps".into(), req_apps.clone());
            installed.insert("source".into(), json!("file"));
            installed.insert("installId".into(), json!(install_id));
            installed.insert("agentKey".into(), json!(akey));
            if let Some(appr) = get_str(aobj, "approval") {
                installed.insert("suggestedApproval".into(), json!(appr));
            }

            let mut patch = Obj::new();
            patch.insert("composio".into(), Value::Bool(false));
            patch.insert("connectorTools".into(), json!({}));
            if aobj.get("recordBrowserSteps").and_then(Value::as_bool) == Some(true) {
                patch.insert("recordBrowserSteps".into(), Value::Bool(true));
            }
            if let Some(off) = aobj
                .get("tools")
                .and_then(|t| t.get("off"))
                .and_then(Value::as_array)
                && !off.is_empty()
            {
                patch.insert("toolsOff".into(), Value::Array(off.clone()));
            }
            if !playbooks.is_empty() {
                patch.insert("playbooks".into(), Value::Array(playbooks));
            }
            patch.insert("installedPackage".into(), Value::Object(installed));
            if let Some(url) = avatar_url {
                patch.insert("avatarUrl".into(), json!(url));
            }
            if let Some(crop) = avatar_crop {
                patch.insert("avatarCrop".into(), json!(crop));
            }
            store.patch_bot(&created_id, &patch)?;

            if let Some(sk_arr) = aobj.get("skills").and_then(Value::as_array) {
                for sk_name in sk_arr.iter().filter_map(Value::as_str) {
                    let Some(sk) = skill_by_name.get(sk_name) else {
                        return Err(format!("Package skill \"{sk_name}\" is unavailable"));
                    };
                    let src = sk
                        .get("source")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("package:{pkg_id}"));
                    let instr = sk.get("instructions").and_then(Value::as_str).unwrap_or("");
                    let side_files: Vec<(String, String)> = sk
                        .get("files")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|f| {
                                    Some((
                                        f.get("path")?.as_str()?.to_owned(),
                                        f.get("content")?.as_str()?.to_owned(),
                                    ))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    install_skill_with_files(data_dir, &created_id, &src, instr, &side_files)
                        .map_err(|e| {
                            format!("Package skill \"{sk_name}\" could not be imported: {e}")
                        })?;
                }
            }

            if let Some(mem) = aobj
                .get("seed")
                .and_then(|s| s.get("memory"))
                .and_then(Value::as_object)
            {
                ensure_workspace(data_dir, &created_id, None)?;
                let root = workspace_dir(data_dir, &created_id);
                for (path, text_val) in mem {
                    let Some(text) = text_val.as_str() else {
                        continue;
                    };
                    if path == "MEMORY.md" {
                        write_atomic_mode(&root.join("MEMORY.md"), text, 0o600)?;
                    } else if let Some(topic) = path.strip_prefix("memory/") {
                        write_atomic_mode(&root.join("memory").join(topic), text, 0o600)?;
                    }
                    notes += 1;
                }
            }
        }

        let brief_text = pkg
            .get("team")
            .and_then(|t| t.get("brief"))
            .and_then(Value::as_str)
            .filter(|b| !trim(b).is_empty());
        let wrote_brief = if let (Some(sec), Some(btext)) = (section.as_deref(), brief_text) {
            let _ = write_section_context(data_dir, Some(sec), btext, now_ms());
            true
        } else {
            false
        };

        if let Some(ref _sec) = section
            && let Some(leader_key) = pkg
                .get("team")
                .and_then(|t| t.get("leader"))
                .and_then(Value::as_str)
            && let Some(leader_id) = bot_ids_by_key.get(leader_key)
        {
            let _ = store.set_chief_of_staff_scoped(Some(leader_id), None)?;
        }

        Ok(wrote_brief)
    })();

    let brief = match res {
        Ok(b) => b,
        Err(err) => {
            for id in &imported_ids {
                let _ = store.delete_bot(id);
            }
            if let Some(ref sec) = section
                && store.sections().iter().any(|s| s == sec)
            {
                let _ = store.change_empty_section(sec, None);
            }
            return ImportOutcome::Error {
                status: 500,
                code: None,
                message: err,
            };
        }
    };

    let referenced: HashSet<&str> = agents
        .iter()
        .flat_map(|a| {
            a.get("skills")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
        })
        .collect();
    let offered_skills: Vec<String> = pkg
        .get("skills")
        .and_then(|s| s.get("entries"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|s| s.get("name").and_then(Value::as_str))
                .filter(|n| !referenced.contains(n))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mut public_bots = Vec::with_capacity(imported_ids.len());
    for id in &imported_ids {
        if let Ok(pb) = store.public_bot(id) {
            store.broadcast(json!({ "kind": "bot", "bot": pb }));
            public_bots.push(pb);
        }
    }

    ImportOutcome::Ok(ImportedSummary {
        name,
        section: section.unwrap_or_default(),
        bots: public_bots,
        offered_skills,
        brief,
        notes,
    })
}

pub(super) fn import_team_manifest(
    store: &mut Store,
    manifest: &Value,
    options: &ImportOptions<'_>,
) -> ImportOutcome {
    let Some(team) = manifest.get("team").and_then(Value::as_object) else {
        return ImportOutcome::Error {
            status: 400,
            code: Some("invalid_package"),
            message: "This is not an OpenMaus team file".to_owned(),
        };
    };
    let members = team
        .get("members")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    if store.bots.len() + members.len() > MAX_WORKSPACE_BOTS {
        return ImportOutcome::Error {
            status: 409,
            code: Some("too_many_bots"),
            message: format!(
                "This adds {} bots, and this workspace is limited to {MAX_WORKSPACE_BOTS} bots.",
                members.len()
            ),
        };
    }

    if options.mode == "project" && !members.is_empty() {
        return ImportOutcome::NotPorted(
            "importing a team manifest in project mode (creates a room)".to_owned(),
        );
    }

    let name = get_str(team, "name").unwrap_or("").to_owned();
    let mut taken_names: HashSet<String> = store
        .bots
        .iter()
        .filter_map(|b| get_str(b, "name").map(|s| trim(s).to_lowercase()))
        .collect();
    let mut existing_sections: HashSet<String> = store
        .sections()
        .into_iter()
        .map(|s| trim(&s).to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    for b in &store.bots {
        if let Some(s) = get_str(b, "section").map(trim)
            && !s.is_empty()
        {
            existing_sections.insert(s.to_lowercase());
        }
    }
    let section = if options.no_department {
        None
    } else {
        Some(take_import_name(&name, &mut existing_sections, 60))
    };

    let mut imported_ids: Vec<String> = Vec::new();
    let res = (|| -> Result<(), String> {
        for member in members {
            let mobj = member.as_object().ok_or("invalid member")?;
            let mname =
                take_import_name(get_str(mobj, "name").unwrap_or(""), &mut taken_names, 100);
            let appearance = mobj.get("appearance").and_then(Value::as_object);
            let mut profile = Obj::new();
            profile.insert("name".into(), json!(mname));
            profile.insert("title".into(), json!(get_str(mobj, "title").unwrap_or("")));
            profile.insert(
                "description".into(),
                json!(get_str(mobj, "description").unwrap_or("")),
            );
            if let Some(soul) = get_str(mobj, "soul") {
                profile.insert("soul".into(), json!(soul));
            }
            profile.insert(
                "color".into(),
                json!(
                    appearance
                        .and_then(|a| get_str(a, "color"))
                        .unwrap_or("cyan")
                ),
            );
            if let Some(expr) = appearance.and_then(|a| get_str(a, "mascotExpression")) {
                profile.insert("mascotExpression".into(), json!(expr));
            }
            if let Some(body) = appearance.and_then(|a| get_str(a, "mascotBody")) {
                profile.insert("mascotBody".into(), json!(bot_body_id(Some(body))));
            }
            if let Some(ref sec) = section {
                profile.insert("section".into(), json!(sec));
            }
            if let Some(vis) = options.visibility {
                profile.insert("visibility".into(), vis.clone());
            }
            let created = store.create_bot(&profile, false, None)?;
            let created_id = get_str(&created, "id").unwrap_or("").to_owned();
            imported_ids.push(created_id.clone());

            let mut patch = Obj::new();
            patch.insert("composio".into(), Value::Bool(false));
            patch.insert("connectorTools".into(), json!({}));
            store.patch_bot(&created_id, &patch)?;
        }
        Ok(())
    })();

    if let Err(err) = res {
        for id in &imported_ids {
            let _ = store.delete_bot(id);
        }
        if let Some(ref sec) = section
            && store.sections().iter().any(|s| s == sec)
        {
            let _ = store.change_empty_section(sec, None);
        }
        return ImportOutcome::Error {
            status: 500,
            code: None,
            message: err,
        };
    }

    let mut public_bots = Vec::with_capacity(imported_ids.len());
    for id in &imported_ids {
        if let Ok(pb) = store.public_bot(id) {
            store.broadcast(json!({ "kind": "bot", "bot": pb }));
            public_bots.push(pb);
        }
    }

    ImportOutcome::Ok(ImportedSummary {
        name,
        section: section.unwrap_or_default(),
        bots: public_bots,
        offered_skills: Vec::new(),
        brief: false,
        notes: 0,
    })
}

/// `addTemplate` (`server/routes/share.ts:118-143`).
pub(super) fn add_template(
    app: &App,
    store: &mut Store,
    folder: &ShareFolder,
) -> Result<Value, ImportOutcome> {
    match folder {
        ShareFolder::Package { scope, document } => {
            let apps = document
                .get("package")
                .and_then(|p| p.get("requirements"))
                .and_then(|r| r.get("apps"))
                .and_then(Value::as_array)
                .map_or(0, Vec::len)
                + document
                    .get("package")
                    .and_then(|p| p.get("connections"))
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
            let opts = ImportOptions {
                mode: "add",
                visibility: None,
                no_department: *scope == "bot",
            };
            match import_package_document(app, store, document, &opts) {
                ImportOutcome::Ok(s) => Ok(json!({
                    "name": s.name,
                    "section": s.section,
                    "bots": s.bots,
                    "groups": [],
                    "routines": [],
                    "offeredSkills": s.offered_skills,
                    "connections": [],
                    "skipped": [],
                    "brief": s.brief,
                    "appsToConnect": apps,
                })),
                other => Err(other),
            }
        }
        ShareFolder::Manifest { manifest } => {
            let parsed = parse_team_manifest(manifest).map_err(|e| ImportOutcome::Error {
                status: 400,
                code: None,
                message: e,
            })?;
            let opts = ImportOptions {
                mode: "add",
                visibility: None,
                no_department: false,
            };
            match import_team_manifest(store, &parsed, &opts) {
                ImportOutcome::Ok(s) => Ok(json!({
                    "name": s.name,
                    "section": s.section,
                    "bots": s.bots,
                    "groups": [],
                    "routines": [],
                    "offeredSkills": s.offered_skills,
                    "connections": [],
                    "skipped": [],
                    "brief": s.brief,
                    "appsToConnect": 0,
                })),
                other => Err(other),
            }
        }
    }
}
