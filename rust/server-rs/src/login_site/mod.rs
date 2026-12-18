//! `loginSite(host)` (`shared/logins.ts`): the site a host belongs to, `tldts`' `getDomain(name, {
//! allowPrivateDomains: true })` of the host in lower case without the root's trailing dot, or that name
//! itself when it has none (a loopback name, an address, a public suffix).
//!
//! A port of `tldts` 7.4.18 (`tldts-core`'s `parseImpl`, `extractHostname`, `isIp`, `isValidHostname`,
//! `getDomain`, and `tldts`' `suffixLookup`) over the public-suffix trie that version carries, written out
//! by `scripts/gen-login-site-trie.mjs` into `trie.rs`. The text is handled as JavaScript handles it, in
//! UTF-16 code units. `cases.json` holds what the original gives for 7,266 hosts made from that list.

mod trie;

use std::sync::OnceLock;

use trie::{
    EDGE_CHILD, EDGE_LENGTH, EDGE_START, EXCEPTIONS_ROOT, LABEL_TEXT, NODE_FLAGS, RULES_ROOT,
};

/// `RULE_TYPE.ICANN | RULE_TYPE.PRIVATE`: both kinds of rule count.
const ALLOWED: u8 = 1 | 2;

const DOT: u16 = b'.' as u16;
const COLON: u16 = b':' as u16;
const SLASH: u16 = b'/' as u16;
const BACKSLASH: u16 = b'\\' as u16;
const QUESTION: u16 = b'?' as u16;
const HASH: u16 = b'#' as u16;
const AT: u16 = b'@' as u16;
const DASH: u16 = b'-' as u16;
const UNDERSCORE: u16 = b'_' as u16;
const OPEN_BRACKET: u16 = b'[' as u16;
const CLOSE_BRACKET: u16 = b']' as u16;

/// What `suffix-trie.ts` works out once at load: each edge's label offset and djb2 hash, and each
/// node's `*` edge.
struct Edges {
    label: Vec<u16>,
    offset: Vec<usize>,
    hash: Vec<u32>,
    wildcard: Vec<Option<usize>>,
}

fn edges() -> &'static Edges {
    static EDGES: OnceLock<Edges> = OnceLock::new();
    EDGES.get_or_init(|| {
        let label: Vec<u16> = LABEL_TEXT.encode_utf16().collect();
        let mut offset = vec![0; EDGE_LENGTH.len()];
        let mut hash = vec![0; EDGE_LENGTH.len()];
        let mut wildcard = vec![None; NODE_FLAGS.len()];
        let mut at = 0usize;
        for node in 0..NODE_FLAGS.len() {
            for edge in usize::from(EDGE_START[node])..usize::from(EDGE_START[node + 1]) {
                offset[edge] = at;
                let end = at + usize::from(EDGE_LENGTH[edge]);
                let mut h: u32 = 5381;
                for i in (at..end).rev() {
                    h = h.wrapping_mul(33) ^ u32::from(label[i]);
                }
                hash[edge] = h;
                if EDGE_LENGTH[edge] == 1 && label[at] == u16::from(b'*') {
                    wildcard[node] = Some(edge);
                }
                at = end;
            }
        }
        Edges {
            label,
            offset,
            hash,
            wildcard,
        }
    })
}

fn label_equals(edges: &Edges, edge: usize, host: &[u16], start: usize, length: usize) -> bool {
    usize::from(EDGE_LENGTH[edge]) == length
        && edges.label[edges.offset[edge]..edges.offset[edge] + length]
            == host[start..start + length]
}

