//! Sign-in allow-list of OpenMausBot v0.1.177 (f02fb41, `server/account-signin.ts` lines 10–35,
//! `server/sign-in-env.ts`, and `server/index.ts` lines 670–681).
//!
//! Email sign-in itself (`createEmailSignIn`, which talks to the control plane or an SMTP server)
//! is out of scope: a directory with a non-empty sign-in allow-list stays owned by the original.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::environment::sign_in_mail_target;
use crate::js;
use crate::record::Scope;
use crate::sessions::{Attempt, EmailScopes, SessionRegistry, Unreadable};
use crate::text::{UserErrorKey, user_error};

/// `SIGN_IN_ENV` (`server/sign-in-env.ts`): environment overrides for the sign-in allow-lists.
pub const SIGN_IN_ADMINS_ENV: &str = "OMB_SIGNIN_EMAILS";
pub const SIGN_IN_MEMBERS_ENV: &str = "OMB_SIGNIN_MEMBER_EMAILS";

/// Who may sign in. `a@b.com` is that address; `@b.com` is everyone at b.com.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SignInAllowList {
    pub admins: Vec<String>,
    pub members: Vec<String>,
}

/// `parseAllowList(value)` (`server/account-signin.ts:17`).
///
/// Splits on commas and JavaScript whitespace (`/[,\s]+/`), trims and lowercases each entry,
/// drops empty entries, and keeps order and duplicates as JavaScript does.
pub fn parse_allow_list(value: Option<&str>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    value
        .split(|c: char| c == ',' || js::is_space(c))
        .map(|entry| js::trim(entry).to_lowercase())
        .filter(|entry| !entry.is_empty())
        .collect()
}

/// `allowedScopes(rawEmail, list)` (`server/account-signin.ts:24`).
///
/// Maps an email address against `list.admins` (`["admin", "client"]`) and `list.members`
/// (`["client"]`). Entries starting with `@` match any address ending with that suffix that has at
/// least one character before it.
pub fn allowed_scopes(raw_email: &str, list: &SignInAllowList) -> Option<Vec<Scope>> {
    let email = js::trim(raw_email).to_lowercase();
    if !email.contains('@') {
        return None;
    }
    let matches = |entry: &String| -> bool {
        if entry.starts_with('@') {
            email.ends_with(entry.as_str()) && email.len() > entry.len()
        } else {
            entry.as_str() == email.as_str()
        }
    };
    if list.admins.iter().any(matches) {
        return Some(vec![Scope::Admin, Scope::Client]);
    }
    if list.members.iter().any(matches) {
        return Some(vec![Scope::Client]);
    }
    None
}

/// `signInEnabled(list)` (`server/account-signin.ts:33`).
pub fn sign_in_enabled(list: &SignInAllowList) -> bool {
    !list.admins.is_empty() || !list.members.is_empty()
}

/// `normalizeAccountEmail(value)` (`electron/control-plane-client.mjs:156-161`):
/// requires UTF-16 input length `<= 254`, trims JS whitespace, lowercases, and checks
/// `/^[^\s@]+@[^\s@]+\.[^\s@]+$/`.
pub fn normalize_account_email(value: &str) -> Option<String> {
    if js::utf16_len(value) > 254 {
        return None;
    }
    let email = js::trim(value).to_lowercase();
    if js::utf16_len(&email) > 254 {
        return None;
    }
    let (local, domain) = email.split_once('@')?;
    if local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || local.chars().any(js::is_space)
        || domain.chars().any(js::is_space)
    {
        return None;
    }
    // `^[^\s@]+\.[^\s@]+$` on `domain` (which already contains no whitespace or `@`):
    // there must be at least one `.` with at least one character on each side.
    // Use `char_indices()` rather than byte slicing so multibyte UTF-8 domains (`a@é.com`, `a@b.é`)
    // never panic on a mid-codepoint byte index.
    let has_inner_dot = domain
        .char_indices()
        .any(|(idx, ch)| ch == '.' && idx > 0 && idx + 1 < domain.len());
    if !has_inner_dot {
        return None;
    }
    Some(email)
}

