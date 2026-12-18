//! Bot overview builder (`server/bot-overview.ts`).

use serde_json::{Value, json};

use crate::js::{Obj, get, get_bool, get_str, trim, truthy};
use crate::wire::approval_mode_for;

pub struct OverviewSkill {
    pub name: String,
    pub description: String,
    pub enabled: bool,
}

pub struct OverviewInput<'a> {
    pub bot: &'a Obj,
    pub skills: &'a [OverviewSkill],
    pub agents_mcp: bool,
    pub browser_mcp: bool,
    pub composio_mcp: bool,
    pub browser_enabled: bool,
    pub cloud_home: bool,
    pub section_peers: usize,
    pub all_departments: bool,
    pub recent: Vec<Value>,
}

/// `soulLead(soul)` (`server/bot-overview.ts:84-89`).
pub fn soul_lead(soul: Option<&str>) -> String {
    let trimmed = trim(soul.unwrap_or(""));
    if trimmed.is_empty() {
        return String::new();
    }
    // Split on first blank line (`/\r?\n\s*\r?\n/`).
    let paragraph = first_paragraph(trimmed);
    let paragraph = trim(paragraph);
    let units: Vec<u16> = paragraph.encode_utf16().collect();
    if units.len() > 240 {
        let prefix = String::from_utf16_lossy(&units[..240]);
        format!("{}…", prefix.trim_end())
    } else {
        paragraph.to_owned()
    }
}

fn first_paragraph(text: &str) -> &str {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let nl_start = i;
        if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
            i += 2;
        } else if bytes[i] == b'\n' {
            i += 1;
        } else {
            i += 1;
            continue;
        }
        // Advance through whitespace except checking for another newline.
        let mut j = i;
        while j < bytes.len() && bytes[j] != b'\n' && bytes[j] != b'\r' {
            let ch = text[j..].chars().next().unwrap();
            if !ch.is_whitespace() {
                break;
            }
            j += ch.len_utf8();
        }
        if j < bytes.len() && (bytes[j] == b'\n' || bytes[j] == b'\r') {
            return &text[..nl_start];
        }
    }
    text
}

fn lower_first(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_lowercase(), chars.as_str()),
        None => String::new(),
    }
}

fn is_default_bot_name(name: &str) -> bool {
    let lower = trim(name).to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("new bot") {
        r
    } else if let Some(r) = lower.strip_prefix("bot") {
        r
    } else if let Some(r) = lower.strip_prefix("untitled") {
        r
    } else {
        return false;
    };
    let rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
    rest.is_empty() || rest.bytes().all(|b| b.is_ascii_digit())
}

fn computer_reach(computer: Option<&str>, cloud_home: bool) -> Option<String> {
    let unavailable = if cloud_home {
        ", which isn't available on My Cloud"
    } else {
        ""
    };
    match computer {
        Some("cloud") => Some("Computer preference: cloud computer.".to_owned()),
        Some("vm") => Some(format!("Computer preference: Local VM{unavailable}.")),
        Some("local") => Some(format!("Computer preference: this computer{unavailable}.")),
        Some("browser") => Some("Computer preference: browser only.".to_owned()),
        Some("off") => None,
        _ => Some(
            "Computer preference: Auto; availability is checked when a task starts.".to_owned(),
        ),
    }
}

fn grants_summary(connector_tools: Option<&Value>) -> Option<Vec<Value>> {
    let map = connector_tools?.as_object()?;
    let mut out: Vec<(String, Value)> = map
        .iter()
        .map(|(slug, grant)| {
            let tools = grant.get("tools");
            let entry = if tools == Some(&json!("*")) {
                json!({ "slug": slug, "level": "all", "toolCount": 0 })
            } else if let Some(arr) = tools.and_then(Value::as_array) {
                if !arr.is_empty() {
                    json!({ "slug": slug, "level": "partial", "toolCount": arr.len() })
                } else {
                    json!({ "slug": slug, "level": "none", "toolCount": 0 })
                }
            } else {
                json!({ "slug": slug, "level": "none", "toolCount": 0 })
            };
            (slug.clone(), entry)
        })
        .collect();
    out.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
    Some(out.into_iter().map(|(_, v)| v).collect())
}

