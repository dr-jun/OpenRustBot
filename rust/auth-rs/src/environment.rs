//! Environment identity (`server/environment.ts`), pairing-link address rules
//! (`server/pairing-base.ts`, `electron/server-address.mjs`), self-hosted person names
//! (`server/own-home.ts`, `shared/bot-owner.ts`), and request-gate restriction hooks
//! (`server/routes/bot-link.ts`, `server/live-access.ts`).

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::LazyLock;

use base64::Engine;
use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::js;
use crate::record::{Scope, SessionRecord};
use crate::request::{RequestAuth, is_loopback_host};

/// The OpenMausBot version this port implements (Profile A, ADR-002).
pub const DEFAULT_SERVER_VERSION: &str = "0.1.177";

static UUID_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
        .expect("uuid regex must compile")
});

static PRIVATE_IPV6_ULA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^f[cd][0-9a-f]{0,2}:").expect("ula regex must compile"));
static PRIVATE_IPV6_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^fe[89ab][0-9a-f]?:").expect("link-local regex must compile"));
static DOTTED_DIGITS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9]+(\.[0-9]+){0,3}$").expect("dotted digits regex must compile")
});
static SINGLE_LABEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9-]+$").expect("single label regex must compile"));

fn random_uuid_v4() -> Result<String, String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

fn read_environment_id(file: &Path) -> Result<Option<String>, String> {
    let contents = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "Cannot read the existing environment identity at {}; refusing to replace it: {error}",
                file.display()
            ));
        }
    };
    let id = js::trim(&contents);
    if !UUID_PATTERN.is_match(id) {
        return Err(format!(
            "The existing environment identity at {} is not a valid UUID; refusing to replace it.",
            file.display()
        ));
    }
    Ok(Some(id.to_owned()))
}

/// `loadEnvironmentId(dataDir)` (`server/environment.ts:48-84`): reads `<dataDir>/environment-id`
/// or creates it once atomically via an exclusive temp file + `fsync` + hard link so an existing
/// identity is never replaced.
pub fn load_environment_id(data_dir: &Path) -> Result<String, String> {
    let file = data_dir.join("environment-id");
    if let Some(existing) = read_environment_id(&file)? {
        return Ok(existing);
    }

    let directory = file.parent().unwrap_or(data_dir);
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(directory)
        .map_err(|error| format!("Cannot create {}: {error}", directory.display()))?;

    let id = random_uuid_v4()?;
    let tmp_suffix = random_uuid_v4()?;
    let temporary_file = directory.join(format!(
        ".environment-id.{}.{tmp_suffix}.tmp",
        std::process::id()
    ));

    let published = (|| -> Result<String, String> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut handle = options
            .open(&temporary_file)
            .map_err(|error| format!("Cannot create temporary environment identity: {error}"))?;
        let line = format!("{id}\n");
        handle
            .write_all(line.as_bytes())
            .and_then(|()| handle.sync_all())
            .map_err(|error| format!("Cannot write temporary environment identity: {error}"))?;
        drop(handle);

        match std::fs::hard_link(&temporary_file, &file) {
            Ok(()) => Ok(id),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Some(winner) = read_environment_id(&file)? {
                    Ok(winner)
                } else {
                    Err(format!(
                        "The environment identity at {} disappeared while it was being created.",
                        file.display()
                    ))
                }
            }
            Err(error) => Err(format!(
                "Cannot publish environment identity at {}: {error}",
                file.display()
            )),
        }
    })();

    let _ = std::fs::remove_file(&temporary_file);
    published
}

/// `process.platform` as Node reports it.
pub fn node_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "freebsd") {
        "freebsd"
    } else if cfg!(target_os = "openbsd") {
        "openbsd"
    } else if cfg!(target_os = "android") {
        "android"
    } else {
        std::env::consts::OS
    }
}