/// Validates an email OTP code before delivery/verification (`electron/control-plane-client.mjs:319-324`
/// and `server/sign-in-mail.ts:91-93`): strips JS whitespace and `-`, checks `^\d{8}$`, and enforces
/// the control-plane client's 32-unit raw length cap when SMTP is not configured.
pub fn is_valid_email_otp_code(raw: &str, smtp_configured: bool) -> bool {
    if !smtp_configured && js::utf16_len(raw) > 32 {
        return false;
    }
    let stripped: String = raw
        .chars()
        .filter(|&c| c != '-' && !js::is_space(c))
        .collect();
    stripped.len() == 8 && stripped.bytes().all(|b| b.is_ascii_digit())
}

/// Which email sign-in route is being evaluated (`server/routes/email-sign-in.ts:20`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmailSignInAction {
    Start,
    Verify,
}

/// Pre-body gate result (`server/routes/email-sign-in.ts:22-40`).
#[derive(Clone, Debug, PartialEq)]
pub enum EmailSignInGate {
    Proceed,
    Refused { status: u16, body: Value },
}

/// Evaluates the exact pre-body decision order of `emailSignInRoute` (`server/routes/email-sign-in.ts:22-40`):
/// 1. `cloudHome` -> `403 { ...userError("serverError.cloud.personal"), code: "cloud_personal" }`
/// 2. non-JSON `content-type` -> `415 { error: "send the sign-in request as JSON (content-type: application/json)" }`
/// 3. `!signInEnabled(allowList)` -> `404 userError("serverError.email.notSetUp")`
/// 4. `!sessions.attemptAllowed(source)` -> `429 userError("serverError.signIn.tooMany", { seconds })`
pub fn check_email_sign_in_gate(
    cloud_home: bool,
    is_json_content_type: bool,
    allow_list: &SignInAllowList,
    source: &str,
    sessions: &SessionRegistry,
) -> EmailSignInGate {
    if cloud_home {
        let mut out = Map::new();
        user_error(UserErrorKey::CloudPersonal, None).write_into(&mut out);
        out.insert("code".to_owned(), Value::from("cloud_personal"));
        return EmailSignInGate::Refused {
            status: 403,
            body: Value::Object(out),
        };
    }
    if !is_json_content_type {
        return EmailSignInGate::Refused {
            status: 415,
            body: json!({
                "error": "send the sign-in request as JSON (content-type: application/json)"
            }),
        };
    }
    if !sign_in_enabled(allow_list) {
        return EmailSignInGate::Refused {
            status: 404,
            body: user_error(UserErrorKey::EmailNotSetUp, None).to_value(),
        };
    }
    if let Attempt::Locked { retry_after_ms } = sessions.attempt_allowed(source) {
        let seconds = (retry_after_ms / 1000.0).ceil();
        return EmailSignInGate::Refused {
            status: 429,
            body: user_error(
                UserErrorKey::SignInTooMany,
                Some(vec![("seconds", js::number(seconds))]),
            )
            .to_value(),
        };
    }
    EmailSignInGate::Proceed
}

/// Post-body decision before SMTP / control-plane OTP delivery (`server/routes/email-sign-in.ts:42-61`
/// and `server/account-signin.ts:72-137`).
#[derive(Clone, Debug, PartialEq)]
pub enum EmailSignInDecision {
    Refused {
        status: u16,
        body: Value,
    },
    /// Passed every local validation and allow-list check; actual SMTP / control-plane OTP
    /// delivery or verification is not ported (`501`).
    ReadyToDeliver {
        email: String,
        scopes: Vec<Scope>,
        target: Option<String>,
    },
}

/// Inputs to [`check_email_sign_in_body`].
pub struct EmailSignInBodyInput<'a> {
    pub action: EmailSignInAction,
    pub body: &'a Value,
    pub allow_list: &'a SignInAllowList,
    pub source: &'a str,
    pub public_url: Option<&'a str>,
    pub request_origin: Option<&'a str>,
    pub smtp_configured: bool,
}

