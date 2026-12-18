//! Personal-server bot audit rows for `<data_dir>/admin-activity/YYYY-MM.ndjson`
//! (`server/admin-activity.ts:166-270`, `server/admin-audit-plan.ts:20-43`,
//! `server/index.ts:1232-1300`).
//!
//! Only fields in [`BOT_AUDIT_FIELDS`] are recorded on a personal server (`CLOUD_TEAM == false`);
//! display-only edits (`name`, `title`, `description`, `soul`, `color`, `pinned`, `unread`,
//! `mascot*`, `sidebarHidden`, `welcomed`, `pinnedMessageId`, `mainThreadChoice`) emit no rows.

use serde_json::{Value, json};

use crate::js::{Obj, clean, get, get_str, stringify_raw, truthy};

/// `BOT_AUDIT_FIELDS` (`server/admin-activity.ts:227-231`), in its exact field order.
pub const BOT_AUDIT_FIELDS: [&str; 24] = [
    "approvalMode",
    "autoApprove",
    "alwaysAllow",
    "toolScope",
    "connectorScopes",
    "connectorTools",
    "computer",
    "cloudBackend",
    "autoStartVps",
    "vpsAlias",
    "cwd",
    "composio",
    "browser",
    "browserProfile",
    "mcpServers",
    "chiefOfStaff",
    "managedSections",
    "section",
    "parkDirectMessages",
    "hidden",
    "modelSelection",
    "helperModel",
    "checkWork",
    "visibility",
];

/// Pre-mutation bot snapshot captured by `beginAdminAudit` (`server/index.ts:1257-1261`).
#[derive(Debug, Clone)]
pub struct BotAuditBefore {
    pub snapshot: Obj,
    pub name: Option<String>,
    pub is_person_default: bool,
}

/// `Boolean(bot.defaultBot?.person)` (`server/index.ts:1257`): a Team Cloud member's personal
/// MausBot is never audited. Personal servers use `defaultBot: {}` or `true`.
pub fn bot_has_default_person(bot: &Obj) -> bool {
    get(bot, "defaultBot")
        .and_then(Value::as_object)
        .is_some_and(|mark| truthy(get(mark, "person")))
}

/// `botAuditSnapshot(bot, BOT_AUDIT_FIELDS)` (`server/admin-activity.ts:236-241`):
/// omits absent (`undefined`) fields and treats `"visibility": "everyone"` as absent so
/// `"everyone"` and an omitted field represent the same audience.
pub fn bot_audit_snapshot(bot: &Obj) -> Obj {
    let mut out = Obj::new();
    for field in BOT_AUDIT_FIELDS {
        if field == "visibility" {
            // Read raw stored `visibility` directly so unsupported objects (including
            // `{"$undefined": true}`) are preserved faithfully without sentinel confusion.
            if let Some(value) = bot.get("visibility")
                && value.as_str() != Some("everyone")
            {
                out.insert("visibility".to_owned(), value.clone());
            }
        } else if let Some(value) = get(bot, field) {
            out.insert(field.to_owned(), clean(value));
        }
    }
    out
}

/// `stable(value)` (`server/admin-activity.ts:166-170`): canonical JSON comparison string with
/// sorted object keys (matching JS `Object.keys(value).sort()` UTF-16 code unit order).
fn stable(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Value::Array(items)) => {
            let parts: Vec<String> = items.iter().map(|item| stable(Some(item))).collect();
            format!("[{}]", parts.join(","))
        }
        Some(Value::Object(map)) => {
            let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            let parts: Vec<String> = keys
                .into_iter()
                .map(|key| format!("{}:{}", stringify_raw(&json!(key)), stable(map.get(key))))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Some(other) => stringify_raw(other),
    }
}

