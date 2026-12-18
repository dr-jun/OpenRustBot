//! A lease record: the one line of JSON in `openmausbot-server.lease`, in a delegated child's lease
//! and in a stale-lease recovery record (`isLeaseOwner`, `isReaperOwner` and the `owner` object of
//! `electron/data-dir-lease.mjs`).
//!
//! A record is read with JavaScript's rules, because the original wrote it and will read ours: a
//! number is a double, a field can be missing (an older build's record) or `null`, and those are
//! not the same thing. A text this module's JSON parser refuses and `JSON.parse` would read (a lone
//! surrogate escape, a number beyond a double) is an invalid record here; the lease then refuses to
//! start, which is the direction that protects the data.

use serde_json::Value;

/// `MAX_PID`.
pub const MAX_PID: f64 = 2_147_483_647.0;
/// `MAX_BOOT_ID`.
const MAX_BOOT_ID: usize = 128;
/// `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// A field of a record another build may not have written: missing, `null`, or there.
#[derive(Debug, Clone, PartialEq)]
pub enum Field<T> {
    Absent,
    Null,
    Value(T),
}

impl<T> Field<T> {
    pub fn value(&self) -> Option<&T> {
        match self {
            Self::Value(value) => Some(value),
            Self::Absent | Self::Null => None,
        }
    }

    /// `value !== undefined`.
    pub fn is_defined(&self) -> bool {
        !matches!(self, Self::Absent)
    }

    fn from_option(value: Option<T>) -> Self {
        value.map_or(Self::Null, Self::Value)
    }
}

/// One lease record. Numbers are doubles, as JavaScript holds them.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub pid: u32,
    pub host: String,
    pub token: String,
    pub created_at: f64,
    /// The boot session the record was written in; `null` where the platform has none.
    pub boot: Field<String>,
    /// Milliseconds since boot when the record was written; missing in an older build's record.
    pub uptime: Option<f64>,
    /// Linux: the pid namespace of the writer.
    pub ns: Field<String>,
    /// Linux: when the writer started, in clock ticks since boot.
    pub start: Field<f64>,
    /// The hashed id of the machine.
    pub machine: Field<String>,
    /// A recovery record names the token of the lease it retires.
    pub target_token: Option<String>,
}

/// What a new record is made from (`owner` in `acquireDataDirLeaseInternal`, `candidate` in
/// `claimReaperAuthority`).
pub struct NewRecord {
    pub pid: u32,
    pub host: String,
    pub token: String,
    pub created_at: f64,
    pub boot: Option<String>,
    pub uptime: f64,
    pub ns: Option<String>,
    pub start: Option<f64>,
    pub machine: Option<String>,
    pub target_token: Option<String>,
}

impl From<NewRecord> for Record {
    fn from(new: NewRecord) -> Self {
        Self {
            pid: new.pid,
            host: new.host,
            token: new.token,
            created_at: new.created_at,
            boot: Field::from_option(new.boot),
            uptime: Some(new.uptime),
            ns: Field::from_option(new.ns),
            start: Field::from_option(new.start),
            machine: Field::from_option(new.machine),
            target_token: new.target_token,
        }
    }
}

/// `Number.isInteger(n)`.
fn is_integer(n: f64) -> bool {
    n.is_finite() && n.fract() == 0.0
}

/// `UUID`: a version 4 UUID in lower case.
pub fn is_token(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(at, byte)| match at {
        8 | 13 | 18 | 23 => *byte == b'-',
        14 => *byte == b'4',
        19 => matches!(byte, b'8' | b'9' | b'a' | b'b'),
        _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
    })
}

/// `MACHINE_ID`: 32 lower-case hex digits.
pub fn is_machine_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// ECMAScript's white space and line terminators: what `String.prototype.trim()` removes and `\s` matches.
pub fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\u{9}'..='\u{d}'
            | ' '
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// `String.prototype.trim()`.
pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

/// `normalizeBootId(value)`: a boot session id as read from the system, or nothing usable.
pub fn normalize_boot_id(value: &str) -> Option<String> {
    let id = js_trim(value);
    let length = id.encode_utf16().count();
    let plain = id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'.' | b'-'));
    (length > 0 && length <= MAX_BOOT_ID && plain).then(|| id.to_owned())
}

/// `^[1-9][0-9]{0,19}$`: a pid namespace's inode number.
pub fn is_pid_namespace(text: &str) -> bool {
    let bytes = text.as_bytes();
    (1..=20).contains(&bytes.len()) && bytes[0] != b'0' && bytes.iter().all(u8::is_ascii_digit)
}

