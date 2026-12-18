//! Web panel framing probe (feature F48):
//! - `GET /api/web-panels/framing` (`server/routes/web-panels.ts`, `server/web-panel-framing.ts`)
//!
//! Refuses missing `url`/`origin` with `400`, and answers `200 {"framing":"unknown"}` offline for
//! invalid URLs, non-http(s) URLs, URLs carrying credentials, loopback names, and non-public IP
//! literals (matching `fetchPublicPage` / `addressClass` in `electron/egress-addresses.mjs`).
//!
//! Not ported (`501`):
//! - Outbound DNS lookup and HTTP header fetch against a live public web page.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use serde_json::json;

use crate::turn::App;

use super::table::{RouteHandler, RoutePattern, RouteSpec, Seg};
use super::{Answer, Incoming, json_answer};

pub(super) const ROUTES: &[RouteSpec] = &[RouteSpec {
    label: "GET /api/web-panels/framing",
    method: Some("GET"),
    pattern: RoutePattern::Exact(&[Seg::Lit("web-panels"), Seg::Lit("framing")]),
    paired_allowed: false,
    handler: RouteHandler::Sync(|app, req, _| app.get_web_panel_framing(&req)),
}];

fn err_json(status: u16, msg: &str) -> Answer {
    json_answer(status, json!({ "error": msg }))
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, d] = ip.octets();
    // Metadata: 169.254.169.254, 100.100.100.200
    if (a == 169 && b == 254 && c == 169 && d == 254)
        || (a == 100 && b == 100 && c == 100 && d == 200)
    {
        return false;
    }
    // Loopback: 127.0.0.0/8
    if a == 127 {
        return false;
    }
    // Reserved: 0.0.0.0/8, 198.18.0.0/15, 224.0.0.0/3
    if a == 0 || (a == 198 && (b & 0xfe) == 18) || a >= 224 {
        return false;
    }
    // Link-local: 169.254.0.0/16
    if a == 169 && b == 254 {
        return false;
    }
    // Private: 10.0.0.0/8, 100.64.0.0/10, 172.16.0.0/12, 192.168.0.0/16
    if a == 10
        || (a == 100 && (b & 0xc0) == 64)
        || (a == 172 && (b & 0xf0) == 16)
        || (a == 192 && b == 168)
    {
        return false;
    }
    true
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let segs = ip.segments();
    // IPv4-mapped ::ffff:0:0/96
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    // NAT64 well-known prefix 64:ff9b::/96
    if segs[0] == 0x0064
        && segs[1] == 0xff9b
        && segs[2] == 0
        && segs[3] == 0
        && segs[4] == 0
        && segs[5] == 0
    {
        let v4 = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_public_v4(v4);
    }
    // 6to4 2002::/16
    if segs[0] == 0x2002 {
        let v4 = Ipv4Addr::new(
            (segs[1] >> 8) as u8,
            (segs[1] & 0xff) as u8,
            (segs[2] >> 8) as u8,
            (segs[2] & 0xff) as u8,
        );
        return is_public_v4(v4);
    }
    // Metadata fd00:ec2::254
    if segs == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254] {
        return false;
    }
    // Loopback ::1
    if ip.is_loopback() {
        return false;
    }
    // Reserved: ::/96, 64:ff9b:1::/48, 2001::/32 (Teredo), ff00::/8
    if (segs[0..6] == [0, 0, 0, 0, 0, 0])
        || (segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001)
        || (segs[0] == 0x2001 && segs[1] == 0x0000)
        || (segs[0] & 0xff00) == 0xff00
    {
        return false;
    }
    // Link-local fe80::/10
    if (segs[0] & 0xffc0) == 0xfe80 {
        return false;
    }
    // Private fc00::/7
    if (segs[0] & 0xfe00) == 0xfc00 {
        return false;
    }
    true
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_localhost_name(host: &str) -> bool {
    let lower = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    lower == "localhost" || lower.ends_with(".localhost")
}

impl App {
    pub(super) fn get_web_panel_framing(&self, req: &Incoming<'_>) -> Answer {
        let mut page: Option<String> = None;
        let mut origin: Option<String> = None;
        for (k, v) in url::form_urlencoded::parse(req.query.as_bytes()) {
            match k.as_ref() {
                "url" if page.is_none() => page = Some(v.into_owned()),
                "origin" if origin.is_none() => origin = Some(v.into_owned()),
                _ => {}
            }
        }
        let Some(page) = page.filter(|s| !s.is_empty()) else {
            return err_json(400, "url and origin are required.");
        };
        let Some(_origin) = origin.filter(|s| !s.is_empty()) else {
            return err_json(400, "url and origin are required.");
        };
        let Ok(parsed) = url::Url::parse(&page) else {
            return json_answer(200, json!({ "framing": "unknown" }));
        };
        if (parsed.scheme() != "http" && parsed.scheme() != "https")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return json_answer(200, json!({ "framing": "unknown" }));
        }
        let Some(raw_host) = parsed.host_str() else {
            return json_answer(200, json!({ "framing": "unknown" }));
        };
        let host = raw_host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(raw_host);
        if let Ok(ip) = IpAddr::from_str(host) {
            if !is_public_ip(ip) {
                return json_answer(200, json!({ "framing": "unknown" }));
            }
        } else if is_localhost_name(host) {
            return json_answer(200, json!({ "framing": "unknown" }));
        }
        Answer::NotPorted(
            "checking framing headers of a live public web page (outbound fetch not ported)"
                .to_owned(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_public_ip_classification_matches_egress_policy() {
        for blocked in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.5.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.100.100.200",
            "0.0.0.0",
            "198.18.0.1",
            "224.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd00:ec2::254",
            "::ffff:127.0.0.1",
            "64:ff9b::10.0.0.1",
            "2002:7f00:0001::",
        ] {
            let ip = IpAddr::from_str(blocked).unwrap();
            assert!(!is_public_ip(ip), "{blocked} must be non-public");
        }
        for allowed in [
            "93.184.216.34",
            "1.1.1.1",
            "2606:2800:220:1:248:1893:25c8:1946",
        ] {
            let ip = IpAddr::from_str(allowed).unwrap();
            assert!(is_public_ip(ip), "{allowed} must be public");
        }
    }
}
