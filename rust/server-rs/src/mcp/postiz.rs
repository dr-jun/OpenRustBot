//! The Postiz connection the Apps card manages (`server/postiz/connection.ts`, `server/postiz/service.ts`,
//! F23): one `postiz` MCP server entry, set up for Postiz Cloud's sign-in or for a Postiz server's key
//! endpoint, and the status the card shows. Checking a key or a connection asks Postiz over the network,
//! which is not ported.

use std::sync::OnceLock;

use crate::js::trim;
use crate::memory_upkeep::json::Js;

use super::registry::{Server, Transport};

/// `POSTIZ_SERVER`.
pub const POSTIZ_SERVER: &str = "postiz";
/// `POSTIZ_CLOUD`.
pub const POSTIZ_CLOUD: &str = "https://api.postiz.com";
/// Postiz's MCP endpoint for clients that register themselves and sign in.
const SIGN_IN_PATH: &str = "/mcp-oauth-dynamic";
/// Postiz's MCP endpoint for an organisation API key.
const KEY_PATH: &str = "/mcp";
const LOOPBACK: &[&str] = &["127.0.0.1", "localhost", "[::1]"];

/// A refusal the card shows in the person's language (`userError(key)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserError {
    pub key: &'static str,
    pub text: &'static str,
}

pub const ADDRESS_HTTPS: UserError = UserError {
    key: "serverError.postiz.addressHttps",
    text: "Enter your Postiz server's address, starting with https://.",
};
pub const ADDRESS_NO_CREDENTIALS: UserError = UserError {
    key: "serverError.postiz.addressNoCredentials",
    text: "Leave any user name or password out of the Postiz address.",
};
pub const ADDRESS_NO_QUERY: UserError = UserError {
    key: "serverError.postiz.addressNoQuery",
    text: "Enter the Postiz address without anything after ? or #.",
};
pub const ADDRESS_LOCAL_HTTP: UserError = UserError {
    key: "serverError.postiz.addressLocalHttp",
    text: "Use an https:// address. Plain http:// works only for a Postiz server on this computer.",
};
pub const ADDRESS_USE_HTTPS: UserError = UserError {
    key: "serverError.postiz.addressUseHttps",
    text: "Use your Postiz server's https:// address.",
};
pub const ADDRESS_CONTAINS_KEY: UserError = UserError {
    key: "serverError.postiz.addressContainsKey",
    text: "That address has a key in it. Enter the server address alone, and paste the key in its own box.",
};
pub const ADMIN_ONLY: UserError = UserError {
    key: "serverError.postiz.adminOnly",
    text: "Only the owner or an admin can manage the Postiz connection.",
};
pub const KEY_ALONE: UserError = UserError {
    key: "serverError.postiz.keyAlone",
    text: "Paste the Postiz API key alone.",
};
pub const ADDRESS_AS_TEXT: UserError = UserError {
    key: "serverError.postiz.addressAsText",
    text: "Send the Postiz address as text.",
};

/// `taken`'s words.
pub const TAKEN: &str = "An MCP server named postiz is already set up in MCP servers. Remove it there to connect Postiz here.";

/// `url.search` or `url.hash` with something in it.
fn has_query(url: &url::Url) -> bool {
    url.query().is_some_and(|query| !query.is_empty())
        || url.fragment().is_some_and(|hash| !hash.is_empty())
}

fn has_credentials(url: &url::Url) -> bool {
    !url.username().is_empty() || url.password().is_some_and(|password| !password.is_empty())
}

/// `url.hostname`.
fn hostname(url: &url::Url) -> String {
    url.host_str().unwrap_or_default().to_owned()
}

/// `url.origin` of an http(s) address.
fn origin(url: &url::Url) -> String {
    url.origin().ascii_serialization()
}

/// `path.replace(/\/+$/u, "")`.
fn without_trailing_slashes(path: &str) -> &str {
    path.trim_end_matches('/')
}