impl Record {
    /// `JSON.parse(raw)` checked by `isLeaseOwner`: `None` is an invalid record.
    pub fn parse(raw: &str) -> Option<Self> {
        let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(raw) else {
            return None;
        };
        if fields.get("version").and_then(Value::as_f64) != Some(1.0) {
            return None;
        }
        let pid = fields.get("pid").and_then(Value::as_f64)?;
        if !(is_integer(pid) && pid > 0.0 && pid <= MAX_PID) {
            return None;
        }
        let host = fields.get("host").and_then(Value::as_str)?;
        let host_length = host.encode_utf16().count();
        if host_length == 0 || host_length > 255 || host.contains(['\r', '\n', '\0']) {
            return None;
        }
        let token = fields.get("token").and_then(Value::as_str)?;
        if !is_token(token) {
            return None;
        }
        let created_at = fields.get("createdAt").and_then(Value::as_f64)?;
        if !(created_at.is_finite() && created_at > 0.0) {
            return None;
        }
        // Optional so an older build's lease stays readable during an upgrade.
        let boot = match fields.get("boot") {
            None => Field::Absent,
            Some(Value::Null) => Field::Null,
            Some(Value::String(boot)) if normalize_boot_id(boot).as_deref() == Some(boot) => {
                Field::Value(boot.clone())
            }
            Some(_) => return None,
        };
        let uptime = match fields.get("uptime") {
            None => None,
            Some(value) => {
                let uptime = value.as_f64()?;
                if !(is_integer(uptime) && uptime >= 0.0) {
                    return None;
                }
                Some(uptime)
            }
        };
        let ns = match fields.get("ns") {
            None => Field::Absent,
            Some(Value::Null) => Field::Null,
            Some(Value::String(ns)) if is_pid_namespace(ns) => Field::Value(ns.clone()),
            Some(_) => return None,
        };
        let start = match fields.get("start") {
            None => Field::Absent,
            Some(Value::Null) => Field::Null,
            Some(value) => {
                let start = value.as_f64()?;
                if !(is_integer(start) && (0.0..=MAX_SAFE_INTEGER).contains(&start)) {
                    return None;
                }
                Field::Value(start)
            }
        };
        let machine = match fields.get("machine") {
            None => Field::Absent,
            Some(Value::Null) => Field::Null,
            Some(Value::String(machine)) if is_machine_id(machine) => Field::Value(machine.clone()),
            Some(_) => return None,
        };
        Some(Self {
            pid: pid as u32,
            host: host.to_owned(),
            token: token.to_owned(),
            created_at,
            boot,
            uptime,
            ns,
            start,
            machine,
            target_token: fields
                .get("targetToken")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    /// `JSON.stringify(record)` for a record this program makes: the original's key order, and
    /// whole numbers, which is what every number of a new record is.
    pub fn to_json(&self) -> String {
        let text = |value: &str| serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned());
        let text_field = |field: &Field<String>| match field {
            Field::Value(value) => text(value),
            Field::Absent | Field::Null => "null".to_owned(),
        };
        let mut out = format!(
            "{{\"version\":1,\"pid\":{},\"host\":{},\"token\":{},\"createdAt\":{:.0},\"boot\":{},\"uptime\":{:.0},\"ns\":{},\"start\":{},\"machine\":{}",
            self.pid,
            text(&self.host),
            text(&self.token),
            self.created_at,
            text_field(&self.boot),
            self.uptime.unwrap_or(0.0),
            text_field(&self.ns),
            self.start
                .value()
                .map_or_else(|| "null".to_owned(), |start| format!("{start:.0}")),
            text_field(&self.machine),
        );
        if let Some(target) = &self.target_token {
            out.push_str(",\"targetToken\":");
            out.push_str(&text(target));
        }
        out.push('}');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "3978709f-9e07-42d7-b448-2a9a8d4376a7";

    /// The lease a v0.1.177 server wrote on this project's machine (its token, host and ids kept).
    const ORIGINAL: &str = r#"{"version":1,"pid":65966,"host":"Mac.lan","token":"3978709f-9e07-42d7-b448-2a9a8d4376a7","createdAt":1795575707116,"boot":"82CF8E2C-4138-4E6F-A0EA-38EBFFC5C58A","uptime":721736000,"ns":null,"start":null,"machine":"6ee96204f9987518e97375e556bfb6a5"}"#;

    #[test]
    fn the_originals_record_reads_and_writes_back_byte_for_byte() {
        let record = Record::parse(&format!("{ORIGINAL}\n")).expect("a valid record");
        assert_eq!(record.pid, 65_966);
        assert_eq!(record.host, "Mac.lan");
        assert_eq!(
            record.boot,
            Field::Value("82CF8E2C-4138-4E6F-A0EA-38EBFFC5C58A".to_owned())
        );
        assert_eq!(record.uptime, Some(721_736_000.0));
        assert_eq!(
            (record.ns.clone(), record.start.clone()),
            (Field::Null, Field::Null)
        );
        assert_eq!(record.to_json(), ORIGINAL);
    }

    #[test]
    fn an_older_builds_record_stays_readable() {
        let older = format!(
            r#"{{"version":1,"pid":7,"host":"old-mac","token":"{TOKEN}","createdAt":1700000000000.5}}"#
        );
        let record = Record::parse(&older).expect("an older build's record");
        assert_eq!(record.boot, Field::Absent);
        assert_eq!(record.uptime, None);
        assert_eq!(record.machine, Field::Absent);
        assert!(!record.machine.is_defined());
    }

    #[test]
    fn records_are_refused_as_is_lease_owner_refuses_them() {
        let with = |field: &str| {
            format!(r#"{{"version":1,"pid":7,"host":"h","token":"{TOKEN}","createdAt":1{field}}}"#)
        };
        for valid in [
            "",
            r#","boot":null,"uptime":0,"ns":null,"start":null,"machine":null"#,
            r#","boot":"a:b_c.d-E9","uptime":1e3,"ns":"4026531836","start":0"#,
            r#","start":9007199254740991,"machine":"0123456789abcdef0123456789abcdef""#,
            r#","targetToken":5,"anything":{"else":[1]}"#,
        ] {
            assert!(Record::parse(&with(valid)).is_some(), "{valid}");
        }
        for invalid in [
            r#","boot":"""#,
            r#","boot":" padded""#,
            r#","boot":"has space""#,
            r#","boot":5"#,
            r#","uptime":null"#,
            r#","uptime":-1"#,
            r#","uptime":1.5"#,
            r#","ns":"0""#,
            r#","ns":"012""#,
            r#","ns":"123456789012345678901""#,
            r#","ns":5"#,
            r#","start":-1"#,
            r#","start":1.5"#,
            r#","start":9007199254740992"#,
            r#","start":"1""#,
            r#","machine":"0123456789ABCDEF0123456789ABCDEF""#,
            r#","machine":"short""#,
            r#","machine":5"#,
        ] {
            assert!(Record::parse(&with(invalid)).is_none(), "{invalid}");
        }
        let whole = |pid: &str, host: &str, token: &str, created: &str, version: &str| {
            format!(
                r#"{{"version":{version},"pid":{pid},"host":{host},"token":"{token}","createdAt":{created}}}"#
            )
        };
        assert!(Record::parse(&whole("7.0", "\"h\"", TOKEN, "1", "1.0")).is_some());
        let long_host = format!("\"{}\"", "h".repeat(256));
        let upper = TOKEN.to_uppercase();
        let not_v4 = TOKEN.replacen("-42d7-", "-12d7-", 1);
        for (pid, host, token, created, version) in [
            ("0", "\"h\"", TOKEN, "1", "1"),
            ("-3", "\"h\"", TOKEN, "1", "1"),
            ("7.5", "\"h\"", TOKEN, "1", "1"),
            ("2147483648", "\"h\"", TOKEN, "1", "1"),
            ("\"7\"", "\"h\"", TOKEN, "1", "1"),
            ("7", "\"\"", TOKEN, "1", "1"),
            ("7", long_host.as_str(), TOKEN, "1", "1"),
            ("7", "\"a\\nb\"", TOKEN, "1", "1"),
            ("7", "\"a\\u0000b\"", TOKEN, "1", "1"),
            ("7", "5", TOKEN, "1", "1"),
            ("7", "\"h\"", upper.as_str(), "1", "1"),
            ("7", "\"h\"", not_v4.as_str(), "1", "1"),
            ("7", "\"h\"", "nope", "1", "1"),
            ("7", "\"h\"", TOKEN, "0", "1"),
            ("7", "\"h\"", TOKEN, "-1", "1"),
            ("7", "\"h\"", TOKEN, "\"1\"", "1"),
            ("7", "\"h\"", TOKEN, "1", "2"),
            ("7", "\"h\"", TOKEN, "1", "\"1\""),
        ] {
            assert!(
                Record::parse(&whole(pid, host, token, created, version)).is_none(),
                "{pid} {host} {token} {created} {version}"
            );
        }
        for not_a_record in ["", "null", "[]", "5", "\"x\"", "{", "{}"] {
            assert!(Record::parse(not_a_record).is_none(), "{not_a_record}");
        }
    }

    #[test]
    fn boot_ids_and_namespaces_are_told_as_the_original_tells_them() {
        assert_eq!(
            normalize_boot_id(" 82CF8E2C-4138\n").as_deref(),
            Some("82CF8E2C-4138")
        );
        assert_eq!(normalize_boot_id("a b"), None);
        assert_eq!(normalize_boot_id(""), None);
        assert_eq!(normalize_boot_id(&"x".repeat(129)), None);
        assert!(normalize_boot_id(&"x".repeat(128)).is_some());
        assert!(is_pid_namespace("4026531836"));
        assert!(!is_pid_namespace(""));
        assert!(is_token(TOKEN));
        assert!(!is_token(&TOKEN[..35]));
    }
}