/// `requestedBotFields(req, path)` (`server/index.ts:1239-1248`) for `PATCH /api/bots/{id}`.
pub fn requested_bot_fields(body: &Value) -> Vec<String> {
    let Some(obj) = body.as_object() else {
        return Vec::new();
    };
    let mut fields: Vec<String> = obj.keys().cloned().collect();
    let has = |list: &[String], key: &str| list.iter().any(|item| item == key);
    if has(&fields, "autoApprove") || has(&fields, "approvalMode") {
        if !has(&fields, "autoApprove") {
            fields.push("autoApprove".to_owned());
        }
        if !has(&fields, "approvalMode") {
            fields.push("approvalMode".to_owned());
        }
    }
    if has(&fields, "chiefOfStaff") && !has(&fields, "managedSections") {
        fields.push("managedSections".to_owned());
    }
    fields
}

fn bot_target(id: &str, name: Option<&str>) -> Obj {
    let mut target = Obj::new();
    target.insert("kind".to_owned(), Value::from("bot"));
    target.insert("id".to_owned(), Value::from(id));
    if let Some(name) = name.filter(|name| !name.is_empty()) {
        target.insert("name".to_owned(), Value::from(name));
    }
    target
}

fn pick(source: &Obj, fields: &[&str]) -> Obj {
    let mut out = Obj::new();
    for field in fields {
        let value = match source.get(*field) {
            None | Some(Value::Null) => Value::Null,
            Some(other) => other.clone(),
        };
        out.insert((*field).to_owned(), value);
    }
    out
}

/// `CONFIG_CATEGORY` (`server/admin-activity.ts:195-207`).
fn config_category(top: &str) -> &'static str {
    match top {
        "signIn" => "people",
        "budgets" | "usageCaps" | "billing" => "budget",
        "mcpServers" => "mcp",
        "instances"
        | "anthropic"
        | "openaiCompat"
        | "xai"
        | "opencodeGo"
        | "defaultModelSelection" => "engine",
        _ => "config",
    }
}

fn changed_paths(
    before: Option<&Value>,
    after: Option<&Value>,
    depth: usize,
    prefix: &str,
) -> Vec<String> {
    if stable(before) == stable(after) {
        return Vec::new();
    }
    let empty = Obj::new();
    let b_obj = match before {
        Some(Value::Object(map)) => Some(map),
        None if matches!(after, Some(Value::Object(_))) => Some(&empty),
        _ => None,
    };
    let a_obj = match after {
        Some(Value::Object(map)) => Some(map),
        None if matches!(before, Some(Value::Object(_))) => Some(&empty),
        _ => None,
    };
    if depth > 0
        && let (Some(bm), Some(am)) = (b_obj, a_obj)
    {
        let mut keys: Vec<&str> = bm.keys().chain(am.keys()).map(String::as_str).collect();
        keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        keys.dedup();
        let mut out = Vec::new();
        for key in keys {
            let next = if prefix.is_empty() {
                key.to_owned()
            } else {
                format!("{prefix}.{key}")
            };
            out.extend(changed_paths(bm.get(key), am.get(key), depth - 1, &next));
        }
        return out;
    }
    vec![if prefix.is_empty() {
        "(all)".to_owned()
    } else {
        prefix.to_owned()
    }]
}

fn value_at<'a>(source: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = source;
    for seg in path.split('.') {
        cur = cur.as_object()?.get(seg)?;
    }
    Some(cur)
}

fn pick_paths(source: &Value, paths: &[String]) -> Obj {
    let mut out = Obj::new();
    for path in paths {
        let val = match value_at(source, path) {
            None | Some(Value::Null) => Value::Null,
            Some(other) => other.clone(),
        };
        out.insert(path.clone(), val);
    }
    out
}

