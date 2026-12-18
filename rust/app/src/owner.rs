//! Deployment eligibility (`personal_place`) and unowned loopback owner check (`owner_read`)
//! backed directly by `auth-rs` (`server/request-auth.ts`).
//!
//! When Rust owns the data directory, every HTTP route goes through `crate::auth::gate` (which
//! runs `auth_rs::resolve_request_auth` against the live `SessionRegistry`). When the original
//! owns the data directory (e.g., `RUST_ANYTHING_UNIT_OPENRUSTBOT_SERVER=original`), read-only
//! storage units still use `owner_read` to verify loopback owner reads without holding a session
//! registry of their own.

use std::net::SocketAddr;

use axum::http::request::Parts;
use axum::http::{HeaderMap, Method};

/// Whether this deployment is a personal self-hosted place whose rules are ported in Rust.
///
/// Any sign of Desktop mode, service-trust loopback, LAN listener, Hosted Workspace, Cloud Home,
/// Tailnet sharing, phone relay, tunnel socket, or enterprise license keeps the original as the
/// data directory's owner so its behavior stays untouched.
pub fn personal_place(
    env: impl Fn(&str) -> Option<String>,
    names: impl Iterator<Item = String>,
) -> bool {
    if env("OMB_DESKTOP_PARENT").as_deref() == Some("1") {
        return false;
    }
    match env("OMB_LOOPBACK_TRUST") {
        None => {}
        Some(raw)
            if matches!(
                auth_rs::js::trim(&raw).to_lowercase().as_str(),
                "" | "owner"
            ) => {}
        Some(_) => return false,
    }
    if env("OMB_LAN").as_deref() == Some("1") {
        return false;
    }
    if env("OMB_PHONE_RELAY").as_deref() == Some("1") {
        return false;
    }
    for key in ["OMB_TAILNET_NAME", "OMB_TUNNEL_SOCKET", "OMB_LICENSE_KEY"] {
        if env(key).is_some_and(|raw| !auth_rs::js::trim(&raw).is_empty()) {
            return false;
        }
    }
    !names
        .into_iter()
        .any(|name| name.starts_with("OMB_ADMIN_") || name.starts_with("OMB_CLOUD_"))
}

/// `CLOUD_HOME_MARKER` (`server/cloud-home.ts`): a data directory that was a Cloud home says so in
/// this file, whatever the environment holds.
pub fn marked_cloud_home(data_dir: &std::path::Path) -> bool {
    data_dir.join(".omb-cloud-home.json").exists()
}

/// Decodes raw HTTP header bytes as ISO-8859-1 (latin1), matching Node's `http` parser
/// (`IncomingMessage.headers`). Every byte `0x00..=0xFF` maps 1:1 to `U+0000..=U+00FF`, so
/// headers containing `>= 0x80` bytes are never dropped before authentication or content-type checks.
pub fn header_latin1(value: &axum::http::HeaderValue) -> String {
    value
        .as_bytes()
        .iter()
        .map(|&byte| char::from(byte))
        .collect()
}

/// Converts Axum request headers and peer address into `auth_rs::Request` using `fold_node_headers`.
pub fn to_auth_request(
    method: &Method,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
) -> auth_rs::Request {
    let decoded: Vec<(&str, String)> = headers
        .iter()
        .map(|(name, value)| (name.as_str(), header_latin1(value)))
        .collect();
    let pairs = decoded.iter().map(|(name, value)| (*name, value.as_str()));
    let socket = Some(match peer {
        Some(addr) => {
            let ip = addr.ip();
            auth_rs::PeerSocket {
                remote_address: Some(ip.to_string()),
                remote_family: Some(if ip.is_ipv4() { "IPv4" } else { "IPv6" }.to_owned()),
            }
        }
        // No peer address is no proof of a local caller (same as an IPC socket: `ipc_peer == true`).
        None => auth_rs::PeerSocket {
            remote_address: None,
            remote_family: None,
        },
    });
    auth_rs::Request {
        method: Some(method.as_str().to_owned()),
        headers: auth_rs::fold_node_headers(pairs),
        socket,
    }
}

