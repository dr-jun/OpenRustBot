//! The Rust port of `packages/phone-protocol/src/approval-mode.ts`.
//!
//! Pure Rust implementation matching OpenMausBot v0.1.177 (`f02fb41`) 5-level
//! approval policy and fail-closed security invariants.

#![forbid(unsafe_code)]

use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};

const APPROVAL_MODES: [&str; 5] = ["ask", "edits", "auto", "full", "custom"];

fn js_undefined() -> Value {
    json!({ "$undefined": true })
}

fn is_js_undefined(v: &Value) -> bool {
    v.as_object()
        .is_some_and(|m| m.len() == 1 && m.get("$undefined") == Some(&Value::Bool(true)))
}

fn is_nullish(v: &Value) -> bool {
    v.is_null() || is_js_undefined(v)
}

fn is_js_truthy(v: &Value) -> bool {
    if is_nullish(v) {
        return false;
    }
    match v {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Object(m) => {
            if m.len() == 1
                && let Some(Value::String(tag)) = m.get("$num")
            {
                return tag != "NaN" && tag != "-0";
            }
            true
        }
        Value::Array(_) => true,
        Value::Null => false,
    }
}

fn js_strict_eq(a: &Value, b: &Value) -> bool {
    if is_js_undefined(a) || is_js_undefined(b) {
        return is_js_undefined(a) && is_js_undefined(b);
    }
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => match (x.as_f64(), y.as_f64()) {
            (Some(fx), Some(fy)) => fx == fy,
            _ => x == y,
        },
        // Distinct deserialized objects/arrays are never `===` in JS.
        _ => false,
    }
}

fn approval_index(v: &Value) -> isize {
    let Some(s) = v.as_str() else {
        return -1;
    };
    APPROVAL_MODES
        .iter()
        .position(|&m| m == s)
        .map_or(-1, |idx| idx as isize)
}

fn approval_rank(v: &Value) -> Option<u8> {
    match v.as_str()? {
        "ask" => Some(0),
        "edits" => Some(1),
        "auto" => Some(2),
        "full" => Some(3),
        "custom" => Some(4),
        _ => None,
    }
}

fn get_prop(obj: &Value, key: &str) -> Result<Value, String> {
    if obj.is_null() {
        return Err(format!("Cannot read properties of null (reading '{key}')"));
    }
    if is_js_undefined(obj) {
        return Err(format!(
            "Cannot read properties of undefined (reading '{key}')"
        ));
    }
    if let Some(map) = obj.as_object()
        && let Some(val) = map.get(key)
    {
        return Ok(val.clone());
    }
    Ok(js_undefined())
}

fn default_mode_slot() -> &'static Mutex<Value> {
    static SLOT: OnceLock<Mutex<Value>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(Value::String("full".to_string())))
}

/// Port of `levelWithin` (`packages/phone-protocol/src/approval-mode.ts:10`).
pub fn level_within(level: Value, limit: Value) -> Result<bool, String> {
    if js_strict_eq(&level, &limit) {
        return Ok(true);
    }
    Ok(level.as_str() != Some("custom")
        && limit.as_str() != Some("custom")
        && approval_index(&level) < approval_index(&limit))
}

/// Port of `supportsApprovalMode` (`packages/phone-protocol/src/approval-mode.ts:22`).
pub fn supports_approval_mode(driver_kind: Option<String>, mode: Value) -> Result<bool, String> {
    if mode.as_str() == Some("custom") {
        return Ok(driver_kind.as_deref() == Some("codex"));
    }
    if mode.as_str() == Some("edits") {
        return Ok(matches!(
            driver_kind.as_deref(),
            Some("claudeAgent" | "grokAgent" | "antigravityAgent" | "qwenAgent" | "geminiAgent")
        ));
    }
    Ok(true)
}

/// Port of `modelSwitchNeedsAsk` (`packages/phone-protocol/src/approval-mode.ts:33`).
pub fn model_switch_needs_ask(
    mode: Value,
    from_driver: Option<String>,
    to_driver: Option<String>,
) -> Result<bool, String> {
    let supported = supports_approval_mode(to_driver.clone(), mode.clone())?;
    Ok(!supported || (mode.as_str() == Some("custom") && from_driver != to_driver))
}