/// `configChangeRows(before, after)` (`server/admin-activity.ts:209-224`).
pub fn config_change_rows(before: &Value, after: &Value) -> Vec<Obj> {
    let empty_val = json!({});
    let b = if before.is_object() {
        before
    } else {
        &empty_val
    };
    let a = if after.is_object() { after } else { &empty_val };
    let paths = changed_paths(Some(b), Some(a), 3, "");
    let mut categories: Vec<&'static str> = Vec::new();
    let mut by_cat: std::collections::HashMap<&'static str, Vec<String>> =
        std::collections::HashMap::new();
    for path in paths {
        let top = path.split('.').next().unwrap_or("");
        let cat = config_category(top);
        if !by_cat.contains_key(cat) {
            categories.push(cat);
        }
        by_cat.entry(cat).or_default().push(path);
    }
    let mut rows = Vec::new();
    for cat in categories {
        let changed = &by_cat[cat];
        let mut target = Obj::new();
        target.insert("kind".to_owned(), Value::from("settings"));
        let mut row = Obj::new();
        row.insert("category".to_owned(), Value::from(cat));
        row.insert("action".to_owned(), Value::from(format!("{cat}.update")));
        row.insert("target".to_owned(), Value::Object(target));
        row.insert("changed".to_owned(), json!(changed));
        row.insert("before".to_owned(), Value::Object(pick_paths(b, changed)));
        row.insert("after".to_owned(), Value::Object(pick_paths(a, changed)));
        rows.push(row);
    }
    rows
}

/// `sharedSignIn(signInListsOf(config))` (`server/admin-activity.ts:280-288`).
pub fn shared_sign_in_config(config: &Value) -> bool {
    let Some(sign_in) = config.get("signIn").and_then(Value::as_object) else {
        return false;
    };
    let list = |key: &str| -> Vec<&str> {
        sign_in
            .get(key)
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    };
    let admins = list("admins");
    let members = list("members");
    !members.is_empty()
        || admins.len() > 1
        || admins
            .iter()
            .chain(members.iter())
            .any(|entry| crate::js::trim(entry).starts_with('@'))
}

/// `botChangeRows(target, before, after, only, BOT_AUDIT_FIELDS)`
/// (`server/admin-activity.ts:249-270`).
pub fn bot_change_rows(
    id: &str,
    name: Option<&str>,
    before: &Obj,
    after: &Obj,
    only: &[String],
) -> Vec<Obj> {
    let changed: Vec<&str> = BOT_AUDIT_FIELDS
        .iter()
        .copied()
        .filter(|field| {
            only.iter().any(|asked| asked == field)
                && stable(before.get(*field)) != stable(after.get(*field))
        })
        .collect();
    let mut rows = Vec::new();
    let target = bot_target(id, name);

    if changed.contains(&"visibility") {
        let audience = |value: Option<&Value>| match value {
            None | Some(Value::Null) => Value::from("everyone"),
            Some(other) => other.clone(),
        };
        let mut before_vis = Obj::new();
        before_vis.insert("visibility".to_owned(), audience(before.get("visibility")));
        let mut after_vis = Obj::new();
        after_vis.insert("visibility".to_owned(), audience(after.get("visibility")));

        let mut row = Obj::new();
        row.insert("category".to_owned(), Value::from("visibility"));
        row.insert("action".to_owned(), Value::from("visibility.update"));
        row.insert("target".to_owned(), Value::Object(target.clone()));
        row.insert("changed".to_owned(), json!(["visibility"]));
        row.insert("before".to_owned(), Value::Object(before_vis));
        row.insert("after".to_owned(), Value::Object(after_vis));
        rows.push(row);
    }

    let rest: Vec<&str> = changed
        .into_iter()
        .filter(|field| *field != "visibility")
        .collect();
    if !rest.is_empty() {
        let mut row = Obj::new();
        row.insert("category".to_owned(), Value::from("bot"));
        row.insert("action".to_owned(), Value::from("bot.update"));
        row.insert("target".to_owned(), Value::Object(target));
        row.insert("changed".to_owned(), json!(rest));
        row.insert("before".to_owned(), Value::Object(pick(before, &rest)));
        row.insert("after".to_owned(), Value::Object(pick(after, &rest)));
        rows.push(row);
    }
    rows
}

