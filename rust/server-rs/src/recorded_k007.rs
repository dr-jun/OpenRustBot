//! Replays every answer `scripts/record-k007.mjs` recorded from the original's usage and cost
//! package (K007, feature F32; `tests/data/k007-cases.json`) and compares exactly.
//!
//! One group is recorded and not replayed here: `claudeCallUsage`, the original's answers for the
//! function `turn.rs` already ports as `call_usage` (private to that file, which this package does
//! not change). Replayed against it once with the function made `pub(crate)` for the run (not
//! committed): 1,025 of 1,037 answers alike; the 12 that differ are each a `message_delta` whose
//! `usage` is a list, which the original reads as an object (`typeof [] === "object"`) and reports
//! the call again, and the port does not.

use serde_json::{Value, json};

use crate::memory_upkeep::json::parse;

fn recorded() -> &'static Value {
    static CASES: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    CASES.get_or_init(|| {
        serde_json::from_str(include_str!("../tests/data/k007-cases.json"))
            .expect("recorded K007 cases")
    })
}

fn cases(group: &str) -> &'static [Value] {
    recorded()[group]
        .as_array()
        .unwrap_or_else(|| panic!("group {group} is recorded"))
}

/// Compares every case of `group` and reports all that differ at once.
fn replay(group: &str, answer: impl Fn(&Value) -> Value) {
    compare(group, cases(group), answer);
}

/// Compares each recorded case (`input`, `output`) with what `answer` gives for its input, and
/// reports all that differ at once (the first 20 of them in full).
pub(crate) fn compare(group: &str, all: &[Value], answer: impl Fn(&Value) -> Value) {
    let mut differ = Vec::new();
    for case in all {
        let got = answer(&case["input"]);
        if got != case["output"] {
            differ.push(format!(
                "input {}\n  original {}\n  port     {}",
                case["input"], case["output"], got
            ));
        }
    }
    assert!(
        differ.is_empty(),
        "{group}: {} of {} cases differ:\n{}",
        differ.len(),
        all.len(),
        differ
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(!all.is_empty(), "{group} has cases");
}

fn issues_json(issues: &[crate::zod::Issue]) -> Value {
    issues
        .iter()
        .map(|issue| json!({ "path": issue.path, "message": issue.message }))
        .collect()
}

#[test]
fn usage_caps_schema() {
    use crate::usage_caps_config::parse_usage_caps;
    replay("usageCaps", |input| {
        let value = parse(input.as_str().expect("JSON text")).expect("JSON");
        match parse_usage_caps(&value) {
            Ok(caps) => json!({ "ok": true, "data": caps.to_js().stringify(false) }),
            Err(issues) => json!({ "ok": false, "issues": issues_json(&issues) }),
        }
    });
}

/// A count as the recorder keeps it: a number, or `{ "$": "NaN" | "Infinity" | "-Infinity" | "-0" }`;
/// anything else is no number at all.
pub(crate) fn count(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::Object(tag) => tag.get("$").and_then(Value::as_str).map(|tag| match tag {
            "NaN" => f64::NAN,
            "Infinity" => f64::INFINITY,
            "-Infinity" => f64::NEG_INFINITY,
            "-0" => -0.0,
            other => panic!("tag {other}"),
        }),
        _ => None,
    }
}

fn price_list(index: &Value) -> crate::prices::PriceList {
    use crate::prices::ModelPrice;
    let text = cases("priceLists")[index.as_u64().expect("a list") as usize]["output"]
        .as_str()
        .expect("JSON text");
    let list: serde_json::Map<String, Value> = serde_json::from_str(text).expect("a price list");
    list.iter()
        .map(|(key, row)| {
            let rate = |name: &str| row.get(name).and_then(Value::as_f64);
            let price = ModelPrice {
                input_per_million: rate("inputPerMillion").expect("input"),
                output_per_million: rate("outputPerMillion").expect("output"),
                cached_input_per_million: rate("cachedInputPerMillion"),
            };
            (key.clone(), price)
        })
        .collect()
}

#[test]
fn price_for() {
    use crate::prices::price_for;
    replay("priceFor", |input| {
        let list = price_list(&input["list"]);
        let found = price_for(
            input["driverKind"].as_str().unwrap(),
            input["model"].as_str().unwrap(),
            &list,
        );
        found.map_or(Value::Null, |price| {
            let mut row = json!({
                "inputPerMillion": crate::js_text::number_value(price.input_per_million),
                "outputPerMillion": crate::js_text::number_value(price.output_per_million),
            });
            if let Some(cached) = price.cached_input_per_million {
                row["cachedInputPerMillion"] = crate::js_text::number_value(cached);
            }
            Value::String(crate::js::stringify(&row))
        })
    });
}

