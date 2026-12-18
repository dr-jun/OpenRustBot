//! Replays every answer `scripts/record-k012.mjs` recorded from the original's model presets and
//! manifest check (K012, feature F15; `tests/data/k012-cases.json`) and compares exactly.
//!
//! A manifest case is a recorded base document and patches on it (`[path, JSON text]` sets the
//! value at the path, in place or added last; `[path]` deletes the key), applied here the way the
//! recorder applied them before the original read the document.

use serde_json::{Value, json};

use crate::memory_upkeep::json::{Js, parse};
use crate::recorded_k007::{compare, count};

fn recorded() -> &'static Value {
    static CASES: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    CASES.get_or_init(|| {
        serde_json::from_str(include_str!("../tests/data/k012-cases.json"))
            .expect("recorded K012 cases")
    })
}

fn cases(group: &str) -> &'static [Value] {
    recorded()[group]
        .as_array()
        .unwrap_or_else(|| panic!("group {group} is recorded"))
}

fn replay(group: &str, answer: impl Fn(&Value) -> Value) {
    compare(group, cases(group), answer);
}

fn text(value: &Value) -> &str {
    value.as_str().expect("text")
}

// ---- presets ------------------------------------------------------------------------------------

use crate::presets::{
    OPENAI_COMPATIBLE_NPM, PROVIDER_PRESETS, ProviderPreset, codex_key_allowed,
    codex_model_allowed, codex_models, codex_verdict, provider_preset,
};

/// The recorded `preset`: an id, or `null` for none (a custom provider).
fn preset(input: &Value) -> Option<&'static ProviderPreset> {
    input["preset"].as_str().and_then(provider_preset)
}

#[test]
fn preset_table() {
    replay("presetTable", |input| match text(input) {
        "PROVIDER_PRESETS" => {
            let list = PROVIDER_PRESETS.iter().map(ProviderPreset::to_value);
            Value::String(crate::js::stringify(&Value::Array(list.collect())))
        }
        "OPENAI_COMPATIBLE_NPM" => json!(OPENAI_COMPATIBLE_NPM),
        "denyModels" => PROVIDER_PRESETS
            .iter()
            .filter_map(|preset| match preset.codex {
                Some(crate::presets::CodexSupport::Documented {
                    deny_models: Some(deny),
                    ..
                }) => Some(json!([
                    preset.id,
                    format!("/{}/{}", deny.source, deny.flags)
                ])),
                _ => None,
            })
            .collect(),
        other => panic!("constant {other}"),
    });
}

#[test]
fn provider_presets() {
    replay("providerPreset", |input| {
        provider_preset(text(input)).map_or(Value::Null, |preset| {
            Value::String(crate::js::stringify(&preset.to_value()))
        })
    });
}

#[test]
fn codex_rules() {
    replay("codexKeyAllowed", |input| {
        json!(codex_key_allowed(preset(input), text(&input["key"])))
    });
    replay("codexModelAllowed", |input| {
        json!(codex_model_allowed(preset(input), text(&input["model"])))
    });
    replay("codexModels", |input| {
        let models: Vec<&str> = input["models"]
            .as_array()
            .expect("models")
            .iter()
            .map(text)
            .collect();
        json!(codex_models(preset(input), &models))
    });
    replay("codexVerdict", |input| {
        codex_verdict(
            preset(input),
            text(&input["responses"]),
            input["experimental"].as_bool().expect("a flag"),
            input.get("key").map(text),
        )
        .to_value()
    });
}

// ---- model ids ----------------------------------------------------------------------------------

use crate::model_manifest_schema::{
    CLAUDE_MODEL_ID, MANIFEST_ENGINES, ManifestEngine, is_claude_model_id, parse_model_manifest,
};

#[test]
fn model_ids() {
    replay("engineConstants", |input| match text(input) {
        "MANIFEST_ENGINES" => json!(MANIFEST_ENGINES),
        "ENGINE_MODEL_ID" => ManifestEngine::ALL
            .iter()
            .map(|engine| json!(engine.model_id_rule()))
            .collect(),
        "CLAUDE_MODEL_ID" => json!(CLAUDE_MODEL_ID),
        other => panic!("constant {other}"),
    });
    replay("engineModelId", |input| {
        let engine = ManifestEngine::from_name(text(&input["engine"])).expect("an engine");
        json!(engine.takes_model_id(text(&input["id"])))
    });
    replay("claudeModelId", |input| {
        json!(is_claude_model_id(text(input)))
    });
}

// ---- parseModelManifest -------------------------------------------------------------------------

fn child<'a>(target: &'a mut Js, step: &Value) -> &'a mut Js {
    match (target, step) {
        (Js::Obj(entries), Value::String(key)) => {
            let found = entries.iter_mut().find(|(name, _)| name == key);
            &mut found.expect("a key on the path").1
        }
        (Js::Arr(items), Value::Number(index)) => {
            &mut items[index.as_u64().expect("an index") as usize]
        }
        _ => panic!("no such path"),
    }
}

/// The recorded base with the case's patches applied.
fn patched(input: &Value) -> Js {
    let base = input["base"].as_u64().expect("a base") as usize;
    let mut value = parse(text(&cases("bases")[base]["output"])).expect("a base document");
    for patch in input["patches"].as_array().expect("patches") {
        let path = patch[0].as_array().expect("a path");
        let (last, walk) = path.split_last().expect("a step");
        let target = walk.iter().fold(&mut value, child);
        match (target, last, patch.get(1)) {
            (Js::Obj(entries), Value::String(key), Some(set)) => {
                let set = parse(text(set)).expect("a value");
                match entries.iter_mut().find(|(name, _)| name == key) {
                    Some(slot) => slot.1 = set,
                    None => entries.push((key.clone(), set)),
                }
            }
            (Js::Obj(entries), Value::String(key), None) => entries.retain(|(name, _)| name != key),
            (Js::Arr(items), Value::Number(index), Some(set)) => {
                let set = parse(text(set)).expect("a value");
                let index = index.as_u64().expect("an index") as usize;
                if index == items.len() {
                    items.push(set);
                } else {
                    items[index] = set;
                }
            }
            _ => panic!("a patch the recorder does not write"),
        }
    }
    value
}

#[test]
fn model_manifest() {
    replay("manifest", |input| {
        let now = match input.get("nowMs") {
            Some(now) => count(Some(now)).expect("a time"),
            None => input["clock"].as_f64().expect("the clock"),
        };
        let strict = input["strict"].as_bool().expect("a flag");
        match parse_model_manifest(&patched(input), strict, now) {
            Ok(manifest) => json!({ "ok": true, "manifest": manifest.to_js().stringify(false) }),
            Err(error) => json!({ "ok": false, "error": error }),
        }
    });
}