/// Evaluates `emailSignIn.start` / `emailSignIn.verify` up to the external mail/control-plane
/// boundary (`server/routes/email-sign-in.ts:42-61`, `server/account-signin.ts:72-137`).
/// Notes a lockout failure on `source` when returning `403`, matching lines 46 and 57.
pub fn check_email_sign_in_body(
    input: EmailSignInBodyInput<'_>,
    sessions: &mut SessionRegistry,
) -> EmailSignInDecision {
    let raw_email = input
        .body
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or("");
    match input.action {
        EmailSignInAction::Start => {
            let Some(email) = normalize_account_email(raw_email) else {
                return EmailSignInDecision::Refused {
                    status: 400,
                    body: user_error(UserErrorKey::EmailInvalid, None).to_value(),
                };
            };
            let Some(scopes) = allowed_scopes(&email, input.allow_list) else {
                sessions.note_failure(input.source);
                return EmailSignInDecision::Refused {
                    status: 403,
                    body: user_error(UserErrorKey::EmailNotAllowed, None).to_value(),
                };
            };
            let target = sign_in_mail_target(input.public_url, input.request_origin);
            EmailSignInDecision::ReadyToDeliver {
                email,
                scopes,
                target,
            }
        }
        EmailSignInAction::Verify => {
            let Some(email) = normalize_account_email(raw_email) else {
                sessions.note_failure(input.source);
                return EmailSignInDecision::Refused {
                    status: 403,
                    body: user_error(UserErrorKey::EmailNotAllowed, None).to_value(),
                };
            };
            let Some(scopes) = allowed_scopes(&email, input.allow_list) else {
                sessions.note_failure(input.source);
                return EmailSignInDecision::Refused {
                    status: 403,
                    body: user_error(UserErrorKey::EmailNotAllowed, None).to_value(),
                };
            };
            let raw_code = input.body.get("code").and_then(Value::as_str).unwrap_or("");
            if !is_valid_email_otp_code(raw_code, input.smtp_configured) {
                return EmailSignInDecision::Refused {
                    status: 400,
                    body: user_error(UserErrorKey::EmailCodeFormat, None).to_value(),
                };
            }
            EmailSignInDecision::ReadyToDeliver {
                email,
                scopes,
                target: None,
            }
        }
    }
}

/// Builds a [`SignInAllowList`] from `config.signIn?.admins` and `config.signIn?.members` as
/// `server/index.ts:670-673` does (`parseAllowList(entries?.join(","))`).
pub fn allow_list_from_config(
    admins: Option<&[String]>,
    members: Option<&[String]>,
) -> SignInAllowList {
    let join = |entries: Option<&[String]>| entries.map(|items| items.join(","));
    SignInAllowList {
        admins: parse_allow_list(join(admins).as_deref()),
        members: parse_allow_list(join(members).as_deref()),
    }
}

/// Builds a [`SignInAllowList`] from raw `config.json` JSON and optional environment variables
/// (`OMB_SIGNIN_EMAILS`, `OMB_SIGNIN_MEMBER_EMAILS`), matching `server/config.ts:755-756` and
/// `server/index.ts:670-673`.
pub fn allow_list_from_config_json(
    config: &Value,
    env: Option<&HashMap<String, String>>,
) -> SignInAllowList {
    let read_list = |key: &str| -> Option<Vec<String>> {
        config
            .get("signIn")
            .and_then(|sign_in| sign_in.get(key))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
    };
    let mut admins = read_list("admins");
    let mut members = read_list("members");
    if let Some(env) = env {
        let env_admins = parse_allow_list(env.get(SIGN_IN_ADMINS_ENV).map(String::as_str));
        if !env_admins.is_empty() {
            admins = Some(env_admins);
        }
        let env_members = parse_allow_list(env.get(SIGN_IN_MEMBERS_ENV).map(String::as_str));
        if !env_members.is_empty() {
            members = Some(env_members);
        }
    }
    allow_list_from_config(admins.as_deref(), members.as_deref())
}

/// Wraps a [`SignInAllowList`] into an [`EmailScopes`] callback for [`crate::SessionRegistry`].
pub fn email_scopes_for_list(list: SignInAllowList) -> EmailScopes {
    Arc::new(move |email: &str| Ok(allowed_scopes(email, &list)))
}

