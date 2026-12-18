//! Unit tests for `auth_rs::request` and `auth_rs::companion` covering Rust-specific invariants,
//! allowlist sizes, header folding, URL edge cases, thread-safe legacy origins, and `Send` bounds.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use auth_rs::{
    AuthVia, BOT_PROFILE_PATCH_FIELDS, BROWSER_SIGN_IN, BotAccessLevel, CLIENT_ALLOW, Features,
    HeaderValue, LoopbackTrust, LoopbackTrustInput, NodeHeaders, OpenPairing, Options,
    PROXY_HEADERS, PeerSocket, Request, RequestAuth, ResolveOptions, SERVICE_ALLOW, Scope,
    SessionCookieOptions, SessionRegistry, TEAM_LEFT_REFUSAL, accept_legacy_origins,
    admin_only_bot_setting, bearer_token, bot_profile_settings, clear_session_cookie,
    client_bot_patch_violation, client_group_patch_violation, companion_deny_reason,
    fold_node_headers, from_browser, from_own_page, ipc_peer, is_allowed_origin,
    is_companion_notice, is_loopback_host, is_proxied, is_same_origin, label_from_user_agent,
    member_bot_create_violation, member_bot_patch_violation, network_peer, owner_or_admin,
    parse_cookies, parse_request_url, proves_same_origin, request_origin, request_source,
    required_scope, resolve_loopback_trust, resolve_request_auth, sanitize_source,
    serialize_session_cookie, service_allowed, session_cookie_name,
};
use serde_json::{Map, Value, json};

static LEGACY_LOCK: Mutex<()> = Mutex::new(());
static FOLDERS: AtomicU64 = AtomicU64::new(0);
const START: f64 = 1_790_000_000_000.0;

fn folder() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "orb-req-auth-{}-{}",
        std::process::id(),
        FOLDERS.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn req_with(headers: &[(&str, &str)], method: &str) -> Request {
    Request {
        method: Some(method.to_owned()),
        headers: fold_node_headers(headers.iter().copied()),
        socket: None,
    }
}

#[test]
fn allowlists_keep_every_row_and_ascii_regex_semantics() {
    assert_eq!(SERVICE_ALLOW.len(), 17);
    assert_eq!(CLIENT_ALLOW.len(), 146);
    assert_eq!(PROXY_HEADERS.len(), 8);
    assert_eq!(BOT_PROFILE_PATCH_FIELDS.len(), 15);
    assert_eq!(
        TEAM_LEFT_REFUSAL,
        "unauthorized: you are no longer in this team"
    );
    assert!(BROWSER_SIGN_IN.starts_with("unauthorized: this browser is not signed in."));

    // Non-ASCII letters/digits must NOT match JS `\w` or `\d`.
    assert!(!service_allowed("GET", "/api/threads/스레드/messages"));
    assert_eq!(
        required_scope("GET", "/api/bots/봇-1", Features::default()),
        Scope::Admin
    );
    assert_eq!(
        required_scope(
            "GET",
            "/api/bots/bot-1/data/cards/c_١٢/image",
            Features::default()
        ),
        Scope::Admin
    );
    assert_eq!(
        required_scope(
            "GET",
            "/api/threads/t1/evidence/abcd1234/step-١٢٣٤٥٦.jpg",
            Features::default()
        ),
        Scope::Admin
    );
    assert_eq!(
        required_scope("GET", "/api/bots/bot-1", Features::default()),
        Scope::Client
    );
    assert_eq!(
        required_scope("GET", "/api/bots/bot-1\n", Features::default()),
        Scope::Admin
    );
}

#[test]
fn node_header_folding_matches_node_rules() {
    let folded = fold_node_headers([
        ("Host", "127.0.0.1:8799"),
        ("host", "evil.example"),
        ("Authorization", "Bearer first"),
        ("AUTHORIZATION", "Bearer second"),
        ("Cookie", "a=1"),
        ("cookie", "b=2"),
        ("Origin", "http://a"),
        ("origin", "http://b"),
        ("X-Forwarded-For", "1.1.1.1"),
        ("x-forwarded-for", "2.2.2.2"),
        ("Set-Cookie", "s=1"),
        ("set-cookie", "s=2"),
        ("User-Agent", "ua1"),
        ("user-agent", "ua2"),
    ]);
    assert_eq!(folded.first("host"), Some("127.0.0.1:8799"));
    assert_eq!(folded.first("authorization"), Some("Bearer first"));
    assert_eq!(folded.first("cookie"), Some("a=1; b=2"));
    assert_eq!(folded.first("origin"), Some("http://a, http://b"));
    assert_eq!(folded.first("x-forwarded-for"), Some("1.1.1.1, 2.2.2.2"));
    assert_eq!(folded.first("user-agent"), Some("ua1"));
    assert_eq!(
        folded.get("set-cookie"),
        Some(&HeaderValue::Many(vec!["s=1".to_owned(), "s=2".to_owned()]))
    );
    let single_set_cookie = fold_node_headers([("Set-Cookie", "only=1")]);
    assert_eq!(
        single_set_cookie.get("set-cookie"),
        Some(&HeaderValue::Many(vec!["only=1".to_owned()]))
    );
}