/// `findEdge`: the child edge of `node` labelled `host[start..start + length]`.
fn find_edge(
    edges: &Edges,
    node: usize,
    hash: u32,
    host: &[u16],
    start: usize,
    length: usize,
) -> Option<usize> {
    let mut lo = usize::from(EDGE_START[node]);
    let mut hi = usize::from(EDGE_START[node + 1]);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let value = edges.hash[mid];
        if value < hash {
            lo = mid + 1;
        } else if value > hash {
            hi = mid;
        } else {
            let mut e = mid as isize;
            while e >= lo as isize && edges.hash[e as usize] == hash {
                if label_equals(edges, e as usize, host, start, length) {
                    return Some(e as usize);
                }
                e -= 1;
            }
            let mut e = mid + 1;
            while e < hi && edges.hash[e] == hash {
                if label_equals(edges, e, host, start, length) {
                    return Some(e);
                }
                e += 1;
            }
            return None;
        }
    }
    None
}

/// `walk`: the deepest node a rule ends at, with the bounds of its left-most label.
fn walk(host: &[u16], root: usize) -> Option<(usize, usize, usize)> {
    let edges = edges();
    let mut node = root;
    let mut end = host.len();
    let mut hash: u32 = 5381;
    let mut matched = None;
    for i in (0..host.len()).rev() {
        let code = host[i];
        if code == DOT {
            let start = i + 1;
            let Some(edge) =
                find_edge(edges, node, hash, host, start, end - start).or(edges.wildcard[node])
            else {
                return matched;
            };
            node = usize::from(EDGE_CHILD[edge]);
            if NODE_FLAGS[node] & ALLOWED != 0 {
                matched = Some((node, start, end));
            }
            end = i;
            hash = 5381;
        } else {
            hash = hash.wrapping_mul(33) ^ u32::from(code);
        }
    }
    if let Some(edge) = find_edge(edges, node, hash, host, 0, end).or(edges.wildcard[node]) {
        node = usize::from(EDGE_CHILD[edge]);
        if NODE_FLAGS[node] & ALLOWED != 0 {
            matched = Some((node, 0, end));
        }
    }
    matched
}

/// `suffixLookup`: the public suffix of `host`.
fn public_suffix(host: &[u16]) -> &[u16] {
    if let Some((_, _, end)) = walk(host, EXCEPTIONS_ROOT) {
        return &host[(end + 1).min(host.len())..];
    }
    if let Some((_, start, _)) = walk(host, RULES_ROOT) {
        return &host[start..];
    }
    match host.iter().rposition(|&c| c == DOT) {
        Some(dot) => &host[dot + 1..],
        None => host,
    }
}

/// `String.prototype.lastIndexOf(".", from)`.
fn last_dot_at_or_before(host: &[u16], from: isize) -> Option<usize> {
    let from = from.max(0) as usize;
    let upto = from.min(host.len().saturating_sub(1));
    if host.is_empty() {
        return None;
    }
    (0..=upto).rev().find(|&i| host[i] == DOT)
}

/// `getDomain(suffix, hostname, options)` with no `validHosts`.
fn domain_of(suffix: &[u16], host: &[u16]) -> Option<Vec<u16>> {
    let leading = host.iter().take_while(|&&c| c == DOT).count();
    if suffix.len() == host.len() - leading {
        return None;
    }
    let index = host.len() as isize - suffix.len() as isize - 2;
    Some(match last_dot_at_or_before(host, index) {
        None => host.to_vec(),
        Some(dot) => host[dot + 1..].to_vec(),
    })
}

fn is_valid_ascii(code: u16) -> bool {
    code.is_ascii_lowercase() || code.is_ascii_digit() || code > 127
}

trait Ascii {
    fn is_ascii_lowercase(&self) -> bool;
    fn is_ascii_uppercase(&self) -> bool;
    fn is_ascii_digit(&self) -> bool;
}

impl Ascii for u16 {
    fn is_ascii_lowercase(&self) -> bool {
        (97..=122).contains(self)
    }
    fn is_ascii_uppercase(&self) -> bool {
        (65..=90).contains(self)
    }
    fn is_ascii_digit(&self) -> bool {
        (48..=57).contains(self)
    }
}