/// `postizCloud(env)`: Postiz Cloud, or the stand-in `OMB_POSTIZ_CLOUD_URL` names.
pub fn cloud(override_url: Option<&str>) -> String {
    let given = trim(override_url.unwrap_or(""));
    if given.is_empty() {
        return POSTIZ_CLOUD.to_owned();
    }
    let Ok(url) = url::Url::parse(given) else {
        return POSTIZ_CLOUD.to_owned();
    };
    let allowed = url.scheme() == "https"
        || (url.scheme() == "http" && LOOPBACK.contains(&hostname(&url).as_str()));
    if allowed && !has_credentials(&url) && !has_query(&url) {
        format!("{}{}", origin(&url), without_trailing_slashes(url.path()))
    } else {
        POSTIZ_CLOUD.to_owned()
    }
}

/// `postizAddress(input, { loopback })`.
pub fn address(input: Option<&str>, loopback: bool, cloud: &str) -> Result<String, UserError> {
    static KEY_IN_PATH: OnceLock<regex::Regex> = OnceLock::new();
    static MCP_TAIL: OnceLock<regex::Regex> = OnceLock::new();
    let raw = trim(input.unwrap_or(""));
    if raw.is_empty() {
        return Ok(cloud.to_owned());
    }
    let Ok(url) = url::Url::parse(raw) else {
        return Err(ADDRESS_HTTPS);
    };
    if !matches!(url.scheme(), "https" | "http") {
        return Err(ADDRESS_HTTPS);
    }
    if has_credentials(&url) {
        return Err(ADDRESS_NO_CREDENTIALS);
    }
    if has_query(&url) {
        return Err(ADDRESS_NO_QUERY);
    }
    if url.scheme() == "http" && !(loopback && LOOPBACK.contains(&hostname(&url).as_str())) {
        return Err(if loopback {
            ADDRESS_LOCAL_HTTP
        } else {
            ADDRESS_USE_HTTPS
        });
    }
    let path = without_trailing_slashes(url.path());
    let key_in_path = KEY_IN_PATH
        .get_or_init(|| regex::Regex::new(r"/(?:mcp|sse)/[^/]+$").expect("postiz key pattern"));
    if key_in_path.is_match(path) {
        return Err(ADDRESS_CONTAINS_KEY);
    }
    let tail = MCP_TAIL.get_or_init(|| {
        regex::Regex::new(r"/mcp(?:-oauth(?:-[a-z]+)?)?$").expect("postiz mcp pattern")
    });
    Ok(format!("{}{}", origin(&url), tail.replace(path, "")))
}

/// `savedPostizAddress(postiz)`: the address a saved key belongs to.
pub fn saved_address(url_setting: Option<&str>, cloud: &str) -> String {
    address(url_setting, true, cloud).unwrap_or_else(|_| cloud.to_owned())
}

/// `postizSignInUrl()`.
pub fn sign_in_url(cloud: &str) -> String {
    format!("{cloud}{SIGN_IN_PATH}")
}

/// `postizKeyUrl(address)`.
pub fn key_url(address: &str) -> String {
    format!("{address}{KEY_PATH}")
}

/// `hostOf(address)`: its host, or the address itself when it does not parse.
pub fn host_of(address: &str) -> String {
    match url::Url::parse(address) {
        Ok(url) => match url.port() {
            Some(port) => format!("{}:{port}", hostname(&url)),
            None => hostname(&url),
        },
        Err(_) => address.to_owned(),
    }
}

/// `postizEntryMethod(server, postiz)`: how the card set the entry up, or none for a server it did not.
pub fn entry_method(
    server: &Server,
    url_setting: Option<&str>,
    cloud: &str,
) -> Option<&'static str> {
    let Transport::Remote {
        kind,
        url,
        headers,
        oauth,
    } = &server.transport
    else {
        return None;
    };
    if kind != "http" || headers.iter().any(|(_, value)| !value.is_empty()) || oauth.is_some() {
        return None;
    }
    if *url == sign_in_url(cloud) {
        return Some("sign-in");
    }
    if *url == key_url(&saved_address(url_setting, cloud)) {
        return Some("key");
    }
    let parsed = url::Url::parse(url).ok()?;
    (parsed.path().ends_with(KEY_PATH) && !has_query(&parsed) && !has_credentials(&parsed))
        .then_some("old-key")
}

