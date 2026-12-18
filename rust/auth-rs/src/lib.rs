//! The session registry and request authentication of OpenMausBot v0.1.177 (f02fb41,
//! `server/sessions.ts` and `server/request-auth.ts`) in Rust.
//!
//! A pairing code or its credential opens a session; the session's token is given once and only its
//! sha256 is kept, in `sessions.json`; a stream ticket stands in for the token where a header cannot
//! be set. Around them: the lockouts of wrong codes, the terms a session lives and renews by, what a
//! Team Cloud's Admin vouches for, membership by the sign-in list, and request authentication over
//! loopback, proxy, browser, companion, desktop, service, and session credentials.

pub mod cli_login;
pub mod companion;
pub mod environment;
pub mod js;
pub mod record;
pub mod request;
pub mod seats;
pub mod sessions;
pub mod signin;
pub mod text;

pub use cli_login::{
    CLI_LOGIN_MAX_WAITING, CLI_LOGIN_MAX_WAITING_PER_SOURCE, CLI_LOGIN_POLL_BODY_LIMIT,
    CLI_LOGIN_POLL_INTERVAL_MS, CLI_LOGIN_START_BODY_LIMIT, CLI_LOGIN_TTL_MS,
    CLI_LOGIN_UNCOLLECTED_MS, CliLogin, CliLoginResponse, CliLoginStartInput,
    clean_cli_login_label, cli_login_verifier_hash, is_cli_login_id,
};
pub use companion::{CompanionDenial, deny_reason as companion_deny_reason, is_companion_notice};
pub use environment::{
    DEFAULT_SERVER_VERSION, EnvironmentDescriptorInput, actor_key, environment_descriptor,
    environment_label, is_private_host, link_session_refusal, live_scope_refusal,
    load_environment_id, name_from_email, node_platform, owner_lending_value, pairing_link_base,
    person_key, person_key_for_session, self_hosted_person_name, server_install, server_version,
    sign_in_mail_target,
};
pub use record::{Authority, PublicSession, SCOPES, Scope, SessionRecord, TeamMember, TeamRole};
pub use request::{
    AuthVia, BOT_PROFILE_PATCH_FIELDS, BROWSER_SIGN_IN, BotAccessLevel, CLIENT_ALLOW, ClientRule,
    Feature, Features, HeaderValue, LoopbackTrust, LoopbackTrustInput, LoopbackTrustResolution,
    NodeHeaders, PROXY_HEADERS, PeerSocket, Request, RequestAuth, RequestAuthResult,
    ResolveOptions, SERVICE_ALLOW, ServiceRule, SessionCookieOptions, TEAM_LEFT_REFUSAL,
    accept_legacy_origins, admin_only_bot_setting, bearer_token, bot_profile_settings,
    clear_session_cookie, client_bot_patch_violation, client_group_patch_violation,
    fold_node_headers, from_browser, from_own_page, ipc_peer, is_allowed_origin, is_loopback_host,
    is_proxied, is_same_origin, label_from_user_agent, member_bot_create_violation,
    member_bot_patch_violation, network_peer, owner_or_admin, parse_cookies, parse_request_url,
    parse_request_url_with_base, proves_same_origin, request_origin, request_source,
    required_scope, resolve_loopback_trust, resolve_request_auth, sanitize_source,
    serialize_session_cookie, service_allowed, session_cookie_name,
};
pub use seats::seat_count;
pub use sessions::{
    Attempt, EmailScopes, Entropy, Exchange, ExchangeResult, Issue, Issued, Listener, OpenPairing,
    OpenedPairing, Options, PairingRequest, Policy, PublicPairing, SessionError, SessionRegistry,
    StreamTicket, Unreadable, cookie_max_age_seconds, days_ms, generate_pairing_code,
    generate_pairing_credential, is_pairing_credential, pairing_request, sha256_hex,
    system_entropy,
};
pub use signin::{
    EmailSignInAction, EmailSignInBodyInput, EmailSignInDecision, EmailSignInGate,
    SIGN_IN_ADMINS_ENV, SIGN_IN_MEMBERS_ENV, SignInAllowList, allow_list_from_config,
    allow_list_from_config_json, allowed_scopes, check_email_sign_in_body,
    check_email_sign_in_gate, email_scopes_for_list, email_scopes_snapshot,
    is_valid_email_otp_code, normalize_account_email, parse_allow_list, sign_in_enabled,
};
pub use text::{UserError, UserErrorKey, user_error};