#[test]
fn request_url_parsing_handles_tricky_targets() {
    let rel = parse_request_url(Some("/a/../api/bots?x=1"), 8799).unwrap();
    assert_eq!(rel.path(), "/api/bots");

    let encoded = parse_request_url(Some("/api/bots/foo%2Fbar"), 8799).unwrap();
    assert_eq!(encoded.path(), "/api/bots/foo%2Fbar");

    let proto_rel = parse_request_url(Some("//evil.example/api/bots"), 8799).unwrap();
    assert_eq!(proto_rel.path(), "/api/bots");

    let backslash = parse_request_url(Some(r"/api/bots\sub"), 8799).unwrap();
    assert_eq!(backslash.path(), "/api/bots/sub");

    let abs = parse_request_url(Some("https://other.example/api/events?ticket=t1"), 8799).unwrap();
    assert_eq!(abs.path(), "/api/events");
    assert_eq!(abs.query(), Some("ticket=t1"));

    assert!(parse_request_url(Some("http://[invalid"), 8799).is_err());
}

#[test]
fn loopback_origin_cookies_source_and_ua_helpers() {
    let _guard = LEGACY_LOCK.lock().unwrap();
    accept_legacy_origins(["https://old.example"]);

    assert!(is_loopback_host(Some("localhost:8799")));
    assert!(is_loopback_host(Some(" \u{feff}LOCALHOST.\u{a0}")));
    assert!(!is_loopback_host(Some("\u{85}localhost")));
    assert!(is_loopback_host(Some("[::1]:8799")));
    assert!(!is_loopback_host(Some("127.0.0.01")));

    assert!(is_allowed_origin(None));
    assert!(is_allowed_origin(Some("http://127.1:8799")));
    assert!(is_allowed_origin(Some("https://[::1]:8799")));
    assert!(!is_allowed_origin(Some("ftp://localhost")));

    let r = req_with(
        &[
            ("host", "home.example"),
            ("x-forwarded-proto", "https, http"),
            ("origin", "https://OLD.EXAMPLE "),
        ],
        "POST",
    );
    assert_eq!(request_origin(&r).as_deref(), Some("https://home.example"));
    assert!(is_same_origin(&r));
    assert!(proves_same_origin(&r));
    assert!(from_own_page(&r));
    assert!(is_proxied(&r));
    assert!(!from_browser(&r));
    assert!(!ipc_peer(&r));
    assert!(!network_peer(&r));

    let ipc = Request {
        method: Some("GET".to_owned()),
        headers: fold_node_headers([("x-forwarded-for", "1.2.3.4, 203.0.113.9")]),
        socket: Some(PeerSocket::default()),
    };
    assert!(ipc_peer(&ipc));
    assert!(is_proxied(&ipc));
    assert_eq!(request_source(&ipc), "203.0.113.9");
    assert_eq!(sanitize_source("!!!"), "unknown");

    assert_eq!(
        label_from_user_agent(Some("Mozilla/5.0 (Macintosh; Intel Mac OS X) Chrome/120.0")),
        "Chrome on Mac"
    );
    assert_eq!(label_from_user_agent(None), "Unnamed device");

    let cookies = parse_cookies(Some("a=1; b = 2=3 ; =bad; noeq"));
    assert_eq!(cookies.get("a").map(String::as_str), Some("1"));
    assert_eq!(cookies.get("b").map(String::as_str), Some("2=3"));
    assert_eq!(cookies.len(), 2);

    let auth_h = HeaderValue::One("  bearer\u{a0}tok123  ".to_owned());
    assert_eq!(bearer_token(Some(&auth_h)).as_deref(), Some("tok123"));
    assert_eq!(
        session_cookie_name(8799, "3f2a-uuid-like-id"),
        "omb_session_8799_3f2auuidlike"
    );
    assert_eq!(
        serialize_session_cookie(
            "c",
            "t",
            SessionCookieOptions {
                secure: true,
                max_age_seconds: 60.0
            }
        ),
        "c=t; Path=/; HttpOnly; SameSite=Lax; Max-Age=60; Secure"
    );
    assert_eq!(
        clear_session_cookie("c"),
        "c=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0"
    );

    accept_legacy_origins(Vec::<String>::new());
}