/// `serverVersion()` (`server/environment.ts:94-105`): `OMB_APP_VERSION` when non-empty, else
/// [`DEFAULT_SERVER_VERSION`].
pub fn server_version(env: &HashMap<String, String>) -> String {
    env.get("OMB_APP_VERSION")
        .map(|v| js::trim(v))
        .filter(|v| !v.is_empty())
        .map_or_else(|| DEFAULT_SERVER_VERSION.to_owned(), str::to_owned)
}

/// `cliPrefix(env, script)` (`server/cli-invocation.ts:3-10`).
fn cli_prefix(env: &HashMap<String, String>, script: &str) -> String {
    if let Some(fixed) = env
        .get("OMB_CLI_PREFIX")
        .map(|v| js::trim(v))
        .filter(|v| !v.is_empty())
    {
        return fixed.to_owned();
    }
    if env.get("npm_lifecycle_event").map(String::as_str) == Some("omb") {
        return "pnpm omb".to_owned();
    }
    if script.contains("/_npx/")
        || script.contains("\\_npx\\")
        || script.contains("/_npx\\")
        || script.contains("\\_npx/")
    {
        return "npx openmausbot".to_owned();
    }
    "openmausbot".to_owned()
}

/// `serverInstall(env, script, docker)` (`server/environment.ts:117-123`).
pub fn server_install(
    env: &HashMap<String, String>,
    from_source: bool,
    docker: bool,
) -> &'static str {
    if env
        .get("OMB_PODMAN_SERVICE")
        .is_some_and(|v| !js::trim(v).is_empty())
    {
        return "podman-service";
    }
    let script = if from_source { "server/index.ts" } else { "" };
    let prefix = cli_prefix(env, script);
    if prefix.contains("docker") || docker {
        return "docker";
    }
    if prefix == "pnpm omb" || from_source {
        return "source";
    }
    if prefix == "npx openmausbot" {
        "npx"
    } else {
        "global"
    }
}

/// `OWNER_LENDING` (`server/environment.ts:127`).
pub fn owner_lending_value() -> Value {
    let mut out = Map::new();
    out.insert("sharedComputers".to_owned(), Value::Bool(true));
    out.insert("lendingDetails".to_owned(), Value::Bool(true));
    out.insert("commandTimeouts".to_owned(), Value::Bool(true));
    out.insert("longCommands".to_owned(), Value::Bool(true));
    out.insert("fileEdits".to_owned(), Value::Bool(true));
    out.insert("lentMcp".to_owned(), Value::Bool(true));
    out.insert("mcpCaller".to_owned(), Value::Bool(true));
    Value::Object(out)
}

/// Input to [`environment_descriptor`].
#[derive(Clone, Debug, Default)]
pub struct EnvironmentDescriptorInput<'a> {
    pub environment_id: &'a str,
    pub desktop_managed: bool,
    pub email_sign_in: bool,
    pub shared_computers: bool,
    pub cloud_home: bool,
    pub cloud_team: bool,
    pub own_home: bool,
    pub label: Option<&'a str>,
    pub from_source: bool,
    pub docker: bool,
}

/// Resolves the `label` of [`environment_descriptor`] (`input.label || OMB_ENVIRONMENT_LABEL ||
/// OMB_SERVER_NAME || os.hostname()`).
pub fn environment_label(label: Option<&str>, env: &HashMap<String, String>) -> String {
    fn non_empty(text: Option<&str>) -> Option<&str> {
        text.map(js::trim).filter(|s| !s.is_empty())
    }
    if let Some(found) = non_empty(label)
        .or_else(|| non_empty(env.get("OMB_ENVIRONMENT_LABEL").map(String::as_str)))
        .or_else(|| non_empty(env.get("OMB_SERVER_NAME").map(String::as_str)))
    {
        return found.to_owned();
    }
    gethostname::gethostname().to_string_lossy().into_owned()
}

