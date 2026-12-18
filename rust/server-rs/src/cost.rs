//! A turn's cost from the Claude CLI's running total (`server/drivers/claude.ts`,
//! `server/drivers/claude-cost-history.ts`).
//!
//! A `result` reports `total_cost_usd` and `modelUsage` for the whole session, including what
//! `--resume` restored. A turn's cost is the growth since the total the process's session carried
//! before. The last few totals of each session are kept in `claude-cost-history.json`, so a session
//! resumed in a new process is split back into turns.

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::js::stringify;

/// `COST_HISTORY_SESSIONS`, `COST_HISTORY_STATES`.
const SESSIONS: usize = 100;
const STATES: usize = 8;
pub const HISTORY_FILE: &str = "claude-cost-history.json";

/// `ClaudeCostSnapshot`: the running total, and per model `[input, cache read, cache write, output]`.
#[derive(Debug, Clone, PartialEq)]
pub struct CostSnapshot {
    pub total: f64,
    pub models: Vec<(String, [f64; 4])>,
}

impl CostSnapshot {
    fn counts(&self, model: &str) -> [f64; 4] {
        self.models
            .iter()
            .find(|(name, _)| name == model)
            .map_or([0.0; 4], |(_, counts)| *counts)
    }

    fn to_json(&self) -> Value {
        let models: Map<String, Value> = self
            .models
            .iter()
            .map(|(model, counts)| (model.clone(), json!(counts.map(number))))
            .collect();
        json!({ "total": number(self.total), "models": models })
    }

