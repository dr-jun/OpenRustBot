//! Bot and thread working-folder validation (`server/bot-cwd.ts`).

use std::path::PathBuf;

use serde_json::Value;

use crate::js::trim;

/// Lexical POSIX `path.resolve(expanded)` for an already-absolute path (`starts_with('/')`):
/// collapses repeated slashes, resolves `.` and `..`, and drops trailing slashes except root `"/"`.
pub fn resolve_posix_abs(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// `validateBotCwd(input)` (`server/bot-cwd.ts:9-25`).
pub fn validate_bot_cwd(input: &Value) -> Result<Option<String>, String> {
    if input.is_null() {
        return Ok(None);
    }
    let Some(raw) = input.as_str() else {
        return Err("working folder must be a path".to_owned());
    };
    let trimmed = trim(raw);
    if trimmed.is_empty() {
        return Ok(None);
    }
    let expanded = if trimmed == "~" || trimmed.starts_with("~/") {
        let home = std::env::var("HOME").unwrap_or_default();
        format!("{home}{}", &trimmed[1..])
    } else {
        trimmed.to_owned()
    };
    if !expanded.starts_with('/') {
        return Err("working folder must be an absolute path".to_owned());
    }
    let cwd = resolve_posix_abs(&expanded);
    let meta = match std::fs::metadata(PathBuf::from(&cwd)) {
        Ok(meta) => meta,
        Err(_) => return Err(format!("that folder doesn't exist: {cwd}")),
    };
    if !meta.is_dir() {
        return Err(format!("that path is not a folder: {cwd}"));
    }
    Ok(Some(cwd))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_and_resolves_paths_like_original() {
        assert_eq!(validate_bot_cwd(&Value::Null), Ok(None));
        assert_eq!(validate_bot_cwd(&json!("   ")), Ok(None));
        assert_eq!(
            validate_bot_cwd(&json!(123)),
            Err("working folder must be a path".to_owned())
        );
        assert_eq!(
            validate_bot_cwd(&json!("relative/dir")),
            Err("working folder must be an absolute path".to_owned())
        );
        assert_eq!(resolve_posix_abs("/tmp//a/../b/"), "/tmp/b");
        assert_eq!(resolve_posix_abs("/../.."), "/");
        assert_eq!(
            validate_bot_cwd(&json!("/tmp/")),
            Ok(Some("/tmp".to_owned()))
        );
        let missing = "/nonexistent-orb-cwd-check-99999";
        assert_eq!(
            validate_bot_cwd(&json!(missing)),
            Err(format!("that folder doesn't exist: {missing}"))
        );
    }
}