/// `environmentDescriptor(input)` (`server/environment.ts:129-152`), preserving exact JSON key order.
pub fn environment_descriptor(
    input: &EnvironmentDescriptorInput<'_>,
    env: &HashMap<String, String>,
) -> Value {
    let mut caps = Map::new();
    caps.insert("remoteSessions".to_owned(), Value::Bool(true));
    if input.shared_computers {
        caps.insert("sharedComputers".to_owned(), Value::Bool(true));
        caps.insert("lendingDetails".to_owned(), Value::Bool(true));
        caps.insert("commandTimeouts".to_owned(), Value::Bool(true));
        caps.insert("longCommands".to_owned(), Value::Bool(true));
        caps.insert("fileEdits".to_owned(), Value::Bool(true));
    }
    if input.shared_computers && input.cloud_home {
        caps.insert("deviceLink".to_owned(), Value::Bool(true));
    }
    if input.shared_computers && !input.cloud_team {
        caps.insert("lentMcp".to_owned(), Value::Bool(true));
        caps.insert("mcpCaller".to_owned(), Value::Bool(true));
    }
    if input.shared_computers && input.cloud_home && !input.cloud_team {
        caps.insert("myChromeLink".to_owned(), Value::Bool(true));
        caps.insert("computerAsks".to_owned(), Value::Bool(true));
    }
    if input.cloud_home {
        caps.insert("cloudHome".to_owned(), Value::Bool(true));
        caps.insert("move".to_owned(), Value::from(1));
    }
    if input.own_home && !input.cloud_home {
        caps.insert("move".to_owned(), Value::from(1));
    }
    if input.cloud_home && input.cloud_team {
        caps.insert("cloudTeam".to_owned(), Value::Bool(true));
    }
    caps.insert(
        "selfUpdate".to_owned(),
        Value::from(if input.desktop_managed {
            "desktop-managed"
        } else {
            "operator"
        }),
    );
    if !input.desktop_managed {
        caps.insert(
            "install".to_owned(),
            Value::from(server_install(env, input.from_source, input.docker)),
        );
    }
    caps.insert("emailSignIn".to_owned(), Value::Bool(input.email_sign_in));
    caps.insert("jobs".to_owned(), Value::Bool(true));

    let mut out = Map::new();
    out.insert(
        "environmentId".to_owned(),
        Value::from(input.environment_id),
    );
    out.insert(
        "label".to_owned(),
        Value::from(environment_label(input.label, env)),
    );
    out.insert("platform".to_owned(), Value::from(node_platform()));
    out.insert("version".to_owned(), Value::from(server_version(env)));
    out.insert("capabilities".to_owned(), Value::Object(caps));
    Value::Object(out)
}

fn bare_host(host: &str) -> String {
    let trimmed = js::trim(host).to_lowercase();
    let stripped = trimmed.strip_prefix('[').unwrap_or(&trimmed);
    let stripped = stripped.strip_suffix(']').unwrap_or(stripped);
    stripped.strip_suffix('.').unwrap_or(stripped).to_owned()
}

fn ipv4_octets(host: &str) -> Option<[u8; 4]> {
    let mut octets = [0_u8; 4];
    let mut count = 0;
    for part in host.split('.') {
        if count >= 4
            || part.is_empty()
            || part.len() > 3
            || !part.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let n: u16 = part.parse().ok()?;
        if n > 255 {
            return None;
        }
        octets[count] = n as u8;
        count += 1;
    }
    (count == 4).then_some(octets)
}