/// `buildBotOverview` (`server/bot-overview.ts:270-287`).
pub fn build_bot_overview(input: OverviewInput<'_>) -> Result<Value, String> {
    let bot = input.bot;
    let Some(name) = get_str(bot, "name") else {
        return Err("Cannot read properties of undefined (reading 'trim')".to_owned());
    };
    let Some(title) = get_str(bot, "title") else {
        return Err("Cannot read properties of undefined (reading 'trim')".to_owned());
    };
    let description = get_str(bot, "description");
    let soul = get_str(bot, "soul");
    let computer = get_str(bot, "computer");
    let cwd = get_str(bot, "cwd").filter(|s| !s.is_empty());
    let browser_not_off = get(bot, "browser").and_then(Value::as_bool) != Some(false);
    let chief = truthy(get(bot, "chiefOfStaff"));
    let managed_sections: Vec<String> = bot
        .get("managedSections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mut does = Vec::new();
    for skill in input.skills {
        if !skill.enabled {
            continue;
        }
        let desc = if !skill.description.is_empty() {
            skill.description.as_str()
        } else {
            skill.name.as_str()
        };
        does.push(format!("Knows how to {}.", lower_first(desc)));
    }

    let mut reaches = Vec::new();
    if let Some(line) = computer_reach(computer, input.cloud_home) {
        reaches.push(line);
    }
    reaches.push(match cwd {
        Some(dir) => format!("Works in {dir}."),
        None => "Works in its private workspace.".to_owned(),
    });
    if input.browser_enabled && input.browser_mcp && browser_not_off && computer != Some("off") {
        reaches.push("Has the built-in browser.".to_owned());
    }
    if input.agents_mcp && input.section_peers > 0 {
        reaches.push(if input.section_peers == 1 {
            "Can talk to the other bot.".to_owned()
        } else {
            format!(
                "Can talk to all {} other bots, in any department.",
                input.section_peers
            )
        });
    }
    if chief {
        reaches.push("Coordinates its department as Chief of Staff.".to_owned());
    }
    if chief && input.all_departments {
        reaches.push("In charge of every department, including new ones.".to_owned());
    } else if chief && !managed_sections.is_empty() {
        let names: Vec<&str> = managed_sections
            .iter()
            .map(|n| if n.is_empty() { "General" } else { n.as_str() })
            .collect();
        reaches.push(format!(
            "Also in charge of these departments: {}.",
            names.join(", ")
        ));
    }

    let mode = approval_mode_for(bot);
    let mode_str = mode.as_str().unwrap_or("ask");
    let mut wont = Vec::new();
    if mode_str == "ask" {
        wont.push(
            "Command approvals use Ask mode; saved permissions and provider rules still apply."
                .to_owned(),
        );
    }
    if mode_str == "custom" {
        wont.push("Command approvals follow the provider's custom configuration.".to_owned());
    }
    // Personal server has no connected apps configured.
    let _ = input.composio_mcp;
    wont.push("Has no connected apps.".to_owned());
    if computer == Some("off") {
        wont.push("Can't use a computer.".to_owned());
    }
    wont.push("Won't act on a schedule.".to_owned());
    if mode_str != "full" {
        wont.push("Profile proposal cards require your approval.".to_owned());
    }

    let named = !trim(name).is_empty() && !is_default_bot_name(name);
    let described = if !trim(title).is_empty() {
        true
    } else {
        let Some(desc) = description else {
            return Err("Cannot read properties of undefined (reading 'trim')".to_owned());
        };
        !trim(desc).is_empty()
    };
    let setup = vec![
        json!({ "id": "identity", "label": "Give it a name and a role", "done": named && described, "section": "identity" }),
        json!({ "id": "soul", "label": "Write its standing instructions", "done": !trim(soul.unwrap_or("")).is_empty(), "section": "soul" }),
        json!({ "id": "folder", "label": "Choose a working folder", "done": cwd.is_some(), "section": "access" }),
        json!({ "id": "schedule", "label": "Add a schedule or a trigger", "done": false, "section": "routines" }),
    ];

    let mut who = Obj::new();
    who.insert("name".into(), Value::from(name));
    who.insert("title".into(), Value::from(title));
    if let Some(desc) = description {
        who.insert("blurb".into(), Value::from(desc));
    }
    who.insert("soulLead".into(), Value::from(soul_lead(soul)));

    let mut out = Obj::new();
    out.insert("who".into(), Value::Object(who));
    out.insert("does".into(), json!(does));
    out.insert("doesRoutines".into(), json!([]));
    if chief && !managed_sections.is_empty() {
        out.insert("managedSections".into(), json!(managed_sections));
    }
    out.insert("reaches".into(), json!(reaches));
    out.insert("wont".into(), json!(wont));
    out.insert("recent".into(), Value::Array(input.recent));
    if let Some(grants) = grants_summary(get(bot, "connectorTools")) {
        out.insert("grants".into(), Value::Array(grants));
    }
    out.insert("setup".into(), Value::Array(setup));
    let _ = get_bool(bot, "chiefOfStaff");
    Ok(Value::Object(out))
}