/// `is-valid.ts`.
fn is_valid_hostname(host: &[u16]) -> bool {
    if host.is_empty() || host.len() > 255 {
        return false;
    }
    let first = host[0];
    if !is_valid_ascii(first) && first != DOT && first != UNDERSCORE {
        return false;
    }
    let mut last_dot: isize = -1;
    let mut last_code: Option<u16> = None;
    for (i, &code) in host.iter().enumerate() {
        if code == DOT {
            if i as isize - last_dot > 64 || last_code == Some(DOT) || last_code == Some(DASH) {
                return false;
            }
            last_dot = i as isize;
        } else if !(is_valid_ascii(code) || code == DASH || code == UNDERSCORE)
            || (code == DASH && last_code == Some(DOT))
        {
            return false;
        }
        last_code = Some(code);
    }
    host.len() as isize - last_dot - 1 <= 63 && last_code != Some(DASH)
}

fn is_probably_ipv4(host: &[u16]) -> bool {
    if host.len() < 7 || host.len() > 15 {
        return false;
    }
    let mut dots = 0;
    for &code in host {
        if code == DOT {
            dots += 1;
        } else if !code.is_ascii_digit() {
            return false;
        }
    }
    dots == 3 && host[0] != DOT && host[host.len() - 1] != DOT
}

fn is_probably_ipv6(host: &[u16]) -> bool {
    if host.len() < 3 {
        return false;
    }
    let mut start = usize::from(host[0] == OPEN_BRACKET);
    let mut end = host.len();
    if host[end - 1] == CLOSE_BRACKET {
        end -= 1;
    }
    if end as isize - start as isize > 39 {
        return false;
    }
    let mut colon = false;
    while start < end {
        let code = host[start];
        if code == COLON {
            colon = true;
        } else if !(code.is_ascii_digit()
            || (97..=102).contains(&code)
            || (65..=70).contains(&code))
        {
            return false;
        }
        start += 1;
    }
    colon
}

fn is_ip(host: &[u16]) -> bool {
    is_probably_ipv6(host) || is_probably_ipv4(host)
}

fn is_valid_hostname_char(code: u16) -> bool {
    code.is_ascii_lowercase()
        || code.is_ascii_digit()
        || code > 127
        || code.is_ascii_uppercase()
        || code == DASH
        || code == UNDERSCORE
}

/// `getSpecialScheme`: 1 for ws, wss, ftp, http and https, 2 for file, else 0.
fn special_scheme(url: &[u16], start: usize, colon: usize) -> u8 {
    let lower = |i: usize| url.get(i).map_or(0, |&c| c | 32);
    let is = |word: &[u8]| {
        word.iter()
            .enumerate()
            .all(|(k, &b)| lower(start + k) == u16::from(b))
    };
    match colon.saturating_sub(start) {
        2 if is(b"ws") => 1,
        3 if is(b"wss") || is(b"ftp") => 1,
        4 if is(b"http") => 1,
        4 if is(b"file") => 2,
        5 if is(b"https") => 1,
        _ => 0,
    }
}

fn is_path_end(code: u16) -> bool {
    matches!(code, SLASH | BACKSLASH | QUESTION | HASH)
}

fn without_controls(url: &[u16]) -> Vec<u16> {
    url.iter()
        .copied()
        .filter(|&c| !matches!(c, 9 | 10 | 13))
        .collect()
}

fn lower(text: &[u16]) -> Vec<u16> {
    String::from_utf16_lossy(text)
        .to_lowercase()
        .encode_utf16()
        .collect()
}