/// Stateless owner read check used ONLY when the original owns the data directory and a read-only
/// Rust unit (`openmausbot_storage`) checks whether a `GET` request is an unauthenticated local
/// non-browser owner read, delegating every header/host/origin/proxy/browser rule to `auth-rs`.
pub fn owner_read(parts: &Parts, peer: Option<SocketAddr>) -> bool {
    if parts.method != Method::GET {
        return false;
    }
    let headers = &parts.headers;
    if parts.uri.path() == "/api/events"
        && parts.uri.query().is_some_and(|query| {
            url::form_urlencoded::parse(query.as_bytes())
                .find(|(key, _)| key == "ticket")
                .is_some_and(|(_, value)| !value.is_empty())
        })
    {
        return false;
    }
    // Any credential or internal openmausbot header stays with the original when unowned.
    if headers.contains_key("authorization")
        || headers.contains_key("cookie")
        || headers
            .keys()
            .any(|name| name.as_str().starts_with("x-openmausbot-"))
    {
        return false;
    }
    // Duplicate Host or Origin headers stay with the original when unowned.
    if headers.get_all("host").iter().count() != 1 || headers.get_all("origin").iter().count() > 1 {
        return false;
    }
    let req = to_auth_request(&parts.method, headers, peer);
    !auth_rs::is_proxied(&req)
        && auth_rs::is_loopback_host(req.headers.first("host"))
        && auth_rs::is_allowed_origin(req.headers.first("origin"))
        && !auth_rs::from_browser(&req)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;

    fn parts(method: &str, headers: &[(&str, &str)]) -> Parts {
        let mut request = Request::builder().method(method).uri("/api/search?q=x");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request.body(()).expect("a request").into_parts().0
    }

    fn local() -> Option<SocketAddr> {
        Some("127.0.0.1:50000".parse().unwrap())
    }

    #[test]
    fn the_owner_read_delegates_to_auth_rs() {
        let plain = [("host", "127.0.0.1:8799")];
        assert!(owner_read(&parts("GET", &plain), local()));
        assert!(owner_read(
            &parts(
                "GET",
                &[
                    ("host", "127.0.0.1:8799"),
                    ("origin", "http://127.0.0.1:8799")
                ]
            ),
            local()
        ));
        assert!(!owner_read(
            &parts("GET", &plain),
            Some("192.168.1.20:50000".parse().unwrap())
        ));
        assert!(!owner_read(&parts("GET", &plain), None));
        assert!(!owner_read(&parts("POST", &plain), local()));

        let refused: [&[(&str, &str)]; 12] = [
            &[("host", "example.com")],
            &[("host", "127.0.0.1:8799"), ("origin", "http://evil.test")],
            &[("host", "127.0.0.1:8799"), ("origin", "null")],
            &[
                ("host", "127.0.0.1:8799"),
                ("authorization", "Bearer omb_sess_x"),
            ],
            &[("host", "127.0.0.1:8799"), ("authorization", "Basic abc")],
            &[("host", "127.0.0.1:8799"), ("cookie", "omb_session=x")],
            &[("host", "127.0.0.1:8799"), ("x-forwarded-for", "1.2.3.4")],
            &[("host", "127.0.0.1:8799"), ("forwarded", "for=1.2.3.4")],
            &[
                ("host", "127.0.0.1:8799"),
                ("x-openmausbot-companion-auth", "t"),
            ],
            &[
                ("host", "127.0.0.1:8799"),
                ("sec-fetch-site", "same-origin"),
            ],
            &[("host", "127.0.0.1:8799"), ("sec-fetch-dest", "empty")],
            &[("host", "127.0.0.1:8799"), ("host", "example.com")],
        ];
        for headers in refused {
            assert!(!owner_read(&parts("GET", headers), local()), "{headers:?}");
        }
        assert!(!owner_read(&parts("GET", &[]), local()), "no Host");
    }

    #[test]
    fn only_a_personal_self_hosted_place_is_answered_here() {
        let place = |vars: &[(&str, &str)]| {
            let vars: Vec<(String, String)> = vars
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect();
            let lookup = vars.clone();
            personal_place(
                move |name| {
                    lookup
                        .iter()
                        .find(|(k, _)| k == name)
                        .map(|(_, v)| v.clone())
                },
                vars.into_iter().map(|(k, _)| k),
            )
        };
        assert!(place(&[]));
        assert!(place(&[
            ("OMB_DEV_TRUST_LOCAL_BROWSER", "1"),
            ("OMB_DATA_DIR", "/tmp/x")
        ]));
        assert!(place(&[("OMB_LOOPBACK_TRUST", " Owner ")]));
        assert!(place(&[("OMB_TAILNET_NAME", "   ")]));
        assert!(!place(&[("OMB_LOOPBACK_TRUST", "service")]));
        assert!(!place(&[("OMB_LOOPBACK_TRUST", "anything")]));
        assert!(!place(&[("OMB_DESKTOP_PARENT", "1")]));
        assert!(!place(&[("OMB_ADMIN_URL", "https://admin.example")]));
        assert!(!place(&[("OMB_CLOUD_ROLE", "home")]));
        assert!(!place(&[("OMB_LAN", "1")]));
        assert!(!place(&[("OMB_TAILNET_NAME", "my-box.tail.ts.net")]));
        assert!(!place(&[("OMB_PHONE_RELAY", "1")]));
        assert!(!place(&[("OMB_TUNNEL_SOCKET", "/tmp/tunnel.sock")]));
        assert!(!place(&[("OMB_LICENSE_KEY", "omb_lic_abc")]));
    }

    #[test]
    fn high_byte_headers_are_decoded_as_latin1_and_never_dropped() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "host",
            axum::http::HeaderValue::from_static("127.0.0.1:8799"),
        );
        headers.insert(
            "x-forwarded-for",
            axum::http::HeaderValue::from_bytes(b"\xe9, 203.0.113.9").unwrap(),
        );
        headers.insert(
            "origin",
            axum::http::HeaderValue::from_bytes(b"http://evil.example/\xe9").unwrap(),
        );
        headers.insert(
            "sec-fetch-site",
            axum::http::HeaderValue::from_bytes(b"\xe9").unwrap(),
        );
        headers.insert(
            "cookie",
            axum::http::HeaderValue::from_bytes(b"a=\xe9; omb_session_1_abc=tok123").unwrap(),
        );
        headers.insert(
            "authorization",
            axum::http::HeaderValue::from_bytes(b"Bearer omb_sess_abc\xe9").unwrap(),
        );
        headers.insert(
            "content-type",
            axum::http::HeaderValue::from_bytes(b"application/json; charset=\xe9").unwrap(),
        );

        let req = to_auth_request(&Method::GET, &headers, local());
        assert_eq!(
            req.headers.first("x-forwarded-for"),
            Some("\u{e9}, 203.0.113.9")
        );
        assert!(auth_rs::is_proxied(&req));
        assert!(!auth_rs::is_allowed_origin(req.headers.first("origin")));
        assert!(auth_rs::from_browser(&req));
        assert_eq!(
            auth_rs::parse_cookies(req.headers.first("cookie"))
                .get("omb_session_1_abc")
                .map(String::as_str),
            Some("tok123")
        );
        assert_eq!(
            auth_rs::bearer_token(req.headers.get("authorization")).as_deref(),
            Some("omb_sess_abc\u{e9}")
        );
        assert_eq!(
            req.headers.first("content-type"),
            Some("application/json; charset=\u{e9}")
        );
    }
}