/// `bot.create` row (`server/index.ts:1294`).
pub fn bot_create_row(id: &str, name: &str, after: Obj) -> Obj {
    let mut target = Obj::new();
    target.insert("kind".to_owned(), Value::from("bot"));
    target.insert("id".to_owned(), Value::from(id));
    target.insert("name".to_owned(), Value::from(name));

    let mut row = Obj::new();
    row.insert("category".to_owned(), Value::from("bot"));
    row.insert("action".to_owned(), Value::from("bot.create"));
    row.insert("target".to_owned(), Value::Object(target));
    row.insert("after".to_owned(), Value::Object(after));
    row
}

/// `bot.delete` row (`server/index.ts:1298`).
pub fn bot_delete_row(id: &str, name: Option<&str>, before: Obj) -> Obj {
    let mut row = Obj::new();
    row.insert("category".to_owned(), Value::from("bot"));
    row.insert("action".to_owned(), Value::from("bot.delete"));
    row.insert("target".to_owned(), Value::Object(bot_target(id, name)));
    row.insert("before".to_owned(), Value::Object(before));
    row
}

/// `WEBHOOK_AUDIT_FIELDS` (`server/index.ts:1232`).
pub const WEBHOOK_AUDIT_FIELDS: [&str; 7] = [
    "name",
    "prompt",
    "botId",
    "runOn",
    "enabled",
    "eventTypes",
    "payloadFilter",
];

/// `hookFields(hook, fields)` (`server/index.ts:1236-1237`): each field, `null` when absent.
pub fn webhook_fields(hook: &Obj, fields: &[&str]) -> Obj {
    pick(hook, fields)
}

fn webhook_row(action: &str, hook: &Obj) -> Obj {
    let mut target = Obj::new();
    target.insert("kind".to_owned(), Value::from("webhook"));
    target.insert(
        "id".to_owned(),
        hook.get("id").cloned().unwrap_or(Value::Null),
    );
    target.insert(
        "name".to_owned(),
        hook.get("name").cloned().unwrap_or(Value::Null),
    );
    let mut row = Obj::new();
    row.insert("category".to_owned(), Value::from("webhook"));
    row.insert("action".to_owned(), Value::from(action));
    row.insert("target".to_owned(), Value::Object(target));
    row
}

/// The rows of a webhook request (`adminAuditRows`, `server/index.ts:1300-1317`): `created` is the
/// webhook a `POST /api/webhooks` answered with; `before` and `after` the webhook a change named,
/// as listed before and after it, with the request's body and whether it rotated the secret.
pub fn webhook_rows(
    created: Option<&Obj>,
    before: Option<&Obj>,
    after: Option<&Obj>,
    rotate: bool,
    body: &Value,
) -> Vec<Obj> {
    let mut rows = Vec::new();
    if let Some(hook) = created {
        let mut row = webhook_row("webhook.create", hook);
        row.insert(
            "after".to_owned(),
            Value::Object(webhook_fields(hook, &WEBHOOK_AUDIT_FIELDS)),
        );
        rows.push(row);
    }
    let Some(before) = before else {
        return rows;
    };
    match after {
        None => {
            let mut row = webhook_row("webhook.delete", before);
            row.insert(
                "before".to_owned(),
                Value::Object(webhook_fields(before, &WEBHOOK_AUDIT_FIELDS)),
            );
            rows.push(row);
        }
        Some(after) if rotate => rows.push(webhook_row("webhook.rotate-secret", after)),
        Some(after) => {
            let named: Vec<String> = match body {
                Value::Object(map) => auth_rs::js::object_keys(map)
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                Value::Array(items) => (0..items.len()).map(|at| at.to_string()).collect(),
                _ => Vec::new(),
            };
            let changed: Vec<&str> = WEBHOOK_AUDIT_FIELDS
                .iter()
                .copied()
                .filter(|field| {
                    named.iter().any(|name| name == field)
                        && stringify_raw(&Value::Object(webhook_fields(before, &[field])))
                            != stringify_raw(&Value::Object(webhook_fields(after, &[field])))
                })
                .collect();
            if !changed.is_empty() {
                let mut row = webhook_row("webhook.update", after);
                row.insert("changed".to_owned(), json!(changed));
                row.insert(
                    "before".to_owned(),
                    Value::Object(webhook_fields(before, &changed)),
                );
                row.insert(
                    "after".to_owned(),
                    Value::Object(webhook_fields(after, &changed)),
                );
                rows.push(row);
            }
        }
    }
    rows
}

