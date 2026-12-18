//! `claudeBilling` of `server/drivers/claude-billing.ts`: what a Claude instance's turns bill.
//! `claude -p` runs on an `ANTHROPIC_API_KEY` in its environment ahead of any login, billed per
//! token (2.1.303), as it does on the CLI's own API-key sign-in. Amazon Bedrock bills the AWS
//! account per token.
//!
//! The other export of that file, `claudeCallUsage` (one model call's usage from its stream), is
//! already ported as `call_usage` in [`crate::turn`] and is not written a second time here.
//!
//! Who calls it (not wired here): the Claude driver's engine status (`server/drivers/claude.ts`,
//! the `ProviderSnapshot` of an available instance: `{ state, version, ...auth, ...claudeBilling }`).

use std::collections::HashMap;

use serde_json::{Map, Value};

/// `claudeBilling(env, account)`: `{ billing }`, or `{ account, billing }` when the account is an
/// API key's, in the original's key order. `account` is the snapshot's `account` (`email`,
/// `organization`, `method`), absent when the CLI named none.
pub fn claude_billing(
    env: &HashMap<String, String>,
    account: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let mut out = Map::new();
    if env.get("CLAUDE_CODE_USE_BEDROCK").map(String::as_str) == Some("1") {
        out.insert("billing".into(), "metered".into());
        return out;
    }
    let api_key = env
        .get("ANTHROPIC_API_KEY")
        .is_some_and(|key| !key.is_empty());
    let signed_in_with_key =
        account.and_then(|account| account.get("method")) == Some(&Value::from("api-key"));
    if api_key || signed_in_with_key {
        // `{ ...account, method: "api-key" }`: a method already there keeps its place.
        let mut account = account.cloned().unwrap_or_default();
        account.insert("method".into(), "api-key".into());
        out.insert("account".into(), Value::Object(account));
        out.insert("billing".into(), "metered".into());
    } else {
        out.insert("billing".into(), "subscription".into());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_key_in_the_environment_is_metered() {
        let env = HashMap::from([("ANTHROPIC_API_KEY".to_owned(), "sk".to_owned())]);
        let account = json!({ "method": "login", "email": "a@b" });
        assert_eq!(
            Value::Object(claude_billing(&env, account.as_object())),
            json!({ "account": { "method": "api-key", "email": "a@b" }, "billing": "metered" })
        );
        assert_eq!(
            Value::Object(claude_billing(&HashMap::new(), None)),
            json!({ "billing": "subscription" })
        );
    }
}
