//! What a turn did, as one stored line: a port of `server/digest.ts` (`buildTurnDigest`, `renderDigest`)
//! and `shared/tool-name.ts` (`toolIdentity`). Memory notes are not gathered yet, so a digest's
//! `memory` is empty; workspace file changes are populated from `checkpoints-rs` diffs when a turn
//! runs outside its own private workspace.

use serde_json::{Value, json};

use crate::js::{Obj, get, get_str, obj, tool_result_prefix, trim};
use crate::redact::redact_secrets_in_text;

const MAX_TOOLS: usize = 8;
const MAX_FILES: usize = 20;
const REPLY_CHARS: usize = 200;
const ERROR_CHARS: usize = 300;
const RENDER_BYTES: usize = 1_500;

/// `DigestFiles` (`shared/digest.ts`): changed, added and deleted paths since a turn's checkpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DigestFiles {
    pub changed: Vec<String>,
    pub added: Vec<String>,
    pub deleted: Vec<String>,
    pub truncated: usize,
}

fn bound_files(files: &DigestFiles) -> Obj {
    let mut budget = MAX_FILES;
    let mut truncated = files.truncated;
    let mut take = |list: &[String]| -> Vec<Value> {
        let count = list.len().min(budget);
        let kept: Vec<Value> = list[..count]
            .iter()
            .map(|path| Value::String(fit_bytes(path, 512)))
            .collect();
        truncated += list.len() - count;
        budget -= count;
        kept
    };
    let changed = take(&files.changed);
    let added = take(&files.added);
    let deleted = take(&files.deleted);
    let mut out = obj(json!({
        "changed": changed,
        "added": added,
        "deleted": deleted,
    }));
    if truncated > 0 {
        out.insert("truncated".into(), json!(truncated));
    }
    out
}

/// `fitBytes`: at most `max` UTF-8 bytes, marked when cut.
fn fit_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let marker = " […]";
    let mut bytes = marker.len();
    let mut out = String::new();
    for character in text.chars() {
        bytes += character.len_utf8();
        if bytes > max {
            break;
        }
        out.push(character);
    }
    out + marker
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `toolIdentity`: a chip titled with a command line counts as one `shell` tool.
fn tool_identity(name: &str) -> &str {
    if name.chars().any(|c| c.is_whitespace() || c == '/') {
        "shell"
    } else {
        name
    }
}

/// `firstSentence`.
fn first_sentence(reply: &str) -> String {
    let flat = collapse_whitespace(reply);
    let chars: Vec<char> = flat.chars().collect();
    let end = chars.iter().enumerate().position(|(i, c)| {
        matches!(c, '.' | '!' | '?') && chars.get(i + 1).is_none_or(|next| next.is_whitespace())
    });
    let sentence: String = match end {
        Some(end) => chars[..=end].iter().collect(),
        None => flat,
    };
    tool_result_prefix(&sentence, REPLY_CHARS)
}

pub struct DigestInput<'a> {
    pub turn_id: &'a str,
    pub bot_id: &'a str,
    pub thread_id: &'a str,
    pub at: i64,
    pub duration_ms: i64,
    /// The open branch's messages.
    pub activities: &'a [Obj],
    /// Changed/added/deleted workspace paths computed from a pre-turn checkpoint, when taken.
    pub files: Option<&'a DigestFiles>,
    pub reply: &'a str,
    pub error: Option<&'a str>,
    pub usage: Option<Value>,
    /// Observed hook coverage (`"full"`, `"preview"`, or `"none"`). When `None`, falls back to
    /// `"preview"` if any tool call was observed and `"none"` otherwise.
    pub hook_coverage: Option<&'a str>,
}

/// `coverageForDriver` (`server/digest.ts:13-15`): evidence is observed, never inferred.
pub fn coverage_for_driver(
    _driver_kind: Option<&str>,
    full_results: bool,
    observed_tools: bool,
) -> &'static str {
    if full_results {
        "full"
    } else if observed_tools {
        "preview"
    } else {
        "none"
    }
}