/// `postizKeyHeaders(postiz, name, server)`: the key's header, only for the key endpoint it was saved for.
pub fn key_header(
    key: Option<&str>,
    url_setting: Option<&str>,
    name: &str,
    server_url: &str,
    cloud: &str,
) -> Option<(String, String)> {
    let key = trim(key?);
    if name != POSTIZ_SERVER
        || key.is_empty()
        || server_url != key_url(&saved_address(url_setting, cloud))
    {
        return None;
    }
    Some(("Authorization".to_owned(), format!("Bearer {key}")))
}

/// The `postiz` entry as `entry()` reads it.
#[derive(Debug, Clone)]
pub enum Entry {
    /// No server named postiz.
    None,
    /// One that is not a URL server, or does not parse.
    Other,
    Remote(Box<Server>),
}

/// What `status()` reads.
pub struct StatusOf<'a> {
    pub cloud: &'a str,
    pub key: &'a str,
    pub url_setting: Option<&'a str>,
    pub entry: &'a Entry,
    /// `authState("postiz", url)` of the entry.
    pub auth: &'static str,
}

/// `method()`: the entry's method, `taken` for a server named postiz the card did not set up.
pub fn method(of: &StatusOf<'_>) -> Option<&'static str> {
    match of.entry {
        Entry::None => None,
        Entry::Other => Some("taken"),
        Entry::Remote(server) => {
            Some(entry_method(server, of.url_setting, of.cloud).unwrap_or("taken"))
        }
    }
}

/// `status()` of a personal place (no team, no organisation policy, no key refused in this process).
pub fn status(of: &StatusOf<'_>) -> Js {
    let address = saved_address(of.url_setting, of.cloud);
    let mut out = vec![
        ("address".to_owned(), Js::string(&address)),
        ("host".to_owned(), Js::string(&host_of(&address))),
        ("selfHosted".to_owned(), Js::Bool(address != of.cloud)),
        ("keySaved".to_owned(), Js::Bool(!of.key.is_empty())),
        ("team".to_owned(), Js::Bool(false)),
        ("scope".to_owned(), Js::string("team")),
    ];
    let how = method(of);
    let (state, how): (&str, Option<&str>) = match (how, of.entry) {
        (Some("taken"), _) => ("taken", None),
        (Some(how @ "sign-in"), Entry::Remote(server)) => match of.auth {
            "needs-sign-in" => ("needs-sign-in", Some(how)),
            "signed-in" if server.enabled => ("connected", Some(how)),
            _ => ("not-connected", Some(how)),
        },
        (Some(how @ "key"), Entry::Remote(server)) => {
            if of.key.is_empty() || !server.enabled {
                ("not-connected", Some(how))
            } else {
                ("connected", Some(how))
            }
        }
        _ => ("not-connected", None),
    };
    out.push(("state".to_owned(), Js::string(state)));
    out.push(("how".to_owned(), how.map_or(Js::Null, Js::string)));
    Js::Obj(out)
}

/// `server(url, enabled)`: the entry the card writes.
pub fn card_entry(url: &str, enabled: bool) -> Js {
    Js::Obj(vec![
        ("type".to_owned(), Js::string("http")),
        ("url".to_owned(), Js::string(url)),
        ("headers".to_owned(), Js::Obj(Vec::new())),
        ("enabled".to_owned(), Js::Bool(enabled)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_the_originals() {
        let cloud = POSTIZ_CLOUD;
        assert_eq!(address(None, true, cloud).unwrap(), cloud);
        assert_eq!(
            address(Some(" https://postiz.example.com/api/mcp/ "), true, cloud).unwrap(),
            "https://postiz.example.com/api"
        );
        assert_eq!(
            address(Some("https://postiz.example.com/mcp/abc"), true, cloud),
            Err(ADDRESS_CONTAINS_KEY)
        );
        assert_eq!(
            address(Some("http://example.com"), true, cloud),
            Err(ADDRESS_LOCAL_HTTP)
        );
        assert_eq!(
            address(Some("http://localhost:5000/"), true, cloud).unwrap(),
            "http://localhost:5000"
        );
        assert_eq!(host_of("https://api.postiz.com"), "api.postiz.com");
    }
}