#[test]
fn billable_for() {
    use crate::prices::{PricedTurn, billable_for};
    replay("billableFor", |input| {
        let list = price_list(&input["list"]);
        let turn = &input["turn"];
        let priced = PricedTurn {
            driver_kind: turn["driverKind"].as_str().unwrap(),
            model: turn["model"].as_str().unwrap(),
            input: count(turn.get("input")).unwrap_or(f64::NAN),
            output: count(turn.get("output")).unwrap_or(f64::NAN),
            cached_input: count(turn.get("cachedInput")),
        };
        billable_for(&priced, &list).map_or(Value::Null, |cost| {
            Value::String(crate::js_text::number_string(cost))
        })
    });
}

#[test]
fn claude_billing() {
    use crate::drivers_claude_billing::claude_billing;
    replay("claudeBilling", |input| {
        let env: std::collections::HashMap<String, String> = input["env"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, value)| (key.clone(), value.as_str().unwrap().to_owned()))
            .collect();
        let billing = claude_billing(&env, input.get("account").and_then(Value::as_object));
        Value::String(crate::js::stringify(&Value::Object(billing)))
    });
}

/// The recorder's dependencies of `createUsageAttribution`.
struct Tables {
    threads: bool,
}

impl crate::usage_attribution::UsageAttributionDeps for Tables {
    fn section(&self, bot_id: &str) -> Option<String> {
        tables()["sections"][bot_id].as_str().map(str::to_owned)
    }
    fn routine_writer(&self, routine_id: &str) -> Option<String> {
        tables()["writers"][routine_id].as_str().map(str::to_owned)
    }
    fn thread_trigger(&self, thread_id: &str) -> Option<serde_json::Map<String, Value>> {
        if !self.threads {
            return None;
        }
        tables()["threadTriggers"][thread_id].as_object().cloned()
    }
}

fn tables() -> &'static Value {
    &cases("attributionDeps")[0]["output"]
}

#[test]
fn usage_attribution() {
    use crate::usage_attribution::{UsageAttribution, person_of};
    replay("usageAttribution", |input| {
        let mut attribution = UsageAttribution::new(Tables {
            threads: input["threadTrigger"].as_bool().unwrap(),
        });
        let mut outputs = Vec::new();
        for step in input["steps"].as_array().unwrap() {
            if let Some(fill) = step.get("fill") {
                let prefix = fill["prefix"].as_str().unwrap();
                for i in fill["from"].as_u64().unwrap()..fill["to"].as_u64().unwrap() {
                    let row = json!({ "botId": "b1", "trigger": { "kind": "user", "email": format!("u{i}@x.test") }, "turnId": format!("{prefix}{i}") });
                    attribution.attribute(row.as_object().unwrap());
                }
                continue;
            }
            let answer = attribution.attribute(step["row"].as_object().unwrap());
            let person = answer["trigger"]
                .as_object()
                .and_then(person_of)
                .cloned()
                .unwrap_or(Value::Null);
            outputs.push(
                json!({ "row": crate::js::stringify(&Value::Object(answer)), "person": person }),
            );
        }
        Value::Array(outputs)
    });
}

#[test]
fn usage_limits_tool() {
    use crate::agents_usage_tool::*;
    let result = |answer: ToolCallResult| Value::String(crate::js::stringify(&answer.to_value()));
    replay("usageLimitsArgs", |input| {
        let args = serde_json::from_str::<Value>(input.as_str().unwrap()).unwrap();
        match usage_limits_request(args.as_object().unwrap()) {
            Ok(path) => {
                let answer = usage_limits_answer(true, &json!({ "text": "fine" })).unwrap();
                json!({ "path": path, "result": result(answer) })
            }
            Err(refusal) => json!({ "path": null, "result": result(refusal) }),
        }
    });
    replay("usageLimitsAnswers", |input| {
        // `agents-client.ts`: what JSON.parse reads of the response, `{}` when it reads nothing.
        let body = crate::js_text::json_parse(input["body"].as_str().unwrap()).unwrap_or(json!({}));
        assert_eq!(
            usage_limits_request(&serde_json::Map::new()),
            Ok(ENGINE_LIMITS_PATH.to_owned())
        );
        match usage_limits_answer(input["ok"].as_bool().unwrap(), &body) {
            Ok(answer) => json!({ "result": result(answer) }),
            Err(message) => json!({ "throws": message }),
        }
    });
    replay("usageLimitsDefinition", |input| {
        assert_eq!(input, USAGE_LIMITS_TOOL);
        Value::String(crate::js::stringify(&usage_limits_tool_definition()))
    });
}

#[test]
fn usage_trace_detail() {
    use crate::usage_trace_detail::*;
    let text = |answer: Option<String>| answer.map_or(Value::Null, Value::String);
    replay("toolDetail", |input| {
        text(tool_detail(
            input["name"].as_str().unwrap(),
            input.get("input"),
            input.get("summary").and_then(Value::as_str),
        ))
    });
    replay("pageTitle", |input| text(page_title(input.get("output"))));
    replay("errorLine", |input| text(error_line(input.get("output"))));
    replay("detailConstants", |input| match input.as_str() {
        Some("DETAIL_MAX") => json!(DETAIL_MAX),
        Some("ERROR_MAX") => json!(ERROR_MAX),
        other => panic!("constant {other:?}"),
    });
}
