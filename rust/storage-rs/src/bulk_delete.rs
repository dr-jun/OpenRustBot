//! Faithful Rust port of `server/routes/bulk-delete.ts` (`F45`, `OpenMausBot v0.1.177`, `f02fb41`).
//!
//! Enforces the 500-item upper bound **before** deduplication, rejects empty or non-string entries,
//! and preserves first-seen order when deduplicating.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_BULK_DELETE_THREADS: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkDeleteRefusal {
    #[serde(rename = "threadId")]
    pub thread_id: String,
    pub reason: String,
}

/// Validates and deduplicates `body.threadIds` matching `bulkDeleteThreadIds` in `server/routes/bulk-delete.ts:6-14`.
pub fn bulk_delete_thread_ids(body: &Value) -> Result<Vec<String>, String> {
    let Some(obj) = body.as_object() else {
        return Err("body must be a JSON object".to_string());
    };
    let Some(ids) = obj.get("threadIds").and_then(Value::as_array) else {
        return Err(format!(
            "threadIds must be 1-{MAX_BULK_DELETE_THREADS} thread ids"
        ));
    };
    if ids.is_empty() || ids.len() > MAX_BULK_DELETE_THREADS {
        return Err(format!(
            "threadIds must be 1-{MAX_BULK_DELETE_THREADS} thread ids"
        ));
    }
    let mut seen = HashSet::with_capacity(ids.len());
    let mut out = Vec::with_capacity(ids.len());
    for item in ids {
        let Some(s) = item.as_str() else {
            return Err(format!(
                "threadIds must be 1-{MAX_BULK_DELETE_THREADS} thread ids"
            ));
        };
        if s.is_empty() {
            return Err(format!(
                "threadIds must be 1-{MAX_BULK_DELETE_THREADS} thread ids"
            ));
        }
        if seen.insert(s.to_string()) {
            out.push(s.to_string());
        }
    }
    Ok(out)
}