/// `toolEvidence` (`server/digest.ts:17-20`): true when the turn had at least one tool activity
/// row and every such row has `tool.fullResult === true`.
pub fn tool_evidence(activities: &[Obj], turn_id: &str) -> bool {
    let mut count = 0usize;
    for m in activities {
        let Some(Value::Object(tool)) = get(m, "tool") else {
            continue;
        };
        if get_str(m, "kind") != Some("activity")
            || get_str(tool, "itemId").is_none_or(str::is_empty)
            || get_str(m, "turnId") != Some(turn_id)
        {
            continue;
        }
        count += 1;
        if tool.get("fullResult") != Some(&Value::Bool(true)) {
            return false;
        }
    }
    count > 0
}

/// `digestCompletedLate` (`server/digest.ts:23-28`): when full results arriving after a turn ended
/// have completed every tool call of a `"preview"` digest, returns `(messageId, newDigest, renderedText)`.
pub fn digest_completed_late(activities: &[Obj], turn_id: &str) -> Option<(String, Obj, String)> {
    let message = activities.iter().rev().find(|m| {
        get_str(m, "kind") == Some("digest")
            && get_str(m, "turnId") == Some(turn_id)
            && get(m, "digest")
                .and_then(Value::as_object)
                .and_then(|d| get_str(d, "hookCoverage"))
                == Some("preview")
    })?;
    let id = get_str(message, "id")?.to_owned();
    let old_digest = get(message, "digest")?.as_object()?;
    if !tool_evidence(activities, turn_id) {
        return None;
    }
    let mut digest = old_digest.clone();
    digest.insert("hookCoverage".into(), json!("full"));
    let text = render_digest(&digest);
    Some((id, digest, text))
}

/// `digestPromptLine` (`server/digest.ts:148-151`): single-line digest summary fed back into
/// `SessionStart(compact)` context.
pub fn digest_prompt_line(digest: &Obj, bot_name: &str) -> String {
    let rendered = render_digest(digest);
    let stripped = rendered.strip_prefix("[digest]").unwrap_or(&rendered);
    let body = collapse_whitespace(stripped);
    format!("[What {bot_name} did in an earlier turn: {body}]")
}