/// `extractHostname(url, urlIsValidHostname, validate)`; `validated` is `extractedHostnameValidated`.
fn extract_hostname(
    url: &[u16],
    url_is_valid: bool,
    validate: bool,
    validated: &mut bool,
) -> Option<Vec<u16>> {
    let at = |i: usize| url.get(i).copied();
    let mut start = 0usize;
    let mut end = url.len();
    let mut has_upper = false;
    let mut is_special = false;
    *validated = false;

    if !url_is_valid {
        if url.starts_with(&"data:".encode_utf16().collect::<Vec<_>>()) {
            return None;
        }
        while start < url.len() && url[start] <= 32 {
            start += 1;
        }
        while end > start + 1 && url[end - 1] <= 32 {
            end -= 1;
        }
        if at(start) == Some(SLASH) && at(start + 1) == Some(SLASH) {
            start += 2;
        } else {
            let protocol = (start..url.len().saturating_sub(1))
                .find(|&i| url[i] == COLON && url[i + 1] == SLASH);
            if let Some(protocol) = protocol {
                match special_scheme(url, start, protocol) {
                    1 => {
                        is_special = true;
                        start = protocol + 2;
                        while matches!(at(start), Some(SLASH | BACKSLASH)) {
                            start += 1;
                        }
                    }
                    2 => {
                        is_special = true;
                        start = protocol + 1;
                        let mut slashes = 0;
                        while matches!(at(start), Some(SLASH | BACKSLASH)) && slashes < 2 {
                            start += 1;
                            slashes += 1;
                        }
                        if slashes < 2 {
                            return None;
                        }
                    }
                    _ => {
                        for i in start..protocol {
                            let code = url[i] | 32;
                            if !(code.is_ascii_lowercase()
                                || code.is_ascii_digit()
                                || code == DOT
                                || code == DASH
                                || code == u16::from(b'+'))
                            {
                                if matches!(url[i], 9 | 10 | 13) {
                                    return extract_hostname(
                                        &without_controls(url),
                                        url_is_valid,
                                        validate,
                                        validated,
                                    );
                                }
                                return None;
                            }
                        }
                        if at(protocol + 2) == Some(SLASH) {
                            start = protocol + 3;
                        } else {
                            return None;
                        }
                    }
                }
            } else if at(start) != Some(OPEN_BRACKET) {
                let mut colon = None;
                for i in start..end {
                    let code = url[i];
                    if matches!(code, 9 | 10 | 13) {
                        return extract_hostname(
                            &without_controls(url),
                            url_is_valid,
                            validate,
                            validated,
                        );
                    }
                    if code == COLON {
                        colon = Some(i);
                        break;
                    }
                    if is_path_end(code) {
                        break;
                    }
                }
                if let Some(colon) = colon {
                    let mut identifier = false;
                    for &code in &url[colon + 1..end] {
                        if is_path_end(code) {
                            break;
                        }
                        if code == AT {
                            identifier = true;
                            break;
                        }
                    }
                    if !identifier {
                        let mut all_digits = true;
                        let mut i = colon + 1;
                        while i < end {
                            let code = url[i];
                            if is_path_end(code) {
                                break;
                            }
                            if !code.is_ascii_digit() {
                                all_digits = false;
                                break;
                            }
                            i += 1;
                        }
                        if i == colon + 1 {
                            all_digits = false;
                        }
                        if !all_digits {
                            let special = special_scheme(url, start, colon);
                            if special == 0 {
                                let mut bare_ipv6 = false;
                                for &code in &url[colon + 1..end] {
                                    if is_path_end(code) {
                                        break;
                                    }
                                    if code == COLON {
                                        bare_ipv6 = true;
                                        break;
                                    }
                                }
                                if !bare_ipv6 {
                                    return None;
                                }
                            } else {
                                is_special = true;
                                start = colon + 1;
                                if special == 2 {
                                    let mut slashes = 0;
                                    while matches!(at(start), Some(SLASH | BACKSLASH))
                                        && slashes < 2
                                    {
                                        start += 1;
                                        slashes += 1;
                                    }
                                    if slashes < 2 {
                                        return None;
                                    }
                                } else {
                                    while matches!(at(start), Some(SLASH | BACKSLASH)) {
                                        start += 1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut identifier: Option<usize> = None;
        let mut closing_bracket: Option<usize> = None;
        let mut port: Option<usize> = None;
        let mut first_colon: Option<usize> = None;
        let mut has_control = false;
        let mut v_valid = validate;
        let mut v_last_dot = start as isize - 1;
        let mut v_last_code: Option<u16> = None;
        if validate && start < end {
            let c0 = url[start];
            if !(is_valid_hostname_char(c0) || c0 == DOT || c0 == UNDERSCORE) || c0 == DASH {
                v_valid = false;
            }
        }
        let mut i = start;
        while i < end {
            let code = url[i];
            if code < 64 {
                if matches!(code, SLASH | HASH | QUESTION) {
                    end = i;
                    break;
                } else if code == COLON {
                    if first_colon.is_none() {
                        first_colon = Some(i);
                    }
                    port = Some(i);
                } else if matches!(code, 9 | 10 | 13) {
                    has_control = true;
                } else if validate {
                    if code == DOT {
                        if i as isize - v_last_dot > 64
                            || v_last_code == Some(DOT)
                            || v_last_code == Some(DASH)
                        {
                            v_valid = false;
                        }
                        v_last_dot = i as isize;
                    } else if !code.is_ascii_digit() && (code != DASH || v_last_code == Some(DOT)) {
                        v_valid = false;
                    }
                }
            } else if is_special && code == BACKSLASH {
                end = i;
                break;
            } else if code == AT {
                identifier = Some(i);
                first_colon = None;
            } else if code == CLOSE_BRACKET {
                closing_bracket = Some(i);
            } else if code.is_ascii_uppercase() {
                has_upper = true;
            } else if validate && !is_valid_hostname_char(code) {
                v_valid = false;
            }
            if validate {
                v_last_code = Some(code);
            }
            i += 1;
        }

        if has_control {
            return extract_hostname(&without_controls(url), url_is_valid, validate, validated);
        }
        if let Some(identifier) = identifier
            && identifier >= start
            && identifier < end
        {
            start = identifier + 1;
        }
        if at(start) == Some(OPEN_BRACKET) {
            return closing_bracket.map(|close| {
                if close > start + 1 {
                    lower(&url[start + 1..close])
                } else {
                    Vec::new()
                }
            });
        } else if let Some(port) = port
            && port > start
            && port < end
            && first_colon == Some(port)
        {
            end = port;
        }
        if start >= end {
            return None;
        }
        if validate
            && v_valid
            && identifier.is_none()
            && port.is_none()
            && closing_bracket.is_none()
            && url[end - 1] != DOT
            && end - start <= 255
            && end as isize - v_last_dot - 1 <= 63
            && v_last_code != Some(DASH)
        {
            *validated = true;
        }
    }

    while end > start + 1 && url[end - 1] == DOT {
        end -= 1;
    }
    let host = &url[start.min(end)..end];
    Some(if has_upper {
        lower(host)
    } else {
        host.to_vec()
    })
}

/// `getDomain(url, { allowPrivateDomains: true })`.
fn get_domain(url: &[u16]) -> Option<Vec<u16>> {
    let url_is_valid = is_valid_hostname(url);
    let mut validated = false;
    let host = extract_hostname(url, url_is_valid, true, &mut validated)?;
    if is_ip(&host) {
        return None;
    }
    if !(url_is_valid && host == url) && !validated && !is_valid_hostname(&host) {
        return None;
    }
    let suffix = public_suffix(&host).to_vec();
    domain_of(&suffix, &host)
}

/// `plainHost(host)`: lower case, without the root's trailing dot.
pub fn plain_host(host: &str) -> String {
    let lower = host.to_lowercase();
    match lower.strip_suffix('.') {
        Some(rest) => rest.to_owned(),
        None => lower,
    }
}

/// `loginSite(host)`.
pub fn login_site(host: &str) -> String {
    let name = plain_host(host);
    let units: Vec<u16> = name.encode_utf16().collect();
    match get_domain(&units) {
        Some(domain) => String::from_utf16_lossy(&domain),
        None => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_recorded_host_has_the_originals_site() {
        let cases: Vec<(String, String)> =
            serde_json::from_str(include_str!("cases.json")).expect("cases.json");
        assert!(cases.len() > 7_000);
        let wrong: Vec<_> = cases
            .iter()
            .filter(|(host, site)| login_site(host) != *site)
            .map(|(host, site)| format!("{host}: {} != {site}", login_site(host)))
            .take(20)
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