/// `isPrivateHost(host)` (`electron/server-address.mjs:32-44`).
pub fn is_private_host(host: &str) -> bool {
    let name = bare_host(host);
    if name.is_empty() {
        return false;
    }
    if let Some([a, b, _, _]) = ipv4_octets(&name) {
        return a == 127
            || a == 10
            || (a == 172 && (16..=31).contains(&b))
            || (a == 192 && b == 168)
            || (a == 169 && b == 254)
            || (a == 100 && (64..=127).contains(&b));
    }
    if DOTTED_DIGITS.is_match(&name) {
        return false;
    }
    if name.contains(':') {
        return name == "::1"
            || PRIVATE_IPV6_ULA.is_match(&name)
            || PRIVATE_IPV6_LINK.is_match(&name);
    }
    if name == "localhost"
        || name.ends_with(".localhost")
        || [".ts.net", ".local", ".home.arpa"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
    {
        return true;
    }
    !name.contains('.') && SINGLE_LABEL.is_match(&name)
}

/// `signInMailTarget(configured, requestOrigin)` (`server/pairing-base.ts:6-17`):
/// The host an emailed sign-in code names: the configured address, else a private non-loopback one
/// the request came to. Anyone can ask for a code, so a public `Host` header they send is never
/// repeated in the email.
pub fn sign_in_mail_target(
    configured: Option<&str>,
    request_origin: Option<&str>,
) -> Option<String> {
    for (origin, must_be_private) in [(configured, false), (request_origin, true)] {
        let Some(origin) = origin.filter(|s| !s.is_empty()) else {
            continue;
        };
        let Ok(parsed) = Url::parse(origin) else {
            continue;
        };
        let Some(hostname) = parsed.host_str() else {
            continue;
        };
        let host = match parsed.port() {
            Some(port) => format!("{hostname}:{port}"),
            None => hostname.to_owned(),
        };
        if !must_be_private || (is_private_host(hostname) && !is_loopback_host(Some(&host))) {
            return Some(host);
        }
    }
    None
}

/// `pairingLinkBase(configured, requestOrigin)` (`server/pairing-base.ts:21-32`).
pub fn pairing_link_base(configured: Option<&str>, request_origin: Option<&str>) -> Option<String> {
    if let Some(configured) = configured.filter(|s| !s.is_empty()) {
        return Some(configured.to_owned());
    }
    let request_origin = request_origin.filter(|s| !s.is_empty())?;
    let parsed = Url::parse(request_origin).ok()?;
    let hostname = parsed.host_str()?;
    let host = match parsed.port() {
        Some(port) => format!("{hostname}:{port}"),
        None => hostname.to_owned(),
    };
    if is_loopback_host(Some(&host)) {
        return None;
    }
    let allowed =
        parsed.scheme() == "https" || (parsed.scheme() == "http" && is_private_host(hostname));
    allowed.then(|| parsed.origin().ascii_serialization())
}

/// `nameFromEmail(email)` (`shared/bot-owner.ts:53-56`).
pub fn name_from_email(email: &str) -> String {
    let raw_local = email.split('@').next().unwrap_or("");
    let mut spaced = String::with_capacity(raw_local.len());
    let mut prev_sep = false;
    for ch in raw_local.chars() {
        if matches!(ch, '.' | '_' | '-') {
            if !prev_sep {
                spaced.push(' ');
                prev_sep = true;
            }
        } else {
            spaced.push(ch);
            prev_sep = false;
        }
    }
    let trimmed = js::trim(&spaced);
    let local = if trimmed.is_empty() { email } else { trimmed };
    let mut out = String::with_capacity(local.len());
    let mut after_space = true;
    for ch in local.chars() {
        if after_space && ch.is_alphabetic() {
            for up in ch.to_uppercase() {
                out.push(up);
            }
            after_space = false;
        } else {
            out.push(ch);
            after_space = js::is_space(ch);
        }
    }
    out
}

/// `selfHostedPersonName(session, admins, profile)` (`server/own-home.ts:35-40`).
pub fn self_hosted_person_name(
    session: &SessionRecord,
    admins: &[String],
    profile_name: Option<&str>,
    profile_email: Option<&str>,
) -> String {
    let email = session
        .email
        .as_deref()
        .map(|e| js::trim(e).to_lowercase())
        .filter(|e| !e.is_empty());
    let sole_admin = admins.is_empty() || (admins.len() == 1 && !admins[0].starts_with('@'));
    let profile_mail = profile_email
        .map(|e| js::trim(e).to_lowercase())
        .filter(|e| !e.is_empty());
    let theirs = match email.as_deref() {
        Some(email) => {
            profile_mail.as_deref() == Some(email)
                || (sole_admin && admins.first().map(String::as_str) == Some(email))
        }
        None => sole_admin && !session.token && session.scopes.contains(&Scope::Admin),
    };
    if theirs && let Some(name) = profile_name.map(js::trim).filter(|n| !n.is_empty()) {
        return name.to_owned();
    }
    match email.as_deref() {
        Some(email) => name_from_email(email),
        None => js::trim(&session.label).to_owned(),
    }
}

/// `personKey(session)` (`server/person-key.ts:5-10`): hashes `email:<trimmed-lower>` when
/// `email` is non-empty, otherwise `session:<id>`, returning `p_<first 22 base64url chars>`.
pub fn person_key(session_id: &str, email: Option<&str>) -> String {
    let basis = match email.filter(|e| !e.is_empty()) {
        Some(email) => format!("email:{}", js::trim(email).to_lowercase()),
        None => format!("session:{session_id}"),
    };
    let digest = Sha256::digest(basis.as_bytes());
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    format!("p_{}", &encoded[..22])
}

/// `personKey(session)` for a [`SessionRecord`].
pub fn person_key_for_session(session: &SessionRecord) -> String {
    person_key(&session.id, session.email.as_deref())
}

/// `actorKey(auth)` (`server/index.ts:953-955`) for a personal self-hosted server
/// (`CLOUD_OWNER_KEY === null`): returns `Some(personKey(session))` for paired sessions and
/// `None` for loopback requests.
pub fn actor_key(auth: &RequestAuth) -> Option<String> {
    match auth {
        RequestAuth::Session { session, .. } => Some(person_key_for_session(session)),
        RequestAuth::Loopback { .. } => None,
    }
}

/// `linkSessionRefusal(session, method, path)` (`server/routes/bot-link.ts:44-47`).
pub fn link_session_refusal(session: &SessionRecord, method: &str, path: &str) -> Option<String> {
    if !session
        .user_id
        .as_deref()
        .is_some_and(|id| id.starts_with("bot-link:"))
    {
        return None;
    }
    let allowed = (method == "POST" && path == "/api/bot-link/sync")
        || ((method == "GET" || method == "PUT") && path == "/api/bot-link/file");
    if allowed {
        None
    } else {
        Some("This sign-in is only for the link between a computer and its Cloud.".to_owned())
    }
}

/// `liveScopeRefusal(cfg, method, path)` (`server/live-access.ts:40-45`).
pub fn live_scope_refusal(live_provider: Option<&str>, method: &str, path: &str) -> Option<String> {
    if !method.eq_ignore_ascii_case("POST") || path != "/api/live/session" {
        return None;
    }
    match live_provider {
        Some("azure") => Some(
            "Live calls here go through Azure OpenAI, so only an admin or the owner of this server can start one. Ask an admin if you need a call."
                .to_owned(),
        ),
        Some("fish") => Some(
            "Live calls here go through Fish Audio, so only an admin or the owner of this server can start one. Ask an admin if you need a call."
                .to_owned(),
        ),
        Some("gemini") => Some(
            "Live calls here go through Gemini, so only an admin or the owner of this server can start one. Ask an admin if you need a call."
                .to_owned(),
        ),
        Some("elevenlabs") => Some(
            "Live calls here go through ElevenLabs, so only an admin or the owner of this server can start one. Ask an admin if you need a call."
                .to_owned(),
        ),
        Some("custom") => Some(
            "Live calls here go through a custom endpoint, so only an admin or the owner of this server can start one. Ask an admin if you need a call."
                .to_owned(),
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::SCOPES;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("auth-rs-env-{tag}-{}", random_uuid_v4().unwrap()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn load_environment_id_creates_reuses_and_refuses_corrupt_file() {
        let dir = temp_dir("create");
        let first = load_environment_id(&dir).unwrap();
        assert!(UUID_PATTERN.is_match(&first));
        let raw = std::fs::read_to_string(dir.join("environment-id")).unwrap();
        assert_eq!(raw, format!("{first}\n"));
        assert_eq!(load_environment_id(&dir).unwrap(), first);

        // Corrupt file is never overwritten.
        std::fs::write(dir.join("environment-id"), "not-a-uuid\n").unwrap();
        let err = load_environment_id(&dir).unwrap_err();
        assert!(err.contains("is not a valid UUID; refusing to replace it."));
        assert_eq!(
            std::fs::read_to_string(dir.join("environment-id")).unwrap(),
            "not-a-uuid\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn environment_descriptor_key_order_and_own_home_move_capability() {
        let env = HashMap::from([("OMB_ENVIRONMENT_LABEL".to_owned(), "My Box".to_owned())]);
        let desc = environment_descriptor(
            &EnvironmentDescriptorInput {
                environment_id: "11111111-1111-4111-8111-111111111111",
                desktop_managed: false,
                email_sign_in: false,
                shared_computers: false,
                cloud_home: false,
                cloud_team: false,
                own_home: true,
                label: None,
                from_source: true,
                docker: false,
            },
            &env,
        );
        let top_keys: Vec<&str> = desc
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            top_keys,
            vec![
                "environmentId",
                "label",
                "platform",
                "version",
                "capabilities"
            ]
        );
        let cap_keys: Vec<&str> = desc["capabilities"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            cap_keys,
            vec![
                "remoteSessions",
                "move",
                "selfUpdate",
                "install",
                "emailSignIn",
                "jobs"
            ]
        );
        assert_eq!(desc["label"], "My Box");
        assert_eq!(desc["capabilities"]["move"], 1);
        assert_eq!(desc["capabilities"]["install"], "source");
    }

    #[test]
    fn pairing_link_base_matches_private_https_and_loopback_rules() {
        assert_eq!(
            pairing_link_base(Some("https://bot.example"), Some("http://192.168.1.5:8799")),
            Some("https://bot.example".to_owned())
        );
        assert_eq!(pairing_link_base(None, Some("http://127.0.0.1:8799")), None);
        assert_eq!(
            pairing_link_base(None, Some("https://127.0.0.1:8799")),
            None
        );
        assert_eq!(
            pairing_link_base(None, Some("http://example.com:8799")),
            None
        );
        assert_eq!(
            pairing_link_base(None, Some("https://example.com:8799")),
            Some("https://example.com:8799".to_owned())
        );
        assert_eq!(
            pairing_link_base(None, Some("http://192.168.1.20:8799")),
            Some("http://192.168.1.20:8799".to_owned())
        );
        assert_eq!(
            pairing_link_base(None, Some("http://mac-mini.local:8799")),
            Some("http://mac-mini.local:8799".to_owned())
        );
        assert_eq!(
            pairing_link_base(None, Some("http://100.64.1.2:8799")),
            Some("http://100.64.1.2:8799".to_owned())
        );

        assert_eq!(
            sign_in_mail_target(
                Some("https://bot.example:8443/app"),
                Some("http://192.168.1.5:8799")
            ),
            Some("bot.example:8443".to_owned())
        );
        assert_eq!(
            sign_in_mail_target(Some("not-a-url"), Some("http://192.168.1.5:8799")),
            Some("192.168.1.5:8799".to_owned())
        );
        assert_eq!(
            sign_in_mail_target(None, Some("https://evil.example")),
            None
        );
        assert_eq!(
            sign_in_mail_target(None, Some("http://127.0.0.1:8799")),
            None
        );
        assert_eq!(sign_in_mail_target(None, Some("http://[::1]:8799")), None);
        assert_eq!(
            sign_in_mail_target(None, Some("https://mac-mini.local:8799")),
            Some("mac-mini.local:8799".to_owned())
        );
    }

    #[test]
    fn self_hosted_person_name_and_refusals_match_original() {
        let mut admin = SessionRecord::new(
            "s1".to_owned(),
            "a".repeat(64),
            "MacBook".to_owned(),
            SCOPES.to_vec(),
            1.0,
            2.0,
        );
        assert_eq!(
            self_hosted_person_name(&admin, &[], Some("Kang"), None),
            "Kang"
        );
        admin.set_token();
        assert_eq!(
            self_hosted_person_name(&admin, &[], Some("Kang"), None),
            "MacBook"
        );
        let client = SessionRecord::new(
            "s2".to_owned(),
            "b".repeat(64),
            "Phone".to_owned(),
            vec![Scope::Client],
            1.0,
            2.0,
        );
        assert_eq!(
            self_hosted_person_name(&client, &[], Some("Kang"), None),
            "Phone"
        );
        assert_eq!(
            name_from_email("jane.doe_smith@example.com"),
            "Jane Doe Smith"
        );

        let mut link = SessionRecord::new(
            "s3".to_owned(),
            "c".repeat(64),
            "Link".to_owned(),
            SCOPES.to_vec(),
            1.0,
            2.0,
        );
        link.set_user_id("bot-link:comp1".to_owned());
        assert_eq!(
            link_session_refusal(&link, "POST", "/api/bot-link/sync"),
            None
        );
        assert_eq!(
            link_session_refusal(&link, "GET", "/api/bot-link/file"),
            None
        );
        assert_eq!(
            link_session_refusal(&link, "PUT", "/api/bot-link/file"),
            None
        );
        assert!(link_session_refusal(&link, "GET", "/api/bots").is_some());

        assert!(
            live_scope_refusal(Some("azure"), "POST", "/api/live/session")
                .unwrap()
                .contains("Azure OpenAI")
        );
        assert_eq!(
            live_scope_refusal(Some("openai"), "POST", "/api/live/session"),
            None
        );
        assert_eq!(
            live_scope_refusal(Some("azure"), "GET", "/api/live/session"),
            None
        );
    }

    #[test]
    fn person_key_and_actor_key_match_original_sha256_base64url() {
        // Exact SHA-256 base64url prefix verified against Node `createHash("sha256")`:
        // `session:s1` -> `p_...` (24 chars), `email:alice@example.test` trims & lowercases.
        let by_session = person_key("s1", None);
        assert_eq!(by_session.len(), 24);
        assert!(by_session.starts_with("p_"));
        assert_eq!(person_key("s1", Some("")), by_session);

        let by_email = person_key("s1", Some("  Alice@Example.Test  "));
        assert_eq!(by_email.len(), 24);
        assert!(by_email.starts_with("p_"));
        assert_eq!(
            by_email,
            person_key("different-id", Some("alice@example.test"))
        );
        assert_ne!(by_email, by_session);

        // Whitespace-only email is truthy in JS (`session.email ? "email:" + ...`) -> `"email:"`.
        let empty_email_digest = Sha256::digest(b"email:");
        let expected_empty_email = format!(
            "p_{}",
            &base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(empty_email_digest)[..22]
        );
        assert_eq!(person_key("s1", Some("   ")), expected_empty_email);

        let mut rec = SessionRecord::new(
            "sess-123".to_owned(),
            "a".repeat(64),
            "Phone".to_owned(),
            vec![Scope::Client],
            1.0,
            2.0,
        );
        let auth_session = RequestAuth::Session {
            scopes: rec.scopes.clone(),
            session: Box::new(rec.clone()),
            via: crate::request::AuthVia::Bearer,
        };
        assert_eq!(actor_key(&auth_session), Some(person_key("sess-123", None)));
        rec.email = Some("Ada@Example.Test".to_owned());
        let auth_email = RequestAuth::Session {
            scopes: rec.scopes.clone(),
            session: Box::new(rec),
            via: crate::request::AuthVia::Cookie,
        };
        assert_eq!(
            actor_key(&auth_email),
            Some(person_key("ignored", Some("ada@example.test")))
        );
        let auth_loopback = RequestAuth::Loopback {
            scopes: SCOPES.to_vec(),
            trust: Some(crate::request::LoopbackTrust::Owner),
            companion_device: None,
        };
        assert_eq!(actor_key(&auth_loopback), None);
    }
}