/// `buildTurnDigest`.
pub fn build_turn_digest(input: &DigestInput<'_>) -> Obj {
    let mut by_name: Vec<(String, Obj)> = Vec::new();
    for message in input.activities {
        let Some(Value::Object(tool)) = get(message, "tool") else {
            continue;
        };
        if get_str(message, "kind") != Some("activity")
            || get_str(tool, "itemId").is_none_or(str::is_empty)
            || get_str(message, "turnId") != Some(input.turn_id)
        {
            continue;
        }
        let identity = tool_identity(get_str(tool, "name").unwrap_or("")).to_owned();
        let index = by_name
            .iter()
            .position(|(name, _)| *name == identity)
            .unwrap_or_else(|| {
                by_name.push((
                    identity.clone(),
                    obj(json!({ "name": fit_bytes(&identity, 160), "count": 0, "failed": 0 })),
                ));
                by_name.len() - 1
            });
        let entry = &mut by_name[index].1;
        let bump = |entry: &mut Obj, key: &str| {
            let next = entry.get(key).and_then(Value::as_i64).unwrap_or(0) + 1;
            entry.insert(key.into(), json!(next));
        };
        bump(entry, "count");
        if tool.get("ok") == Some(&Value::Bool(false)) {
            bump(entry, "failed");
        }
        if !entry.contains_key("sample")
            && let Some(summary) = get_str(tool, "summary").filter(|summary| !summary.is_empty())
        {
            entry.insert(
                "sample".into(),
                json!(fit_bytes(&collapse_whitespace(summary), 300)),
            );
        }
    }
    let count = |entry: &Obj| entry.get("count").and_then(Value::as_i64).unwrap_or(0);
    let mut ranked: Vec<Obj> = by_name.into_iter().map(|(_, entry)| entry).collect();
    ranked.sort_by_key(|entry| std::cmp::Reverse(count(entry)));
    let tool_calls: i64 = ranked.iter().map(count).sum();
    let dropped = ranked.len().saturating_sub(MAX_TOOLS);
    let observed = !ranked.is_empty();
    ranked.truncate(MAX_TOOLS);

    let mut digest = obj(json!({
        "turnId": input.turn_id, "botId": input.bot_id, "threadId": input.thread_id, "at": input.at,
        "durationMs": input.duration_ms, "tools": ranked, "toolCalls": tool_calls,
    }));
    if dropped > 0 {
        digest.insert("toolsDropped".into(), json!(dropped));
    }
    if let Some(files) = input.files {
        digest.insert("files".into(), Value::Object(bound_files(files)));
    }
    digest.insert("memory".into(), json!([]));
    digest.insert(
        "reply".into(),
        json!(first_sentence(&redact_secrets_in_text(input.reply))),
    );
    if let Some(error) = input.error.filter(|error| !trim(error).is_empty()) {
        digest.insert(
            "error".into(),
            json!(tool_result_prefix(
                &collapse_whitespace(&redact_secrets_in_text(error)),
                ERROR_CHARS
            )),
        );
    }
    if let Some(usage) = &input.usage {
        digest.insert("usage".into(), usage.clone());
    }
    let coverage = input
        .hook_coverage
        .unwrap_or(if observed { "preview" } else { "none" });
    digest.insert("hookCoverage".into(), json!(coverage));
    digest
}