    /// `isCostSnapshot`.
    fn from_json(value: &Value) -> Option<Self> {
        let total = value.get("total")?.as_f64()?;
        let models = value
            .get("models")?
            .as_object()?
            .iter()
            .map(|(model, counts)| {
                let counts = counts.as_array().filter(|counts| counts.len() == 4)?;
                let mut four = [0.0; 4];
                for (slot, count) in four.iter_mut().zip(counts) {
                    *slot = count.as_f64()?;
                }
                Some((model.clone(), four))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self { total, models })
    }
}

/// A number as JSON holds it: a whole one without a fraction.
fn number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.0e15 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

/// `claudeCostSnapshot`: `None` unless the total is a finite number.
pub fn snapshot(total: Option<&Value>, model_usage: Option<&Value>) -> Option<CostSnapshot> {
    let total = total?.as_f64().filter(|total| total.is_finite())?;
    let count = |usage: &Value, key: &str| {
        usage
            .get(key)
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
            .unwrap_or(0.0)
    };
    let models = model_usage
        .and_then(Value::as_object)
        .map(|models| {
            models
                .iter()
                .filter(|(_, usage)| usage.is_object())
                .map(|(model, usage)| {
                    (
                        model.clone(),
                        [
                            count(usage, "inputTokens"),
                            count(usage, "cacheReadInputTokens"),
                            count(usage, "cacheCreationInputTokens"),
                            count(usage, "outputTokens"),
                        ],
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    Some(CostSnapshot { total, models })
}

/// `Number(x.toFixed(10))` for a number that is not negative: the nearest multiple of 1e-10 to the
/// number's exact value, the larger one on a tie.
fn fixed_10(x: f64) -> f64 {
    if !x.is_finite() || x < 0.0 || x >= 1.0e21 {
        return x;
    }
    // Rust prints a float's exact decimal expansion, so the digits after the tenth decide.
    let exact = format!("{x:.80}");
    let Some((whole, fraction)) = exact.split_once('.') else {
        return x;
    };
    let (kept, rest) = fraction.split_at(10);
    let up = rest.as_bytes().first().is_some_and(|digit| *digit >= b'5');
    let mut digits: Vec<u8> = format!("{whole}{kept}").into_bytes();
    if up {
        let mut at = digits.len();
        loop {
            if at == 0 {
                digits.insert(0, b'1');
                break;
            }
            at -= 1;
            if digits[at] == b'9' {
                digits[at] = b'0';
            } else {
                digits[at] += 1;
                break;
            }
        }
    }
    let split = digits.len() - 10;
    let text = format!(
        "{}.{}",
        String::from_utf8_lossy(&digits[..split]),
        String::from_utf8_lossy(&digits[split..])
    );
    text.parse().unwrap_or(x)
}

/// `turnCostFromRunningTotal`: the growth since `previous`, or the whole figure when the start is
/// unknown or the total went down.
pub fn turn_cost(total: Option<f64>, previous: Option<f64>) -> Option<f64> {
    let total = total?;
    match previous {
        Some(previous) if total >= previous => Some(fixed_10(total - previous)),
        _ => Some(total),
    }
}

/// `restoredCostBase`: the running total a resumed session carried before this process's first turn.
/// On `--resume` the CLI restores cost from an earlier state, not always the latest one seen.
/// `usage`: this turn's `[input, cache read, cache write, output]`.
pub fn restored_base(earlier: &[CostSnapshot], current: &CostSnapshot, usage: [f64; 4]) -> f64 {
    let nothing = CostSnapshot {
        total: 0.0,
        models: Vec::new(),
    };
    let mut exact: Option<f64> = None;
    let mut inside = 0.0;
    for state in std::iter::once(&nothing).chain(earlier) {
        let within = state.models.iter().all(|(model, counts)| {
            let now = current.counts(model);
            counts.iter().zip(now).all(|(n, now)| *n <= now)
        });
        if !within {
            continue;
        }
        inside = state.total;
        let growth: Vec<[f64; 4]> = current
            .models
            .iter()
            .map(|(model, counts)| {
                let before = state.counts(model);
                [
                    counts[0] - before[0],
                    counts[1] - before[1],
                    counts[2] - before[2],
                    counts[3] - before[3],
                ]
            })
            .collect();
        let mut summed = [0.0; 4];
        for counts in &growth {
            for (sum, n) in summed.iter_mut().zip(counts) {
                *sum += n;
            }
        }
        if growth.contains(&usage) || summed == usage {
            exact = Some(state.total);
        }
    }
    exact.unwrap_or(inside)
}

/// `readCostHistory`: each session's kept snapshots; anything unreadable is no history.
fn read_history(data_dir: &Path) -> Map<String, Value> {
    std::fs::read_to_string(data_dir.join(HISTORY_FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|parsed| match parsed {
            Value::Object(history) => Some(history),
            _ => None,
        })
        .unwrap_or_default()
        .into_iter()
        .map(|(id, states)| {
            let kept: Vec<Value> = states
                .as_array()
                .map(|states| {
                    states
                        .iter()
                        .filter(|state| CostSnapshot::from_json(state).is_some())
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            (id, Value::Array(kept))
        })
        .collect()
}

/// The snapshots kept for `session_id`.
pub fn history_of(data_dir: &Path, session_id: &str) -> Vec<CostSnapshot> {
    read_history(data_dir)
        .get(session_id)
        .and_then(Value::as_array)
        .map(|states| states.iter().filter_map(CostSnapshot::from_json).collect())
        .unwrap_or_default()
}

/// `recordCostState`: the session's newest snapshots, the session moved to the end, the oldest
/// sessions dropped. A failed write is ignored, as the original ignores it.
pub fn record(data_dir: &Path, session_id: &str, state: &CostSnapshot) {
    let mut history = read_history(data_dir);
    let mut states: Vec<Value> = history
        .get(session_id)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    states.push(state.to_json());
    let skip = states.len().saturating_sub(STATES);
    let states: Vec<Value> = states.into_iter().skip(skip).collect();
    history.shift_remove(session_id);
    history.insert(session_id.to_owned(), Value::Array(states));
    let drop = history.len().saturating_sub(SESSIONS);
    let old: Vec<String> = history.keys().take(drop).cloned().collect();
    for id in old {
        history.shift_remove(&id);
    }
    let _ = crate::store::write_atomic(
        &data_dir.join(HISTORY_FILE),
        &stringify(&Value::Object(history)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(total: f64, counts: [f64; 4]) -> CostSnapshot {
        CostSnapshot {
            total,
            models: vec![("claude-sonnet-5".to_owned(), counts)],
        }
    }

    #[test]
    fn a_turn_costs_the_growth_of_the_running_total() {
        assert_eq!(turn_cost(None, Some(0.01)), None);
        assert_eq!(turn_cost(Some(0.01), None), Some(0.01));
        assert_eq!(turn_cost(Some(0.02), Some(0.01)), Some(0.01));
        assert_eq!(turn_cost(Some(0.03), Some(0.02)), Some(0.01));
        // 0.3 - 0.2 is 0.09999999999999998 in a float: toFixed(10) gives 0.1.
        assert_eq!(turn_cost(Some(0.3), Some(0.2)), Some(0.1));
        // The total went down: the whole figure.
        assert_eq!(turn_cost(Some(0.01), Some(0.05)), Some(0.01));
        assert_eq!(turn_cost(Some(0.05), Some(0.05)), Some(0.0));
        // A tie goes up, as toFixed takes the larger: 1/2048 = 0.00048828125.
        assert_eq!(fixed_10(1.0 / 2048.0), 0.000_488_281_3);
        assert_eq!(fixed_10(0.999_999_999_99), 1.0);
        assert_eq!(fixed_10(12.5), 12.5);
    }

    #[test]
    fn a_snapshot_reads_the_result_frame() {
        let usage = json!({ "claude-sonnet-5": { "inputTokens": 10, "cacheReadInputTokens": 2, "cacheCreationInputTokens": 0, "outputTokens": 5 }, "odd": 5 });
        let read = snapshot(Some(&json!(0.01)), Some(&usage)).expect("a snapshot");
        assert_eq!(read, state(0.01, [10.0, 2.0, 0.0, 5.0]));
        assert_eq!(
            stringify(&read.to_json()),
            r#"{"total":0.01,"models":{"claude-sonnet-5":[10,2,0,5]}}"#
        );
        assert_eq!(snapshot(Some(&json!("0.01")), Some(&usage)), None);
        assert_eq!(snapshot(None, Some(&usage)), None);
        assert_eq!(
            snapshot(Some(&json!(1)), None),
            Some(CostSnapshot {
                total: 1.0,
                models: Vec::new()
            })
        );
    }

    #[test]
    fn a_resumed_session_starts_from_the_state_it_was_restored_to() {
        let turn = [10.0, 2.0, 0.0, 5.0];
        let earlier = [
            state(0.01, [10.0, 2.0, 0.0, 5.0]),
            state(0.02, [20.0, 4.0, 0.0, 10.0]),
        ];
        // The new process restored the latest state and ran one turn on it.
        assert_eq!(
            restored_base(&earlier, &state(0.03, [30.0, 6.0, 0.0, 15.0]), turn),
            0.02
        );
        // It restored the state before that one.
        assert_eq!(
            restored_base(&earlier, &state(0.02, [20.0, 4.0, 0.0, 10.0]), turn),
            0.01
        );
        // Nothing was restored: a first turn.
        assert_eq!(
            restored_base(&[], &state(0.01, [10.0, 2.0, 0.0, 5.0]), turn),
            0.0
        );
        // No state is exactly one turn back: the latest one the current totals contain.
        assert_eq!(
            restored_base(&earlier, &state(0.09, [90.0, 18.0, 0.0, 45.0]), turn),
            0.02
        );
    }

    #[test]
    fn the_history_keeps_the_newest_states_of_the_newest_sessions() {
        let dir = std::env::temp_dir().join(format!("orb-cost-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("a folder");
        assert!(history_of(&dir, "a").is_empty());
        for n in 1..=10 {
            record(
                &dir,
                "a",
                &state(f64::from(n) / 100.0, [10.0, 2.0, 0.0, 5.0]),
            );
        }
        record(&dir, "b", &state(0.01, [10.0, 2.0, 0.0, 5.0]));
        record(&dir, "a", &state(0.11, [10.0, 2.0, 0.0, 5.0]));
        let kept = history_of(&dir, "a");
        assert_eq!(kept.len(), STATES);
        assert_eq!(kept.last().map(|state| state.total), Some(0.11));
        assert_eq!(kept.first().map(|state| state.total), Some(0.04));
        // A session written again moves to the end.
        let text = std::fs::read_to_string(dir.join(HISTORY_FILE)).expect("the file");
        assert!(
            text.starts_with(
                r#"{"b":[{"total":0.01,"models":{"claude-sonnet-5":[10,2,0,5]}}],"a":["#
            )
        );
        for n in 0..SESSIONS {
            record(&dir, &format!("s{n}"), &state(0.01, [1.0, 0.0, 0.0, 1.0]));
        }
        assert!(history_of(&dir, "a").is_empty());
        assert!(history_of(&dir, "b").is_empty());
        assert_eq!(history_of(&dir, "s0").len(), 1);
        std::fs::write(dir.join(HISTORY_FILE), "[1]").expect("a broken file");
        assert!(history_of(&dir, "s0").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