/// Port of `hasNativeAutoReview` (`packages/phone-protocol/src/approval-mode.ts:41`).
pub fn has_native_auto_review(driver_kind: Option<String>) -> Result<bool, String> {
    Ok(matches!(
        driver_kind.as_deref(),
        Some("codex" | "claudeAgent" | "cursorAgent" | "grokAgent" | "qwenAgent")
    ))
}

/// Port of `threadApproval` (`packages/phone-protocol/src/approval-mode.ts:55`).
pub fn thread_approval(thread: Value, bot: Value) -> Result<Value, String> {
    let thread_mode = get_prop(&thread, "approvalMode")?;
    let approval_mode = if !is_nullish(&thread_mode) {
        thread_mode
    } else {
        let thread_auto_check = get_prop(&thread, "autoApprove")?;
        if is_js_undefined(&thread_auto_check) {
            get_prop(&bot, "approvalMode")?
        } else {
            js_undefined()
        }
    };

    let thread_auto = get_prop(&thread, "autoApprove")?;
    let auto_approve = if !is_nullish(&thread_auto) {
        thread_auto
    } else {
        get_prop(&bot, "autoApprove")?
    };

    let thread_allow = get_prop(&thread, "alwaysAllow")?;
    let always_allow = if !is_nullish(&thread_allow) {
        thread_allow
    } else {
        get_prop(&bot, "alwaysAllow")?
    };

    Ok(json!({
        "approvalMode": approval_mode,
        "autoApprove": auto_approve,
        "alwaysAllow": always_allow,
    }))
}

/// Port of `approvalModeWidens` (`packages/phone-protocol/src/approval-mode.ts:63`).
pub fn approval_mode_widens(from: Value, to: Value) -> Result<bool, String> {
    Ok(match (approval_rank(&from), approval_rank(&to)) {
        (Some(f), Some(t)) => t > f,
        _ => false,
    })
}

/// Port of `isApprovalMode` (`packages/phone-protocol/src/approval-mode.ts:67`).
pub fn is_approval_mode(value: Value) -> Result<bool, String> {
    Ok(approval_rank(&value).is_some())
}

/// Port of `setDefaultApprovalMode` (`packages/phone-protocol/src/approval-mode.ts:81`).
pub fn set_default_approval_mode(mode: Value) -> Result<(), String> {
    let mut guard = default_mode_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = mode;
    Ok(())
}

/// Port of `approvalModeFor` (`packages/phone-protocol/src/approval-mode.ts:87`).
pub fn approval_mode_for(bot: Value) -> Result<Value, String> {
    let grant = get_prop(&bot, "approvalGrant")?;
    let other_thread = if is_js_truthy(&grant)
        && let Some(grant_obj) = grant.as_object()
        && !is_js_undefined(&grant)
    {
        let thread_only_true = grant_obj.get("threadOnly") == Some(&Value::Bool(true));
        let grant_tid = grant_obj.get("threadId").and_then(Value::as_str);
        let bot_tid = get_prop(&bot, "threadId")?;
        let bot_tid_str = bot_tid.as_str();
        match (thread_only_true, grant_tid, bot_tid_str) {
            (true, Some(gt), Some(bt)) => gt != bt,
            _ => false,
        }
    } else {
        false
    };
    if is_js_truthy(&grant) && !other_thread {
        return Ok(Value::String("ask".to_string()));
    }
    let bot_mode = get_prop(&bot, "approvalMode")?;
    if is_approval_mode(bot_mode.clone())? {
        return Ok(bot_mode);
    }
    let auto_approve = get_prop(&bot, "autoApprove")?;
    if auto_approve == Value::Bool(true) {
        return Ok(Value::String("auto".to_string()));
    }
    if is_js_undefined(&bot_mode) {
        let guard = default_mode_slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        return Ok(guard.clone());
    }
    Ok(Value::String("ask".to_string()))
}

/// Port of `isEmergencyApprovalDowngrade` (`packages/phone-protocol/src/approval-mode.ts:107`).
pub fn is_emergency_approval_downgrade(current: Value, next: Value) -> Result<bool, String> {
    Ok(next.as_str() == Some("ask") && matches!(current.as_str(), Some("full" | "custom")))
}