/// `renderDigest`: the digest as the one line the transcript stores.
pub fn render_digest(digest: &Obj) -> String {
    let mut parts = vec!["[digest]".to_owned()];
    if let Some(error) = get_str(digest, "error").filter(|error| !error.is_empty()) {
        parts.push(format!("turn failed: {error}"));
    }
    let tools: Vec<&Obj> = digest
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| tools.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();
    let coverage = get_str(digest, "hookCoverage").unwrap_or("none");
    if !tools.is_empty() {
        let listed: Vec<String> = tools
            .iter()
            .map(|tool| {
                let failed = tool.get("failed").and_then(Value::as_i64).unwrap_or(0);
                format!(
                    "{} ×{}{}",
                    get_str(tool, "name").unwrap_or(""),
                    tool.get("count").and_then(Value::as_i64).unwrap_or(0),
                    if failed > 0 {
                        format!(" ({failed} failed)")
                    } else {
                        String::new()
                    }
                )
            })
            .collect();
        let dropped = digest
            .get("toolsDropped")
            .and_then(Value::as_i64)
            .filter(|n| *n > 0)
            .map(|n| format!(" +{n} more"))
            .unwrap_or_default();
        parts.push(format!(
            "tools: {}{dropped}{}",
            listed.join(", "),
            if coverage == "preview" {
                " (from tool previews)"
            } else {
                ""
            }
        ));
    } else if coverage == "none" {
        parts.push("no tool activity observed in this turn".to_owned());
    } else {
        parts.push("no tool calls".to_owned());
    }
    if let Some(Value::Object(files)) = digest.get("files") {
        let mut fparts = Vec::new();
        for (field, label) in [
            ("changed", "changed"),
            ("added", "added"),
            ("deleted", "deleted"),
        ] {
            let names: Vec<&str> = files
                .get(field)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if !names.is_empty() {
                fparts.push(format!("{label} {}", names.join(", ")));
            }
        }
        if let Some(truncated) = files
            .get("truncated")
            .and_then(Value::as_i64)
            .filter(|n| *n > 0)
        {
            fparts.push(format!("+{truncated} more paths"));
        }
        if fparts.is_empty() {
            parts.push("files: none changed".to_owned());
        } else {
            parts.push(format!("files: {}", fparts.join("; ")));
        }
    }
    if let Some(memory) = digest.get("memory").and_then(Value::as_array)
        && !memory.is_empty()
    {
        let items: Vec<String> = memory
            .iter()
            .filter_map(Value::as_object)
            .map(|m| {
                format!(
                    "{} {}",
                    get_str(m, "kind").unwrap_or(""),
                    get_str(m, "path").unwrap_or("")
                )
            })
            .collect();
        parts.push(format!("memory: {}", items.join(", ")));
    }
    if let Some(dropped) = digest
        .get("memoryDropped")
        .and_then(Value::as_i64)
        .filter(|n| *n > 0)
    {
        parts.push(format!("+{dropped} more memory changes"));
    }
    if let Some(reply) = get_str(digest, "reply").filter(|reply| !reply.is_empty()) {
        parts.push(format!("reply: {reply}"));
    }
    fit_bytes(&parts.join(" · "), RENDER_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The digest the original stored for the fixture turn (one Bash call, "hello from fake claude").
    #[test]
    fn matches_the_recorded_fixture_digest() {
        let activities = vec![
            obj(
                json!({ "kind": "text", "role": "bot", "text": "hello from fake claude", "turnId": "T" }),
            ),
            obj(
                json!({ "kind": "activity", "role": "bot", "turnId": "T", "tool": { "name": "Bash", "summary": "echo hi", "itemId": "tu-1", "ok": true } }),
            ),
            obj(
                json!({ "kind": "activity", "role": "bot", "turnId": "OTHER", "tool": { "name": "Read", "itemId": "tu-0" } }),
            ),
        ];
        let digest = build_turn_digest(&DigestInput {
            turn_id: "T",
            bot_id: "B",
            thread_id: "TH",
            at: 1_795_575_734_878,
            duration_ms: 86,
            activities: &activities,
            files: None,
            reply: "hello from fake claude",
            error: None,
            usage: Some(json!({ "input": 12, "output": 5, "cachedInput": 2, "costUsd": 0.01 })),
            hook_coverage: None,
        });
        assert_eq!(
            crate::js::stringify(&Value::Object(digest.clone())),
            r#"{"turnId":"T","botId":"B","threadId":"TH","at":1795575734878,"durationMs":86,"tools":[{"name":"Bash","count":1,"failed":0,"sample":"echo hi"}],"toolCalls":1,"memory":[],"reply":"hello from fake claude","usage":{"input":12,"output":5,"cachedInput":2,"costUsd":0.01},"hookCoverage":"preview"}"#
        );
        assert_eq!(
            render_digest(&digest),
            "[digest] · tools: Bash ×1 (from tool previews) · reply: hello from fake claude"
        );
    }

    #[test]
    fn a_turn_without_tools_says_so_and_keeps_one_sentence() {
        let digest = build_turn_digest(&DigestInput {
            turn_id: "T",
            bot_id: "B",
            thread_id: "TH",
            at: 1,
            duration_ms: 2,
            activities: &[],
            files: None,
            reply: "Done.  The rest\nis detail.",
            error: Some("boom  \n bang"),
            usage: None,
            hook_coverage: None,
        });
        assert_eq!(
            render_digest(&digest),
            "[digest] · turn failed: boom bang · no tool activity observed in this turn · reply: Done."
        );
        assert_eq!(tool_identity("ls -la /tmp"), "shell");
        assert_eq!(fit_bytes("서울역", 9), "서울역");
        assert_eq!(fit_bytes("서울역입니다", 12), "서울 […]");
    }

    #[test]
    fn tool_evidence_late_completion_and_prompt_line() {
        let mut activities = vec![
            obj(
                json!({ "id": "a1", "kind": "activity", "turnId": "T", "tool": { "name": "Bash", "itemId": "tu-1", "fullResult": true } }),
            ),
            obj(
                json!({ "id": "a2", "kind": "activity", "turnId": "T", "tool": { "name": "Read", "itemId": "tu-2" } }),
            ),
        ];
        assert!(!tool_evidence(&activities, "T"));
        assert_eq!(
            coverage_for_driver(Some("claudeAgent"), false, true),
            "preview"
        );
        let preview_digest = build_turn_digest(&DigestInput {
            turn_id: "T",
            bot_id: "B",
            thread_id: "TH",
            at: 1,
            duration_ms: 2,
            activities: &activities,
            files: None,
            reply: "All set.",
            error: None,
            usage: None,
            hook_coverage: Some("preview"),
        });
        activities.push(obj(json!({
            "id": "d1",
            "kind": "digest",
            "turnId": "T",
            "digest": Value::Object(preview_digest),
        })));
        assert!(digest_completed_late(&activities, "T").is_none());

        // Complete the second tool row; digest upgrades from "preview" to "full".
        activities[1]["tool"]["fullResult"] = Value::Bool(true);
        assert!(tool_evidence(&activities, "T"));
        let (id, upgraded, text) = digest_completed_late(&activities, "T").unwrap();
        assert_eq!(id, "d1");
        assert_eq!(get_str(&upgraded, "hookCoverage"), Some("full"));
        assert!(!text.contains("from tool previews"));
        assert_eq!(
            digest_prompt_line(&upgraded, "Helper"),
            "[What Helper did in an earlier turn: · tools: Bash ×1, Read ×1 · reply: All set.]"
        );
    }

    #[test]
    fn digest_files_respects_key_order_budget_and_renders() {
        let files = DigestFiles {
            changed: vec!["src/main.rs".into()],
            added: vec!["notes.txt".into()],
            deleted: vec!["old.txt".into()],
            truncated: 0,
        };
        let digest = build_turn_digest(&DigestInput {
            turn_id: "T",
            bot_id: "B",
            thread_id: "TH",
            at: 10,
            duration_ms: 5,
            activities: &[],
            files: Some(&files),
            reply: "Updated files.",
            error: None,
            usage: None,
            hook_coverage: Some("none"),
        });
        assert_eq!(
            crate::js::stringify(&Value::Object(digest.clone())),
            r#"{"turnId":"T","botId":"B","threadId":"TH","at":10,"durationMs":5,"tools":[],"toolCalls":0,"files":{"changed":["src/main.rs"],"added":["notes.txt"],"deleted":["old.txt"]},"memory":[],"reply":"Updated files.","hookCoverage":"none"}"#
        );
        assert_eq!(
            render_digest(&digest),
            "[digest] · no tool activity observed in this turn · files: changed src/main.rs; added notes.txt; deleted old.txt · reply: Updated files."
        );

        let empty_files = DigestFiles::default();
        let none_digest = build_turn_digest(&DigestInput {
            turn_id: "T",
            bot_id: "B",
            thread_id: "TH",
            at: 10,
            duration_ms: 5,
            activities: &[],
            files: Some(&empty_files),
            reply: "No changes.",
            error: None,
            usage: None,
            hook_coverage: Some("none"),
        });
        assert_eq!(
            render_digest(&none_digest),
            "[digest] · no tool activity observed in this turn · files: none changed · reply: No changes."
        );

        let many = DigestFiles {
            changed: (0..15).map(|i| format!("c{i}.txt")).collect(),
            added: (0..10).map(|i| format!("a{i}.txt")).collect(),
            deleted: vec!["d0.txt".into()],
            truncated: 2,
        };
        let bounded = bound_files(&many);
        assert_eq!(bounded["changed"].as_array().unwrap().len(), 15);
        assert_eq!(bounded["added"].as_array().unwrap().len(), 5);
        assert_eq!(bounded["deleted"].as_array().unwrap().len(), 0);
        assert_eq!(bounded["truncated"], json!(8));
    }
}