/// Builds an `email_scopes_snapshot` callback for [`crate::Options::email_scopes_snapshot`],
/// matching `server/index.ts:676-679`.
pub fn email_scopes_snapshot<F>(load: F) -> Box<dyn Fn() -> Result<EmailScopes, Unreadable> + Send>
where
    F: Fn() -> Result<SignInAllowList, Unreadable> + Send + 'static,
{
    Box::new(move || Ok(email_scopes_for_list(load()?)))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::*;
    use crate::sessions::{Issue, Options, SessionRegistry};

    #[test]
    fn parses_allow_list_as_original() {
        assert_eq!(
            parse_allow_list(Some(
                " Her@Example.test, @Agentada.test\nstaff@example.test "
            )),
            vec!["her@example.test", "@agentada.test", "staff@example.test"]
        );
        assert_eq!(parse_allow_list(None), Vec::<String>::new());
        assert_eq!(parse_allow_list(Some("")), Vec::<String>::new());
        assert_eq!(
            parse_allow_list(Some(" , \t\r\n\u{00a0}\u{feff} , ")),
            Vec::<String>::new()
        );
        assert_eq!(
            parse_allow_list(Some("a@b.com, A@B.COM, @, @")),
            vec!["a@b.com", "a@b.com", "@", "@"]
        );
    }

    #[test]
    fn maps_addresses_and_domains_to_scopes() {
        let list = SignInAllowList {
            admins: vec!["her@example.test".into(), "@agentada.test".into()],
            members: vec!["staff@example.test".into(), "@partner.test".into()],
        };
        assert_eq!(
            allowed_scopes("HER@example.test", &list),
            Some(vec![Scope::Admin, Scope::Client])
        );
        assert_eq!(
            allowed_scopes("  anyone@agentada.test  ", &list),
            Some(vec![Scope::Admin, Scope::Client])
        );
        assert_eq!(
            allowed_scopes("staff@example.test", &list),
            Some(vec![Scope::Client])
        );
        assert_eq!(
            allowed_scopes("x@partner.test", &list),
            Some(vec![Scope::Client])
        );
        assert_eq!(allowed_scopes("x@evilagentada.test", &list), None);
        assert_eq!(allowed_scopes("x@agentada.test.evil", &list), None);
        assert_eq!(allowed_scopes("@agentada.test", &list), None);
        assert_eq!(allowed_scopes("stranger@example.test", &list), None);
        assert_eq!(allowed_scopes("no-at-sign", &list), None);
        assert!(sign_in_enabled(&list));
        assert!(!sign_in_enabled(&SignInAllowList::default()));

        let bare_at = SignInAllowList {
            admins: vec!["@".into()],
            members: vec![],
        };
        assert_eq!(allowed_scopes("@", &bare_at), None);
        assert_eq!(allowed_scopes("a@b", &bare_at), None);
        assert_eq!(
            allowed_scopes("a@", &bare_at),
            Some(vec![Scope::Admin, Scope::Client])
        );
    }

    #[test]
    fn builds_allow_list_from_config_and_env_and_drives_registry_snapshot() {
        let cfg = json!({
            "signIn": {
                "admins": ["Owner@Example.test, second@example.test"],
                "members": ["@team.example"]
            }
        });
        let empty_env = HashMap::from([
            (SIGN_IN_ADMINS_ENV.to_owned(), "  , ".to_owned()),
            (SIGN_IN_MEMBERS_ENV.to_owned(), String::new()),
        ]);
        let list = allow_list_from_config_json(&cfg, Some(&empty_env));
        assert_eq!(
            list,
            SignInAllowList {
                admins: vec!["owner@example.test".into(), "second@example.test".into()],
                members: vec!["@team.example".into()],
            }
        );

        let env_override = HashMap::from([(
            SIGN_IN_ADMINS_ENV.to_owned(),
            "EnvAdmin@Example.test".to_owned(),
        )]);
        let overridden = allow_list_from_config_json(&cfg, Some(&env_override));
        assert_eq!(overridden.admins, vec!["envadmin@example.test"]);
        assert_eq!(overridden.members, vec!["@team.example"]);

        let dir = std::env::temp_dir().join(format!(
            "orb-auth-signin-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("sessions.json").to_string_lossy().into_owned();
        let current = Arc::new(Mutex::new(list));
        let now = Arc::new(Mutex::new(1_790_000_000_000.0_f64));
        let mut opts = Options::new(file);
        let now_ref = now.clone();
        opts.now = Box::new(move || *now_ref.lock().expect("now"));
        let list_ref = current.clone();
        opts.email_scopes_snapshot = Some(email_scopes_snapshot(move || {
            Ok(list_ref.lock().expect("list").clone())
        }));
        opts.recheck_ms = 1_000.0;
        let mut registry = SessionRegistry::open(opts).expect("open registry");
        let issued = registry
            .issue(Issue {
                label: "Member".into(),
                scopes: vec![Scope::Client],
                email: Some("ada@team.example".into()),
                ..Default::default()
            })
            .expect("issue");
        assert!(
            registry
                .authenticate(Some(&issued.token))
                .expect("auth")
                .is_some()
        );
        // Removing from list takes effect after recheck_ms elapses.
        *current.lock().expect("list") = SignInAllowList::default();
        assert!(
            registry
                .authenticate(Some(&issued.token))
                .expect("cached within 1s")
                .is_some()
        );
        *now.lock().expect("now") += 1_000.0;
        assert!(
            registry
                .authenticate(Some(&issued.token))
                .expect("rechecked after 1s")
                .is_none()
        );
        registry.close().expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn email_normalization_otp_format_and_decision_order_match_original() {
        assert_eq!(
            normalize_account_email("  Alice@Example.Test  "),
            Some("alice@example.test".to_owned())
        );
        assert_eq!(normalize_account_email("a@.b.c"), Some("a@.b.c".to_owned()));
        assert_eq!(normalize_account_email("a@.b"), None);
        assert_eq!(normalize_account_email("a@b."), None);
        assert_eq!(normalize_account_email("a b@example.test"), None);
        assert_eq!(normalize_account_email("a@b@c.test"), None);
        assert_eq!(
            normalize_account_email(&format!("{}@b.com", "a".repeat(250))),
            None
        );

        assert!(is_valid_email_otp_code("1234-5678", false));
        assert!(is_valid_email_otp_code(" 1234 5678 ", false));
        assert!(!is_valid_email_otp_code("1234567", false));
        assert!(!is_valid_email_otp_code("1234567a", false));
        assert!(!is_valid_email_otp_code(
            &format!("{}12345678", " ".repeat(25)),
            false
        ));
        assert!(is_valid_email_otp_code(
            &format!("{}12345678", " ".repeat(25)),
            true
        ));

        let dir = std::env::temp_dir().join(format!(
            "orb-auth-email-order-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let now = Arc::new(Mutex::new(1_790_000_000_000.0_f64));
        let mut opts = Options::new(dir.join("sessions.json").to_string_lossy().into_owned());
        let now_ref = now.clone();
        opts.now = Box::new(move || *now_ref.lock().unwrap());
        let mut sessions = SessionRegistry::open(opts).unwrap();
        let empty = SignInAllowList::default();
        let populated = SignInAllowList {
            admins: vec!["admin@example.test".into()],
            members: vec!["@team.example".into()],
        };

        // 1. cloudHome 403 beats non-JSON 415 and disabled 404
        let gate = check_email_sign_in_gate(true, false, &empty, "198.51.100.1", &sessions);
        match gate {
            EmailSignInGate::Refused { status, body } => {
                assert_eq!(status, 403);
                assert_eq!(body["errorKey"], "serverError.cloud.personal");
                assert_eq!(body["code"], "cloud_personal");
            }
            EmailSignInGate::Proceed => panic!("expected 403"),
        }

        // 2. non-JSON 415 beats disabled 404
        let gate = check_email_sign_in_gate(false, false, &empty, "198.51.100.1", &sessions);
        assert!(matches!(gate, EmailSignInGate::Refused { status: 415, .. }));

        // 3. disabled 404 beats lockout 429
        for _ in 0..10 {
            sessions.note_failure("198.51.100.1");
        }
        let gate = check_email_sign_in_gate(false, true, &empty, "198.51.100.1", &sessions);
        match gate {
            EmailSignInGate::Refused { status, body } => {
                assert_eq!(status, 404);
                assert_eq!(body["errorKey"], "serverError.email.notSetUp");
            }
            EmailSignInGate::Proceed => panic!("expected 404"),
        }

        // 4. Enabled + locked -> 429 with ceiling seconds
        let gate = check_email_sign_in_gate(false, true, &populated, "198.51.100.1", &sessions);
        match gate {
            EmailSignInGate::Refused { status, body } => {
                assert_eq!(status, 429);
                assert_eq!(body["errorKey"], "serverError.signIn.tooMany");
                assert_eq!(body["errorParams"]["seconds"].as_f64(), Some(60.0));
                assert!(js::stringify(&body).contains(r#""seconds":60"#));
            }
            EmailSignInGate::Proceed => panic!("expected 429"),
        }

        // 5. Post-body Start checks: invalid email 400 (no lockout), notAllowed 403 (notes failure), allowed ReadyToDeliver
        let res = check_email_sign_in_body(
            EmailSignInBodyInput {
                action: EmailSignInAction::Start,
                body: &json!({ "email": "not-an-email" }),
                allow_list: &populated,
                source: "198.51.100.2",
                public_url: None,
                request_origin: None,
                smtp_configured: false,
            },
            &mut sessions,
        );
        assert!(matches!(
            res,
            EmailSignInDecision::Refused { status: 400, ref body }
                if body["errorKey"] == "serverError.email.invalid"
        ));

        let res = check_email_sign_in_body(
            EmailSignInBodyInput {
                action: EmailSignInAction::Start,
                body: &json!({ "email": "stranger@example.test" }),
                allow_list: &populated,
                source: "198.51.100.2",
                public_url: None,
                request_origin: None,
                smtp_configured: false,
            },
            &mut sessions,
        );
        assert!(matches!(
            res,
            EmailSignInDecision::Refused { status: 403, ref body }
                if body["errorKey"] == "serverError.email.notAllowed"
        ));

        let res = check_email_sign_in_body(
            EmailSignInBodyInput {
                action: EmailSignInAction::Start,
                body: &json!({ "email": "ada@team.example" }),
                allow_list: &populated,
                source: "198.51.100.2",
                public_url: None,
                request_origin: Some("http://192.168.1.9:8799"),
                smtp_configured: false,
            },
            &mut sessions,
        );
        assert_eq!(
            res,
            EmailSignInDecision::ReadyToDeliver {
                email: "ada@team.example".into(),
                scopes: vec![Scope::Client],
                target: Some("192.168.1.9:8799".into()),
            }
        );

        // 6. Post-body Verify checks: invalid email -> 403 notAllowed (NOT 400!), bad OTP -> 400 codeFormat, valid -> ReadyToDeliver
        let res = check_email_sign_in_body(
            EmailSignInBodyInput {
                action: EmailSignInAction::Verify,
                body: &json!({ "email": "bad", "code": "12345678" }),
                allow_list: &populated,
                source: "198.51.100.3",
                public_url: None,
                request_origin: None,
                smtp_configured: false,
            },
            &mut sessions,
        );
        assert!(matches!(
            res,
            EmailSignInDecision::Refused { status: 403, ref body }
                if body["errorKey"] == "serverError.email.notAllowed"
        ));

        let res = check_email_sign_in_body(
            EmailSignInBodyInput {
                action: EmailSignInAction::Verify,
                body: &json!({ "email": "admin@example.test", "code": "1234" }),
                allow_list: &populated,
                source: "198.51.100.3",
                public_url: None,
                request_origin: None,
                smtp_configured: false,
            },
            &mut sessions,
        );
        assert!(matches!(
            res,
            EmailSignInDecision::Refused { status: 400, ref body }
                if body["errorKey"] == "serverError.email.codeFormat"
        ));

        let res = check_email_sign_in_body(
            EmailSignInBodyInput {
                action: EmailSignInAction::Verify,
                body: &json!({ "email": "admin@example.test", "code": "1234-5678" }),
                allow_list: &populated,
                source: "198.51.100.3",
                public_url: None,
                request_origin: None,
                smtp_configured: false,
            },
            &mut sessions,
        );
        assert_eq!(
            res,
            EmailSignInDecision::ReadyToDeliver {
                email: "admin@example.test".into(),
                scopes: vec![Scope::Admin, Scope::Client],
                target: None,
            }
        );

        let _ = sessions.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_account_email_handles_multibyte_utf8_domains_without_panicking() {
        // Matches `electron/control-plane-client.mjs:156-161` (`/^[^\s@]+@[^\s@]+\.[^\s@]+$/`).
        assert_eq!(
            normalize_account_email("a@é.com").as_deref(),
            Some("a@é.com")
        );
        assert_eq!(normalize_account_email("a@b.é").as_deref(), Some("a@b.é"));
        assert_eq!(normalize_account_email("é@é.é").as_deref(), Some("é@é.é"));
        assert_eq!(
            normalize_account_email("A@É.COM").as_deref(),
            Some("a@é.com")
        );
        assert_eq!(
            normalize_account_email("a@한글.kr").as_deref(),
            Some("a@한글.kr")
        );
        assert_eq!(normalize_account_email("a@b.한").as_deref(), Some("a@b.한"));
        assert_eq!(normalize_account_email("a@.é"), None);
        assert_eq!(normalize_account_email("a@é."), None);
        assert_eq!(normalize_account_email("a@é"), None);
    }
}