/// Extracts `bot.name` as `Option<String>`.
pub fn bot_name(bot: &Obj) -> Option<String> {
    get_str(bot, "name").map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::js::{obj, undefined};

    #[test]
    fn bot_audit_snapshot_matches_field_order_and_visibility_rules() {
        let mut bot = obj(json!({
            "id": "b1",
            "name": "Alpha",
            "color": "blue",
            "modelSelection": { "instanceId": "claude", "model": "claude-sonnet-5" },
            "autoApprove": false,
            "visibility": "everyone",
            "hidden": false,
        }));
        bot.insert("section".into(), undefined());
        let snap = bot_audit_snapshot(&bot);
        let keys: Vec<&str> = snap.keys().map(String::as_str).collect();
        assert_eq!(keys, ["autoApprove", "hidden", "modelSelection"]);
        assert!(!snap.contains_key("visibility"));
        assert!(!snap.contains_key("section"));

        // Restricted, null, and unsupported sentinel objects stay present in the snapshot.
        for vis in [
            json!("admins"),
            json!({ "people": ["alice@example.test"] }),
            Value::Null,
            json!({ "$undefined": true }),
        ] {
            let mut b = bot.clone();
            b.insert("visibility".into(), vis.clone());
            assert_eq!(bot_audit_snapshot(&b).get("visibility"), Some(&vis));
        }
    }

    #[test]
    fn bot_change_rows_splits_visibility_and_other_fields_and_ignores_display_edits() {
        let before = bot_audit_snapshot(&obj(json!({
            "id": "b1",
            "name": "Before",
            "autoApprove": false,
            "visibility": "everyone",
        })));
        let after = bot_audit_snapshot(&obj(json!({
            "id": "b1",
            "name": "After",
            "color": "teal",
            "hidden": true,
            "autoApprove": false,
            "visibility": "admins",
        })));

        // Display-only request emits zero rows even when another field differed concurrently.
        let display_only = requested_bot_fields(&json!({ "name": "After", "color": "teal" }));
        assert!(bot_change_rows("b1", Some("After"), &before, &after, &display_only).is_empty());

        // Visibility + hidden produces `visibility.update` FIRST, then `bot.update`.
        let both = requested_bot_fields(&json!({ "visibility": "admins", "hidden": true }));
        let rows = bot_change_rows("b1", Some("After"), &before, &after, &both);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            Value::Object(rows[0].clone()),
            json!({
                "category": "visibility",
                "action": "visibility.update",
                "target": { "kind": "bot", "id": "b1", "name": "After" },
                "changed": ["visibility"],
                "before": { "visibility": "everyone" },
                "after": { "visibility": "admins" },
            })
        );
        assert_eq!(
            Value::Object(rows[1].clone()),
            json!({
                "category": "bot",
                "action": "bot.update",
                "target": { "kind": "bot", "id": "b1", "name": "After" },
                "changed": ["hidden"],
                "before": { "hidden": null },
                "after": { "hidden": true },
            })
        );

        // Absent visibility -> "everyone" is a no-op (both omit visibility from snapshot).
        let omitted = bot_audit_snapshot(&obj(json!({ "id": "b1" })));
        let explicit_everyone =
            bot_audit_snapshot(&obj(json!({ "id": "b1", "visibility": "everyone" })));
        let asked_vis = requested_bot_fields(&json!({ "visibility": "everyone" }));
        assert!(
            bot_change_rows("b1", Some("A"), &omitted, &explicit_everyone, &asked_vis).is_empty()
        );

        // Re-opening "admins" -> "everyone" logs before:"admins", after:"everyone".
        let reopened = bot_change_rows("b1", Some("After"), &after, &explicit_everyone, &asked_vis);
        assert_eq!(reopened.len(), 1);
        assert_eq!(reopened[0]["before"], json!({ "visibility": "admins" }));
        assert_eq!(reopened[0]["after"], json!({ "visibility": "everyone" }));
    }

    #[test]
    fn bot_create_and_delete_rows_preserve_exact_key_order() {
        let fields = bot_audit_snapshot(&obj(json!({
            "autoApprove": false,
            "modelSelection": { "instanceId": "claude", "model": "claude-sonnet-5" },
        })));
        let created = bot_create_row("b1", "Alpha", fields.clone());
        assert_eq!(
            created.keys().map(String::as_str).collect::<Vec<_>>(),
            ["category", "action", "target", "after"]
        );
        let deleted = bot_delete_row("b1", Some("Alpha"), fields);
        assert_eq!(
            deleted.keys().map(String::as_str).collect::<Vec<_>>(),
            ["category", "action", "target", "before"]
        );
        assert_eq!(
            requested_bot_fields(&json!({ "approvalMode": "ask", "chiefOfStaff": true })),
            [
                "approvalMode",
                "chiefOfStaff",
                "autoApprove",
                "managedSections"
            ]
        );
    }

    #[test]
    fn webhook_rows_follow_admin_audit_rows() {
        let before = obj(json!({
            "id": "w1", "endpointId": "wh_x", "name": "Hook", "prompt": "p", "botId": "b1",
            "runOn": "maus", "enabled": true, "verificationPending": false,
            "payloadFilter": { "b": "1", "a": "2" },
        }));
        let mut after = before.clone();
        after.insert("enabled".into(), json!(false));
        after.insert("payloadFilter".into(), json!({ "a": "2", "b": "1" }));
        after.insert("eventTypes".into(), json!(["push"]));

        let created = webhook_rows(Some(&before), None, None, false, &Value::Null);
        assert_eq!(
            stringify_raw(&Value::Object(created[0].clone())),
            r#"{"category":"webhook","action":"webhook.create","target":{"kind":"webhook","id":"w1","name":"Hook"},"after":{"name":"Hook","prompt":"p","botId":"b1","runOn":"maus","enabled":true,"eventTypes":null,"payloadFilter":{"b":"1","a":"2"}}}"#
        );
        let deleted = webhook_rows(None, Some(&before), None, false, &json!({}));
        assert_eq!(deleted[0]["action"], "webhook.delete");
        assert_eq!(deleted[0]["before"]["eventTypes"], Value::Null);
        let rotated = webhook_rows(None, Some(&before), Some(&after), true, &json!({}));
        assert_eq!(
            stringify_raw(&Value::Object(rotated[0].clone())),
            r#"{"category":"webhook","action":"webhook.rotate-secret","target":{"kind":"webhook","id":"w1","name":"Hook"}}"#
        );
        // Only named fields count, and a filter whose keys moved is a change (`JSON.stringify`).
        let body = json!({ "enabled": false, "payloadFilter": {}, "eventTypes": ["push"], "name": "Hook" });
        let updated = webhook_rows(None, Some(&before), Some(&after), false, &body);
        assert_eq!(
            stringify_raw(&Value::Object(updated[0].clone())),
            r#"{"category":"webhook","action":"webhook.update","target":{"kind":"webhook","id":"w1","name":"Hook"},"changed":["enabled","eventTypes","payloadFilter"],"before":{"enabled":true,"eventTypes":null,"payloadFilter":{"b":"1","a":"2"}},"after":{"enabled":false,"eventTypes":["push"],"payloadFilter":{"a":"2","b":"1"}}}"#
        );
        assert!(
            webhook_rows(
                None,
                Some(&before),
                Some(&after),
                false,
                &json!({ "prompt": "p" })
            )
            .is_empty()
        );
        assert!(webhook_rows(None, None, Some(&after), false, &body).is_empty());
    }
}