#[test]
fn body_validators_and_companion_routes() {
    assert_eq!(
        client_bot_patch_violation(&json!({"unread": true}), false, false),
        None
    );
    assert_eq!(
        client_bot_patch_violation(&json!([]), false, false).as_deref(),
        Some("body")
    );
    assert_eq!(
        member_bot_patch_violation(&json!({"unread": true}), BotAccessLevel::View, false, true),
        None
    );
    assert_eq!(
        member_bot_patch_violation(&json!({"pinned": true}), BotAccessLevel::View, false, true)
            .as_deref(),
        Some("pinned")
    );
    let mut fields: Map<String, Value> = serde_json::from_value(json!({
        "name": "Bot",
        "cwd": "/tmp"
    }))
    .unwrap();
    assert_eq!(admin_only_bot_setting(&fields).as_deref(), Some("cwd"));
    let kept = bot_profile_settings(&fields);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept.get("name"), Some(&json!("Bot")));

    fields.insert("settings".to_owned(), json!(null));
    assert_eq!(member_bot_create_violation(&fields).as_deref(), Some("cwd"));

    assert_eq!(
        client_group_patch_violation(&json!({"name": "Ops", "cwd": "/"})).as_deref(),
        Some("cwd")
    );

    assert_eq!(
        companion_deny_reason("POST", "/api/instances/claude.1/claude-update", true),
        None
    );
    assert!(companion_deny_reason("POST", "/api/instances/../claude-update", true).is_some());
    assert!(companion_deny_reason("POST", "/api/instances/.../claude-update", true).is_some());
    assert_eq!(
        companion_deny_reason("GET", "/API/ATTACHMENTS/photo_1.PNG", true),
        None
    );
    assert!(is_companion_notice("POST", "/api/live/device-revoked"));
    assert!(!is_companion_notice("GET", "/api/live/device-revoked"));
}

#[test]
fn resolve_request_auth_renews_returned_session_in_place() {
    let dir = folder();
    let clock = std::sync::Arc::new(std::sync::Mutex::new(START));
    let mut opts = Options::new(dir.join("data/sessions.json").to_string_lossy());
    let c = clock.clone();
    opts.now = Box::new(move || *c.lock().unwrap());
    let mut sessions = SessionRegistry::open(opts).unwrap();
    let opened = sessions.open_pairing(OpenPairing::default()).unwrap();
    let auth_rs::ExchangeResult::Opened { token, session } = sessions
        .exchange(&auth_rs::Exchange {
            code: opened.code,
            label: "Phone".to_owned(),
            source: "10.0.0.2".to_owned(),
            ..Default::default()
        })
        .unwrap()
    else {
        panic!("expected session");
    };

    // Advance past half of 30d TTL so renew() triggers.
    *clock.lock().unwrap() += 15.0 * 86_400_000.0 + 1.0;
    let expected_expires = *clock.lock().unwrap() + 30.0 * 86_400_000.0;

    let url = parse_request_url(Some("/api/bots"), 8799).unwrap();
    let req = req_with(&[("authorization", &format!("Bearer {token}"))], "GET");
    let res = resolve_request_auth(
        &req,
        &mut ResolveOptions {
            sessions: &mut sessions,
            cookie_name: "omb_session_8799_env",
            stream_path: "/api/events",
            url: &url,
            loopback_mutation_token: None,
            companion_mutation_token: None,
            features: Features::default(),
            loopback_trust: None,
            cli_owner_token: None,
            trust_local_browser: false,
            restricted: None,
            scope_refusal: None,
        },
    )
    .unwrap();
    match res.auth {
        Some(RequestAuth::Session {
            session: renewed,
            via,
            ..
        }) => {
            assert_eq!(via, AuthVia::Bearer);
            assert!(renewed.expires_at > session.expires_at);
            assert_eq!(renewed.expires_at, expected_expires);
            assert!(owner_or_admin(&RequestAuth::Session {
                session: renewed,
                via,
                scopes: vec![Scope::Admin, Scope::Client],
            }));
        }
        other => panic!("unexpected auth: {other:?}"),
    }

    let trust = resolve_loopback_trust(&LoopbackTrustInput {
        env: HashMap::new(),
        desktop_managed: false,
        hosted_workspace: true,
        cloud_home: false,
        from_source: false,
    });
    assert_eq!(trust.trust, LoopbackTrust::Service);
    assert!(!trust.local_browsers);

    let _ = NodeHeaders::new();
    let _ = std::fs::remove_dir_all(&dir);
}
