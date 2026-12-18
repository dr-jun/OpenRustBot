//! F18 & F21 domain state and pure helpers:
//! - Team computer registry (`<dataDir>/team-computers.json`, `server/team-computers.ts`)
//! - In-memory computer control holds & leases (`server/computer-control.ts`,
//!   `server/host/shared-vm-control.ts`)
//! - In-memory shared desktop screen leases (`server/shared-computer-control.ts`)
//! - Local VM, VPS, Boat, and Desktop Viewer status, target, and validation helpers
//!   (`server/container-computer.ts`, `server/vps-computer.ts`, `server/boat.ts`,
//!   `server/boat-delete-journal.ts`, `server/routes/computer-frames.ts`,
//!   `shared/desktop-viewer.ts`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::app_config::is_valid_ssh_alias;
use crate::js::{Obj, get, get_str, now_ms, trim, utf16_len};
use crate::redact::redact_secrets_in_text;
use crate::store::write_atomic_mode;

pub const CUA_DRIVER_VERSION: &str = "0.37.0";
pub const BASE_IMAGE_REPOSITORY: &str = "docker.io/trycua/xfce-cua";
pub const BASE_IMAGE_DIGEST: &str =
    "sha256:274eb636f5cf3fc58f705916ee72b7a701270b3877369d08533a385c5325be9b";
pub const BASE_IMAGE: &str = "docker.io/trycua/xfce-cua@sha256:274eb636f5cf3fc58f705916ee72b7a701270b3877369d08533a385c5325be9b";
pub const IMAGE_REPOSITORY: &str = "localhost/openmausbot/cua-local-vm";
pub const IMAGE_LAYER_VERSION: &str = "9";
pub const IMAGE: &str = "localhost/openmausbot/cua-local-vm:driver-0.37.0-v9";
pub const CONTAINER: &str = "openmausbot-computer";
pub const VM_WORKSPACE_GUEST: &str = "/home/cua/workspace";
pub const HOST_VIEWER_PORT: u16 = 6080;
pub const VPS_CONTAINER_PREFIX: &str = "openmausbot-vps";

pub const DEFAULT_LOCAL_VM_MODE: &str = "shared";
pub const DEFAULT_LOCAL_VM_MAX_INSTANCES: usize = 2;
pub const DEFAULT_LOCAL_VM_IDLE_TIMEOUT_MINUTES: i64 = 480;

pub const SHARED_VM_CONTROL_KEY: &str = "desktop:local/shared";
pub const SHARED_VM_VIEWER: &str = "local/shared";
pub const MAX_REMOTE_COMMAND_LENGTH: usize = 4_000;
pub const CLOUD_COMPUTER_BUSY_ERROR: &str =
    "this bot's cloud computer is being used by an active turn — interrupt it first";

const CONTROL_LEASE_GRACE_MS: i64 = 60_000;
const SHARED_COMPUTER_LEASE_EXPIRY_MS: i64 = 40_000;
const MAX_TEAM_COMPUTERS: usize = 100;
const MAX_TEAM_COMPUTERS_FILE_BYTES: u64 = 100_000;
const MAX_BOAT_DELETE_RECORDS: usize = 4_096;

/// Zod v4 `z.string().uuid()` exact pattern.
static ZOD_UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?-u)^([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[1-8][0-9a-fA-F]{3}-[89abAB][0-9a-fA-F]{3}-[0-9a-fA-F]{12}|00000000-0000-0000-0000-000000000000|ffffffff-ffff-ffff-ffff-ffffffffffff)$",
    )
    .expect("zod uuid regex")
});

/// `controlLeaseIdSchema` (`server/index.ts:2443`, `desktop-viewer.ts:15`).
static CONTROL_LEASE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?-u)^[A-Za-z0-9_-]{16,120}$").expect("control lease regex"));

/// `DESKTOP_VIEWER_TARGET` (`shared/desktop-viewer.ts:4`).
static DESKTOP_VIEWER_TARGET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u)^(local/(?:shared|bot-[a-f0-9]{64}|pool-\d+)|vps/[\w-]+)$")
        .expect("desktop viewer target regex")
});

/// `ROUTE` in `server/routes/desktop-viewer.ts:10`.
static DESKTOP_VIEWER_ROUTE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?-u)^/api/desktop-viewer/(local/(?:shared|bot-[a-f0-9]{64}|pool-\d+)|vps/[\w-]+)(/websockify)?$",
    )
    .expect("desktop viewer route regex")
});

/// `BOAT_ID` (`server/boat.ts:76`, `server/boat-delete-journal.ts:16`).
static BOAT_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u)^bx_[23456789abcdefghjkmnpqrstuvwxyz]{8}$").expect("boat id regex")
});

/// `OPERATION_ID` (`server/boat-delete-journal.ts:17`).
static BOAT_OP_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?-u)^bdop_[a-f0-9]{32}$").expect("boat op id regex"));

/// `BOT_ID` (`server/boat-delete-journal.ts:15`).
static JOURNAL_BOT_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?-u)^[A-Za-z0-9_-]{1,120}$").expect("journal bot id regex"));

/// `MANAGED_VPS_CONTAINER_NAME` (`server/vps-computer.ts:50`).
static MANAGED_VPS_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u)^openmausbot-vps-[a-z0-9]{1,12}-[a-f0-9]{12}$")
        .expect("managed vps container name regex")
});

pub fn is_zod_uuid(value: &str) -> bool {
    ZOD_UUID_RE.is_match(value)
}

pub fn is_control_lease_id(value: &str) -> bool {
    CONTROL_LEASE_RE.is_match(value)
}

pub fn is_desktop_viewer_target(value: &str) -> bool {
    DESKTOP_VIEWER_TARGET_RE.is_match(value)
}

/// Parses `/api/desktop-viewer/<target>(/websockify)?` into `(target_id, is_websockify)`.
pub fn parse_desktop_viewer_route(path: &str) -> Option<(&str, bool)> {
    let caps = DESKTOP_VIEWER_ROUTE_RE.captures(path)?;
    let target = caps.get(1)?.as_str();
    let is_ws = caps.get(2).is_some();
    Some((target, is_ws))
}

pub fn is_boat_id(value: &str) -> bool {
    BOAT_ID_RE.is_match(value)
}

pub fn is_managed_vps_container_name(value: &str) -> bool {
    MANAGED_VPS_NAME_RE.is_match(value)
}

pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// `process.platform` string as Node.js reports it.
pub fn node_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        std::env::consts::OS
    }
}

/// `sectionKey` (`server/store.ts:182`).
pub fn section_key(section: Option<&str>) -> &str {
    section.map(trim).unwrap_or("")
}

// ---------------------------------------------------------------------------
// Team Computers (`server/team-computers.ts`)
// ---------------------------------------------------------------------------

pub const TEAM_COMPUTER_OWNER_PREFIX: &str = "computer_";

pub fn team_computer_owner(id: &str) -> String {
    format!("{TEAM_COMPUTER_OWNER_PREFIX}{id}")
}

#[derive(Debug, Clone, PartialEq)]
pub struct TeamComputerRecord {
    pub id: String,
    pub name: String,
    pub section: Option<String>,
    pub created_at: f64,
    pub problem: Option<String>,
}

impl TeamComputerRecord {
    fn to_json(&self) -> Value {
        let mut obj = Obj::new();
        obj.insert("id".into(), Value::String(self.id.clone()));
        obj.insert("name".into(), Value::String(self.name.clone()));
        obj.insert(
            "section".into(),
            match &self.section {
                Some(s) => Value::String(s.clone()),
                None => Value::Null,
            },
        );
        if self.created_at.fract() == 0.0 && self.created_at <= i64::MAX as f64 {
            obj.insert("createdAt".into(), json!(self.created_at as i64));
        } else {
            obj.insert("createdAt".into(), json!(self.created_at));
        }
        if let Some(problem) = &self.problem {
            obj.insert("problem".into(), Value::String(problem.clone()));
        }
        Value::Object(obj)
    }
}

/// Validates a team computer's name (`teamComputerCreate.shape.name`).
pub fn parse_team_computer_name(value: &Value) -> Option<String> {
    let raw = value.as_str()?;
    let trimmed = trim(raw);
    let len = utf16_len(trimmed);
    if len == 0 || len > 60 {
        return None;
    }
    if !trimmed.chars().all(|c| {
        let code = c as u32;
        code >= 32 && code != 127
    }) {
        return None;
    }
    Some(trimmed.to_owned())
}

/// `teamComputerCreate` (`server/team-computers.ts:6-10`).
pub fn parse_team_computer_create(body: &Value) -> Option<(String, String)> {
    let obj = body.as_object()?;
    if obj.len() != 3 {
        return None;
    }
    let name = parse_team_computer_name(obj.get("name")?)?;
    if obj.get("acknowledgeCost") != Some(&Value::Bool(true)) {
        return None;
    }
    let request_id = obj.get("requestId")?.as_str()?;
    if !is_zod_uuid(request_id) {
        return None;
    }
    Some((name, request_id.to_owned()))
}

/// `teamComputerAssignment` (`server/team-computers.ts:11-14`).
pub fn parse_team_computer_assignment(body: &Value) -> Option<Option<String>> {
    let obj = body.as_object()?;
    if obj.len() != 2 {
        return None;
    }
    if obj.get("acknowledgeSharedAccess") != Some(&Value::Bool(true)) {
        return None;
    }
    let section = match obj.get("section")? {
        Value::Null => None,
        Value::String(s) => {
            let trimmed = trim(s);
            if utf16_len(trimmed) > 60 {
                return None;
            }
            Some(trimmed.to_owned())
        }
        _ => return None,
    };
    Some(section)
}

fn parse_team_computer_entry(value: &Value) -> Result<TeamComputerRecord, String> {
    let Some(obj) = value.as_object() else {
        return Err("invalid team computer entry".to_owned());
    };
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "id" | "name" | "section" | "createdAt" | "problem"
        ) {
            return Err("unexpected key in team computer entry".to_owned());
        }
    }
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| is_zod_uuid(s))
        .ok_or_else(|| "invalid team computer id".to_owned())?
        .to_owned();
    let name = obj
        .get("name")
        .and_then(parse_team_computer_name)
        .ok_or_else(|| "invalid team computer name".to_owned())?;
    let section = match obj.get("section") {
        Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = trim(s);
            if utf16_len(trimmed) > 60 {
                return Err("invalid team computer section".to_owned());
            }
            Some(trimmed.to_owned())
        }
        _ => return Err("invalid team computer section".to_owned()),
    };
    let created_at = obj
        .get("createdAt")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= 0.0)
        .ok_or_else(|| "invalid team computer createdAt".to_owned())?;
    let problem = match obj.get("problem") {
        None => None,
        Some(Value::String(s)) if utf16_len(s) <= 500 => Some(s.clone()),
        Some(_) => return Err("invalid team computer problem".to_owned()),
    };
    Ok(TeamComputerRecord {
        id,
        name,
        section,
        created_at,
        problem,
    })
}

pub struct TeamComputers {
    file: PathBuf,
    environment_id: String,
    entries: Vec<TeamComputerRecord>,
    problem: Option<String>,
}

impl TeamComputers {
    pub fn open(data_dir: &Path) -> Self {
        let file = data_dir.join("team-computers.json");
        let environment_id = match auth_rs::load_environment_id(data_dir) {
            Ok(id) => id,
            Err(err) => {
                return Self {
                    file,
                    environment_id: String::new(),
                    entries: Vec::new(),
                    problem: Some(format!("Team computer registry could not be loaded: {err}")),
                };
            }
        };
        let mut this = Self {
            file,
            environment_id,
            entries: Vec::new(),
            problem: None,
        };
        if let Err(err) = this.load_initial() {
            this.problem = Some(format!("Team computer registry could not be loaded: {err}"));
        }
        this
    }

    fn load_initial(&mut self) -> Result<(), String> {
        let meta = match std::fs::symlink_metadata(&self.file) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.to_string()),
        };
        if !meta.file_type().is_file()
            || meta.file_type().is_symlink()
            || meta.len() > MAX_TEAM_COMPUTERS_FILE_BYTES
        {
            return Err("unsafe registry file".to_owned());
        }
        let raw = std::fs::read_to_string(&self.file).map_err(|e| e.to_string())?;
        let parsed: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        let Some(root) = parsed.as_object() else {
            return Err("invalid registry root".to_owned());
        };
        if root.len() != 3 {
            return Err("invalid registry keys".to_owned());
        }
        if root.get("version").and_then(Value::as_i64) != Some(1) {
            return Err("invalid registry version".to_owned());
        }
        let saved_env = root
            .get("environmentId")
            .and_then(Value::as_str)
            .filter(|s| is_zod_uuid(s))
            .ok_or_else(|| "invalid registry environmentId".to_owned())?;
        let Some(raw_computers) = root.get("computers").and_then(Value::as_array) else {
            return Err("invalid registry computers".to_owned());
        };
        if raw_computers.len() > MAX_TEAM_COMPUTERS {
            return Err("too many team computers".to_owned());
        }
        let mut entries = Vec::with_capacity(raw_computers.len());
        for item in raw_computers {
            entries.push(parse_team_computer_entry(item)?);
        }
        if saved_env != self.environment_id {
            return Err(
                "registry belongs to another workspace; its computers were not transferred"
                    .to_owned(),
            );
        }
        let mut seen_ids = HashSet::new();
        let mut seen_sections = HashSet::new();
        for entry in &entries {
            if !seen_ids.insert(entry.id.as_str()) {
                return Err("duplicate computer identity".to_owned());
            }
            if let Some(sec) = entry.section.as_deref()
                && !seen_sections.insert(sec)
            {
                return Err("a team has more than one computer".to_owned());
            }
        }
        self.entries = entries;
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<TeamComputerRecord>, (u16, String)> {
        if let Some(problem) = &self.problem {
            return Err((503, problem.clone()));
        }
        Ok(self.entries.clone())
    }

    pub fn get(&self, id: &str) -> Result<Option<TeamComputerRecord>, (u16, String)> {
        let entries = self.list()?;
        Ok(entries.into_iter().find(|entry| entry.id == id))
    }

    pub fn for_section(
        &self,
        section: Option<&str>,
    ) -> Result<Option<TeamComputerRecord>, (u16, String)> {
        let key = section_key(section);
        let entries = self.list()?;
        Ok(entries
            .into_iter()
            .find(|entry| entry.section.as_deref() == Some(key)))
    }

    pub fn for_bot(&self, bot: &Obj) -> Result<Option<TeamComputerRecord>, (u16, String)> {
        let computer = get(bot, "computer").and_then(Value::as_str);
        let cloud_backend = get_str(bot, "cloudBackend");
        if computer.is_none() && cloud_backend != Some("vps") {
            self.for_section(get_str(bot, "section"))
        } else {
            Ok(None)
        }
    }

    pub fn assign(
        &mut self,
        id: &str,
        section: Option<String>,
    ) -> Result<TeamComputerRecord, (u16, String)> {
        let normalized = match section {
            None => None,
            Some(s) => {
                let trimmed = trim(&s);
                if utf16_len(trimmed) > 60 {
                    return Err((400, "invalid section".to_owned()));
                }
                Some(trimmed.to_owned())
            }
        };
        let entries = self.list()?;
        let Some(entry) = entries.iter().find(|e| e.id == id).cloned() else {
            return Err((404, "No such team computer".to_owned()));
        };
        if let (Some(cur), Some(next)) = (&entry.section, &normalized)
            && cur != next
        {
            return Err((
                409,
                "Unassign this computer before moving it to another team".to_owned(),
            ));
        }
        if let Some(next) = &normalized
            && entries
                .iter()
                .any(|other| other.id != id && other.section.as_deref() == Some(next.as_str()))
        {
            return Err((
                409,
                "This team already has a computer; unassign it first".to_owned(),
            ));
        }
        let mut next_entry = entry;
        next_entry.section = normalized;
        self.save_replace(next_entry)
    }

    pub fn set_problem(
        &mut self,
        id: &str,
        problem: Option<&str>,
    ) -> Result<TeamComputerRecord, (u16, String)> {
        let entries = self.list()?;
        let Some(mut entry) = entries.into_iter().find(|e| e.id == id) else {
            return Err((404, "No such team computer".to_owned()));
        };
        entry.problem = problem.map(|raw| {
            let redacted = redact_secrets_in_text(raw);
            slice_utf16_prefix(&redacted, 500)
        });
        self.save_replace(entry)
    }

    fn save_replace(
        &mut self,
        updated: TeamComputerRecord,
    ) -> Result<TeamComputerRecord, (u16, String)> {
        let next: Vec<TeamComputerRecord> = self
            .entries
            .iter()
            .map(|c| {
                if c.id == updated.id {
                    updated.clone()
                } else {
                    c.clone()
                }
            })
            .collect();
        let mut root = Obj::new();
        root.insert("version".into(), json!(1));
        root.insert(
            "environmentId".into(),
            Value::String(self.environment_id.clone()),
        );
        root.insert(
            "computers".into(),
            Value::Array(next.iter().map(TeamComputerRecord::to_json).collect()),
        );
        let serialized = crate::js::stringify_raw(&Value::Object(root));
        write_atomic_mode(&self.file, &serialized, 0o600).map_err(|e| (500, e))?;
        self.entries = next;
        Ok(updated)
    }
}

fn slice_utf16_prefix(text: &str, max_units: usize) -> String {
    let mut units = 0usize;
    let mut end = 0usize;
    for (idx, ch) in text.char_indices() {
        let len = ch.len_utf16();
        if units + len > max_units {
            break;
        }
        units += len;
        end = idx + ch.len_utf8();
    }
    text[..end].to_owned()
}

// ---------------------------------------------------------------------------
// ComputerControl (`server/computer-control.ts`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct ControlSnapshot {
    pub held: bool,
    pub help_reason: Option<String>,
    pub held_since_ms: Option<i64>,
    pub help: Option<Value>,
}

impl ControlSnapshot {
    pub fn none() -> Self {
        Self {
            held: false,
            help_reason: None,
            held_since_ms: None,
            help: None,
        }
    }

    pub fn to_json_obj(&self) -> Obj {
        let mut obj = Obj::new();
        obj.insert("held".into(), Value::Bool(self.held));
        obj.insert(
            "helpReason".into(),
            match &self.help_reason {
                Some(reason) => Value::String(reason.clone()),
                None => Value::Null,
            },
        );
        obj.insert(
            "heldSinceMs".into(),
            match self.held_since_ms {
                Some(ts) => json!(ts),
                None => Value::Null,
            },
        );
        if let Some(help) = &self.help {
            obj.insert("help".into(), help.clone());
        }
        obj
    }
}

#[derive(Debug, Clone)]
struct ControlEntry {
    key: String,
    held_since_ms: Option<i64>,
    control_lease_id: Option<String>,
    expires_at_ms: Option<i64>,
}

/// In-memory human control holds and leases (`server/computer-control.ts`).
/// Uses a Vec to preserve JS `Map` insertion order for `held_by`.
#[derive(Default)]
pub struct ComputerControl {
    entries: Vec<ControlEntry>,
}

impl ComputerControl {
    fn expire_stale(&mut self, now: i64) -> Vec<String> {
        let mut expired_keys = Vec::new();
        self.entries.retain(|entry| {
            if entry.held_since_ms.is_some()
                && entry.expires_at_ms.is_some_and(|until| now >= until)
            {
                expired_keys.push(entry.key.clone());
                false
            } else {
                true
            }
        });
        expired_keys
    }

    pub fn snapshot(&mut self, key: &str) -> ControlSnapshot {
        self.expire_stale(now_ms());
        match self.entries.iter().find(|e| e.key == key) {
            Some(entry) => ControlSnapshot {
                held: entry.held_since_ms.is_some(),
                help_reason: None,
                held_since_ms: entry.held_since_ms,
                help: None,
            },
            None => ControlSnapshot::none(),
        }
    }

    /// Idempotent: a second take never resets `held_since_ms`.
    pub fn take(&mut self, key: &str) -> (ControlSnapshot, bool) {
        let now = now_ms();
        self.expire_stale(now);
        if let Some(entry) = self.entries.iter().find(|e| e.key == key)
            && entry.held_since_ms.is_some()
        {
            return (
                ControlSnapshot {
                    held: true,
                    help_reason: None,
                    held_since_ms: entry.held_since_ms,
                    help: None,
                },
                false,
            );
        }
        self.entries.retain(|e| e.key != key);
        self.entries.push(ControlEntry {
            key: key.to_owned(),
            held_since_ms: Some(now),
            control_lease_id: None,
            expires_at_ms: None,
        });
        (
            ControlSnapshot {
                held: true,
                help_reason: None,
                held_since_ms: Some(now),
                help: None,
            },
            true,
        )
    }

    pub fn acquire_lease(
        &mut self,
        key: &str,
        lease_id: &str,
        armed: bool,
    ) -> (ControlSnapshot, bool, bool, bool) {
        let now = now_ms();
        self.expire_stale(now);
        if let Some(entry) = self.entries.iter_mut().find(|e| e.key == key)
            && entry.held_since_ms.is_some()
        {
            let owned = entry.control_lease_id.as_deref() == Some(lease_id);
            if owned && armed {
                entry.expires_at_ms = Some(now + CONTROL_LEASE_GRACE_MS);
            }
            let snap = ControlSnapshot {
                held: true,
                help_reason: None,
                held_since_ms: entry.held_since_ms,
                help: None,
            };
            return (snap, owned, false, false);
        }
        self.entries.retain(|e| e.key != key);
        self.entries.push(ControlEntry {
            key: key.to_owned(),
            held_since_ms: Some(now),
            control_lease_id: Some(lease_id.to_owned()),
            expires_at_ms: armed.then_some(now + CONTROL_LEASE_GRACE_MS),
        });
        let snap = ControlSnapshot {
            held: true,
            help_reason: None,
            held_since_ms: Some(now),
            help: None,
        };
        (snap, true, true, true)
    }

    pub fn held_by(&mut self, lease_id: &str) -> Option<String> {
        self.expire_stale(now_ms());
        self.entries
            .iter()
            .find(|e| e.held_since_ms.is_some() && e.control_lease_id.as_deref() == Some(lease_id))
            .map(|e| e.key.clone())
    }

    pub fn owns_lease(&mut self, key: &str, lease_id: &str) -> bool {
        self.expire_stale(now_ms());
        self.entries.iter().any(|e| {
            e.key == key
                && e.held_since_ms.is_some()
                && e.control_lease_id.as_deref() == Some(lease_id)
        })
    }

    pub fn beat(&mut self, key: &str, lease_id: &str) -> bool {
        let now = now_ms();
        self.expire_stale(now);
        let Some(entry) = self.entries.iter_mut().find(|e| {
            e.key == key
                && e.held_since_ms.is_some()
                && e.control_lease_id.as_deref() == Some(lease_id)
        }) else {
            return false;
        };
        entry.expires_at_ms = Some(now + CONTROL_LEASE_GRACE_MS);
        true
    }

    pub fn release(&mut self, key: &str) -> (ControlSnapshot, bool) {
        self.expire_stale(now_ms());
        let before = self.entries.len();
        self.entries.retain(|e| e.key != key);
        let changed = self.entries.len() != before;
        (ControlSnapshot::none(), changed)
    }

    pub fn release_lease(&mut self, key: &str, lease_id: &str) -> (ControlSnapshot, bool, bool) {
        self.expire_stale(now_ms());
        let matches = self.entries.iter().any(|e| {
            e.key == key
                && e.held_since_ms.is_some()
                && e.control_lease_id.as_deref() == Some(lease_id)
        });
        if !matches {
            return (self.snapshot(key), false, false);
        }
        self.entries.retain(|e| e.key != key);
        (ControlSnapshot::none(), true, true)
    }
}

// ---------------------------------------------------------------------------
// SharedComputerControl (`server/shared-computer-control.ts`)
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct SharedComputerControl {
    /// Active desktop screen leases: id -> expires_at_ms.
    leases: HashMap<String, i64>,
}

impl SharedComputerControl {
    fn expire_stale(&mut self, now: i64) {
        self.leases.retain(|_, expires| now < *expires);
    }

    pub fn acquire(&mut self, id: &str) {
        let now = now_ms();
        self.expire_stale(now);
        // The desktop runs one lent call at a time, so a newer call frees any older lent call's lease.
        self.leases.clear();
        self.leases
            .insert(id.to_owned(), now + SHARED_COMPUTER_LEASE_EXPIRY_MS);
    }

    pub fn renew(&mut self, id: &str) {
        let now = now_ms();
        self.expire_stale(now);
        if let Some(expires) = self.leases.get_mut(id) {
            *expires = now + SHARED_COMPUTER_LEASE_EXPIRY_MS;
        }
    }

    pub fn release(&mut self, id: &str) {
        self.expire_stale(now_ms());
        self.leases.remove(id);
    }
}

// ---------------------------------------------------------------------------
// Local VM Targets, Runtime Detection, and Status (`server/container-computer.ts`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalVmTarget {
    pub key: String,
    pub container_name: String,
    pub workspace_dir: PathBuf,
    pub viewer_port: Option<u16>,
    pub label: String,
}

pub fn shared_local_vm_target(data_dir: &Path) -> LocalVmTarget {
    LocalVmTarget {
        key: "shared".to_owned(),
        container_name: CONTAINER.to_owned(),
        workspace_dir: data_dir.join("vm-home"),
        viewer_port: Some(HOST_VIEWER_PORT),
        label: "shared".to_owned(),
    }
}

pub fn per_bot_local_vm_target(data_dir: &Path, bot_id: &str) -> LocalVmTarget {
    let digest = sha256_hex(bot_id);
    let short = &digest[..16];
    LocalVmTarget {
        key: format!("bot:{digest}"),
        container_name: format!("{CONTAINER}-{short}"),
        workspace_dir: data_dir.join("vm-homes").join(short),
        viewer_port: None,
        label: digest,
    }
}

pub fn pool_local_vm_target(data_dir: &Path, seat: usize) -> LocalVmTarget {
    LocalVmTarget {
        key: format!("pool:{seat}"),
        container_name: format!("{CONTAINER}-p{seat}"),
        workspace_dir: data_dir.join("vm-homes").join(format!("pool-{seat}")),
        viewer_port: None,
        label: format!("pool-{seat}"),
    }
}

/// `viewerTargetId` (`shared/desktop-viewer.ts:7`).
pub fn viewer_target_id(target_key: &str) -> String {
    format!("local/{}", target_key.replacen(':', "-", 1))
}

/// `desktopViewerUrl` (`server/routes/desktop-viewer.ts:31-34`).
pub fn desktop_viewer_url(target: &str, thread_id: Option<&str>) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    ser.append_pair("target", target);
    if let Some(tid) = thread_id {
        ser.append_pair("threadId", tid);
    }
    format!("/desktop-viewer#{}", ser.finish())
}

/// Checks whether any supported host container runtime (`docker`, `podman`, or macOS `container`)
/// exists on `augmentedPath()` without spawning any external process.
pub fn find_container_runtimes(env: &HashMap<String, String>) -> Vec<&'static str> {
    let platform = node_platform();
    let sealed = env.get("OMB_TEST_SEALED_PATH").map(String::as_str) == Some("1");
    let candidates: &[&str] = if platform == "win32" {
        &["podman", "docker"]
    } else if platform == "darwin" {
        &["docker", "podman", "container"]
    } else {
        &["docker", "podman"]
    };

    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(extra) = env.get("OMB_EXTRA_PATH") {
        dirs.extend(std::env::split_paths(extra).filter(|p| !p.as_os_str().is_empty()));
    }
    if let Some(path_var) = env.get("PATH") {
        dirs.extend(std::env::split_paths(path_var).filter(|p| !p.as_os_str().is_empty()));
    }
    let home = env.get("HOME").filter(|s| !s.is_empty()).map(PathBuf::from);
    if let Some(home) = &home {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join("bin"));
        if platform == "darwin" {
            dirs.push(home.join(".docker/bin"));
        }
    }
    if !sealed && platform != "win32" {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
        if platform == "darwin" {
            dirs.push(PathBuf::from("/opt/podman/bin"));
        }
    }

    let mut found = Vec::new();
    for &runtime in candidates {
        let present = dirs
            .iter()
            .any(|dir| is_executable_file(&dir.join(runtime)));
        if present {
            found.push(runtime);
        }
    }
    found
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn setup_commands_no_runtime(platform: &str, target: &LocalVmTarget) -> Value {
    let install: Value = match platform {
        "darwin" => Value::String(
            "brew install podman; podman machine init; podman machine start".to_owned(),
        ),
        "win32" => Value::String("winget install -e --id RedHat.Podman-Desktop".to_owned()),
        _ => Value::Null,
    };
    let view = target
        .viewer_port
        .map(|port| format!("http://127.0.0.1:{port}/vnc.html"))
        .unwrap_or_default();
    let mut obj = Obj::new();
    obj.insert("install".into(), install);
    obj.insert("runtimeStart".into(), Value::Null);
    obj.insert("pull".into(), Value::Null);
    obj.insert("run".into(), Value::Null);
    obj.insert("start".into(), Value::Null);
    obj.insert("stop".into(), Value::Null);
    obj.insert("remove".into(), Value::Null);
    obj.insert("view".into(), Value::String(view));
    Value::Object(obj)
}

/// Builds the exact `localVmPayload(target, auth)` JSON object when no container runtime is
/// installed on the host (exact key order matching `container-computer.ts:297-327` +
/// `server/index.ts:11504-11514`).
pub fn local_vm_payload_no_runtime(
    target: &LocalVmTarget,
    is_paired_session: bool,
    idle_timeout_ms: i64,
    mode: &str,
    max_instances: usize,
) -> Value {
    let platform = node_platform();
    let direct_viewer_url = target
        .viewer_port
        .map(|port| format!("http://127.0.0.1:{port}/vnc.html"))
        .unwrap_or_default();
    let viewer_url = if !is_paired_session {
        direct_viewer_url
    } else if direct_viewer_url.is_empty() {
        String::new()
    } else {
        desktop_viewer_url(&viewer_target_id(&target.key), None)
    };
    let mut obj = Obj::new();
    obj.insert("platform".into(), Value::String(platform.to_owned()));
    obj.insert("runtime".into(), Value::Null);
    obj.insert("available".into(), Value::Array(Vec::new()));
    obj.insert("daemonUp".into(), Value::Bool(false));
    obj.insert("image".into(), Value::Bool(false));
    obj.insert("imageMatches".into(), Value::Bool(false));
    obj.insert("managed".into(), Value::Bool(false));
    obj.insert("container".into(), Value::String("missing".to_owned()));
    obj.insert("network".into(), Value::String("unknown".to_owned()));
    obj.insert("security".into(), Value::String("unknown".to_owned()));
    obj.insert("persistence".into(), Value::String("unknown".to_owned()));
    obj.insert("desktopReady".into(), Value::Bool(false));
    obj.insert("desktop_error".into(), Value::Null);
    obj.insert("create_supported".into(), Value::Bool(true));
    obj.insert("resumable".into(), Value::Bool(false));
    obj.insert("ready".into(), Value::Bool(false));
    obj.insert(
        "problem".into(),
        Value::String("Install a supported container runtime first".to_owned()),
    );
    obj.insert("image_ref".into(), Value::String(IMAGE.to_owned()));
    obj.insert("image_id".into(), Value::Null);
    obj.insert(
        "base_image_ref".into(),
        Value::String(BASE_IMAGE.to_owned()),
    );
    obj.insert(
        "driver_version".into(),
        Value::String(CUA_DRIVER_VERSION.to_owned()),
    );
    obj.insert(
        "container_name".into(),
        Value::String(target.container_name.clone()),
    );
    obj.insert("target_key".into(), Value::String(target.key.clone()));
    obj.insert(
        "workspace_path".into(),
        Value::String(target.workspace_dir.to_string_lossy().into_owned()),
    );
    obj.insert(
        "workspace_guest_path".into(),
        Value::String(VM_WORKSPACE_GUEST.to_owned()),
    );
    obj.insert(
        "viewer_port".into(),
        match target.viewer_port {
            Some(port) => json!(port),
            None => Value::Null,
        },
    );
    obj.insert("viewer_url".into(), Value::String(viewer_url));
    obj.insert("stop_reason".into(), Value::Null);
    obj.insert(
        "commands".into(),
        setup_commands_no_runtime(platform, target),
    );
    obj.insert("idle_timeout_ms".into(), json!(idle_timeout_ms));
    obj.insert("mode".into(), Value::String(mode.to_owned()));
    obj.insert("max_instances".into(), json!(max_instances));
    Value::Object(obj)
}

// ---------------------------------------------------------------------------
// VPS Helpers (`server/vps-computer.ts`, `server/vps-hosts.ts`)
// ---------------------------------------------------------------------------

pub fn vps_container_name(bot_id: &str) -> String {
    let part: String = bot_id
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .take(12)
        .collect();
    let part = if part.is_empty() { "bot" } else { &part };
    let hash = &sha256_hex(bot_id)[..12];
    format!("{VPS_CONTAINER_PREFIX}-{part}-{hash}")
}

pub fn vps_ssh_alias_from_cfg(cfg: &Obj) -> Option<String> {
    cfg.get("vps")
        .and_then(Value::as_object)
        .and_then(|v| get_str(v, "sshAlias"))
        .filter(|alias| is_valid_ssh_alias(alias))
        .map(str::to_owned)
}

pub fn vps_ssh_alias_for_bot(cfg: &Obj, bot: &Obj) -> Option<String> {
    if let Some(bot_alias) = get_str(bot, "vpsAlias").filter(|a| is_valid_ssh_alias(a)) {
        return Some(bot_alias.to_owned());
    }
    vps_ssh_alias_from_cfg(cfg)
}

pub fn vps_aliases_in_play(cfg: &Obj, bots: &[Obj]) -> Vec<String> {
    let mut aliases = Vec::new();
    let mut seen = HashSet::new();
    if let Some(primary) = vps_ssh_alias_from_cfg(cfg)
        && seen.insert(primary.clone())
    {
        aliases.push(primary);
    }
    for bot in bots {
        if let Some(alias) = get_str(bot, "vpsAlias").filter(|a| is_valid_ssh_alias(a))
            && seen.insert(alias.to_owned())
        {
            aliases.push(alias.to_owned());
        }
    }
    aliases
}

/// Exact `emptyStatus(botId, null)` for `GET /api/bots/:id/computer` when `backend === "vps"`
/// and no SSH alias is configured (`server/vps-computer.ts:284-307`).
pub fn unconfigured_vps_bot_computer_payload(bot_id: &str) -> Value {
    let mut obj = Obj::new();
    obj.insert("surface".into(), Value::String("cloud".to_owned()));
    obj.insert("backend".into(), Value::String("vps".to_owned()));
    obj.insert("configured".into(), Value::Bool(false));
    obj.insert("sshAlias".into(), Value::Null);
    obj.insert("daemonUp".into(), Value::Bool(false));
    obj.insert("image".into(), Value::Bool(false));
    obj.insert("imageMatches".into(), Value::Bool(false));
    obj.insert("managed".into(), Value::Bool(false));
    obj.insert("container".into(), Value::String("missing".to_owned()));
    obj.insert("network".into(), Value::String("unknown".to_owned()));
    obj.insert("mounts".into(), Value::String("unknown".to_owned()));
    obj.insert("security".into(), Value::String("unknown".to_owned()));
    obj.insert("desktopReady".into(), Value::Bool(false));
    obj.insert("desktop_error".into(), Value::Null);
    obj.insert("ready".into(), Value::Bool(false));
    obj.insert(
        "problem".into(),
        Value::String("Configure a VPS SSH alias in AI › Other services".to_owned()),
    );
    obj.insert("image_ref".into(), Value::String(IMAGE.to_owned()));
    obj.insert(
        "base_image_ref".into(),
        Value::String(BASE_IMAGE.to_owned()),
    );
    obj.insert(
        "driver_version".into(),
        Value::String(CUA_DRIVER_VERSION.to_owned()),
    );
    obj.insert(
        "container_name".into(),
        Value::String(vps_container_name(bot_id)),
    );
    obj.insert("container_id".into(), Value::Null);
    obj.insert("image_id".into(), Value::Null);
    Value::Object(obj)
}

// ---------------------------------------------------------------------------
// Boat Deletion Journal Read (`server/boat-delete-journal.ts`)
// ---------------------------------------------------------------------------

fn deletion_state_error(detail: &str) -> (u16, String) {
    (
        503,
        format!(
            "Cloud computer deletion is paused because its recovery state is {detail}. \
             Check the Boat provider before repairing OpenMausBot's local state."
        ),
    )
}

fn is_valid_deletion_record(value: &Value) -> bool {
    let Some(record) = value.as_object() else {
        return false;
    };
    let Some(box_id) = record.get("boxId").and_then(Value::as_str) else {
        return false;
    };
    if !is_boat_id(box_id) {
        return false;
    }
    let Some(name) = record.get("name").and_then(Value::as_str) else {
        return false;
    };
    if name.is_empty()
        || utf16_len(name) > 100
        || name.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0))
    {
        return false;
    }
    let owner_ok = match record.get("ownerBotId") {
        Some(Value::Null) => true,
        Some(Value::String(s)) => JOURNAL_BOT_ID_RE.is_match(s),
        _ => false,
    };
    if !owner_ok {
        return false;
    }
    let Some(phase) = record.get("phase").and_then(Value::as_str) else {
        return false;
    };
    if !matches!(phase, "prepared" | "accepted" | "blocked") {
        return false;
    }
    let valid_ts = |k: &str| -> Option<i64> {
        let n = record.get(k)?.as_f64()?;
        (n.is_finite() && n.fract() == 0.0 && n > 0.0 && n <= 9_007_199_254_740_991.0)
            .then_some(n as i64)
    };
    let (Some(req_at), Some(upd_at)) = (valid_ts("requestedAt"), valid_ts("updatedAt")) else {
        return false;
    };
    if upd_at < req_at {
        return false;
    }
    let op_id = match record.get("operationId") {
        None => None,
        Some(Value::String(s)) if BOAT_OP_ID_RE.is_match(s) => Some(s.as_str()),
        Some(_) => return false,
    };
    let status = match record.get("status") {
        None => None,
        Some(Value::String(s))
            if matches!(
                s.as_str(),
                "pending" | "processing" | "blocked" | "completed"
            ) =>
        {
            Some(s.as_str())
        }
        Some(_) => return false,
    };
    match phase {
        "prepared" => op_id.is_none() && status.is_none(),
        "accepted" => {
            op_id.is_some() && matches!(status, Some("pending" | "processing" | "completed"))
        }
        "blocked" => status == Some("blocked"),
        _ => false,
    }
}

/// `getBoatDeletion(boxId)` (`server/boat-delete-journal.ts:492-498`):
/// - Returns `Err((500, "invalid cloud computer id for deletion"))` when `box_id` does not match
///   `BOAT_ID`.
/// - Returns `Ok(true)` if a deletion record for `box_id` exists in `box-delete-requests.json`.
/// - Returns `Ok(false)` if absent or the file does not exist.
/// - Returns `Err((503, ...))` if the journal file is unreadable or corrupt.
pub fn has_recorded_boat_deletion(data_dir: &Path, box_id: &str) -> Result<bool, (u16, String)> {
    if !is_boat_id(box_id) {
        return Err((500, "invalid cloud computer id for deletion".to_owned()));
    }
    let file = data_dir.join("box-delete-requests.json");
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(deletion_state_error("unreadable")),
    };
    let parsed: Value =
        serde_json::from_str(&text).map_err(|_| deletion_state_error("unreadable"))?;
    let Some(root) = parsed.as_object() else {
        return Err(deletion_state_error("invalid"));
    };
    if root.get("version").and_then(Value::as_i64) != Some(1) {
        return Err(deletion_state_error("invalid"));
    }
    let Some(records) = root.get("records").and_then(Value::as_array) else {
        return Err(deletion_state_error("invalid"));
    };
    if records.len() > MAX_BOAT_DELETE_RECORDS || !records.iter().all(is_valid_deletion_record) {
        return Err(deletion_state_error("invalid"));
    }
    let mut seen_ids = HashSet::new();
    let mut seen_ops = HashSet::new();
    for record in records {
        let Some(id) = record.get("boxId").and_then(Value::as_str) else {
            return Err(deletion_state_error("invalid"));
        };
        if !seen_ids.insert(id) {
            return Err(deletion_state_error("invalid"));
        }
        if let Some(op) = record.get("operationId").and_then(Value::as_str)
            && !seen_ops.insert(op)
        {
            return Err(deletion_state_error("invalid"));
        }
    }
    Ok(records
        .iter()
        .any(|record| record.get("boxId").and_then(Value::as_str) == Some(box_id)))
}

// ---------------------------------------------------------------------------
// Surface Resolution (`server/surface.ts:53-85`) & Map Computers (`computer-frames.ts:32-57`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfacePlan {
    pub computer: Option<&'static str>,
    pub browser: bool,
}

fn parse_surface_str(raw: Option<&str>) -> Option<&'static str> {
    match raw {
        Some("cloud") => Some("cloud"),
        Some("vm") => Some("vm"),
        Some("local") => Some("local"),
        Some("browser") => Some("browser"),
        _ => None,
    }
}

fn parse_destination_str(raw: Option<&str>) -> Option<&'static str> {
    match raw {
        Some("cloud") => Some("cloud"),
        Some("vm") => Some("vm"),
        Some("local") => Some("local"),
        Some("browser") => Some("browser"),
        Some("off") => Some("off"),
        _ => None,
    }
}

/// `resolveSurface` (`server/surface.ts:53-85`).
pub fn resolve_surface(
    destination: Option<&str>,
    pinned_surface: Option<&str>,
    browser_on: bool,
) -> SurfacePlan {
    let dest = parse_destination_str(destination);
    if dest == Some("off") {
        return SurfacePlan {
            computer: Some("off"),
            browser: false,
        };
    }
    let pin = parse_surface_str(pinned_surface);
    if pin == Some("browser") {
        return SurfacePlan {
            computer: Some("off"),
            browser: browser_on,
        };
    }
    if let Some(pin) = pin {
        return SurfacePlan {
            computer: Some(pin),
            browser: browser_on,
        };
    }
    if dest == Some("browser") {
        return SurfacePlan {
            computer: Some("off"),
            browser: browser_on,
        };
    }
    if let Some(dest) = dest {
        return SurfacePlan {
            computer: Some(dest),
            browser: browser_on,
        };
    }
    SurfacePlan {
        computer: None,
        browser: browser_on,
    }
}

/// `mapComputers` (`server/routes/computer-frames.ts:32-57`) when Boat is not configured
/// (`machine(owner)` is always `undefined`, so every computer's state is `"off"`).
pub fn map_computers_unconfigured(
    bots: &[Obj],
    team_computers: &[TeamComputerRecord],
) -> Vec<Value> {
    let visible_bots: Vec<&Obj> = bots
        .iter()
        .filter(|bot| bot.get("hidden").and_then(Value::as_bool) != Some(true))
        .collect();
    let teams: Vec<&TeamComputerRecord> = team_computers
        .iter()
        .filter(|tc| tc.section.is_some())
        .collect();
    let shared_by = |tc: &TeamComputerRecord| -> Vec<String> {
        let tc_section = tc.section.as_deref().unwrap_or("");
        visible_bots
            .iter()
            .filter(|bot| {
                get(bot, "computer").and_then(Value::as_str).is_none()
                    && get_str(bot, "cloudBackend") != Some("vps")
                    && section_key(get_str(bot, "section")) == tc_section
            })
            .filter_map(|bot| get_str(bot, "id").map(str::to_owned))
            .collect()
    };
    let mut uses_team: HashSet<String> = HashSet::new();
    let mut team_shared_ids: Vec<Vec<String>> = Vec::with_capacity(teams.len());
    for tc in &teams {
        let ids = shared_by(tc);
        for id in &ids {
            uses_team.insert(id.clone());
        }
        team_shared_ids.push(ids);
    }

    let mut out = Vec::new();
    for bot in &visible_bots {
        if get_str(bot, "cloudBackend") == Some("vps") {
            continue;
        }
        if get_str(bot, "computer") == Some("cloud") {
            let id = get_str(bot, "id").unwrap_or("").to_owned();
            let name = get_str(bot, "name").unwrap_or("").to_owned();
            let mut item = Obj::new();
            item.insert("id".into(), Value::String(id.clone()));
            item.insert("kind".into(), Value::String("bot".to_owned()));
            item.insert("name".into(), Value::String(name));
            item.insert("botIds".into(), Value::Array(vec![Value::String(id)]));
            item.insert("state".into(), Value::String("off".to_owned()));
            out.push(Value::Object(item));
        }
    }
    for (tc, bot_ids) in teams.iter().zip(team_shared_ids) {
        let owner = team_computer_owner(&tc.id);
        let mut item = Obj::new();
        item.insert("id".into(), Value::String(owner));
        item.insert("kind".into(), Value::String("team".to_owned()));
        item.insert("name".into(), Value::String(tc.name.clone()));
        item.insert(
            "section".into(),
            Value::String(tc.section.clone().unwrap_or_default()),
        );
        item.insert(
            "botIds".into(),
            Value::Array(bot_ids.into_iter().map(Value::String).collect()),
        );
        item.insert("state".into(), Value::String("off".to_owned()));
        out.push(Value::Object(item));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zod_uuid_matches_v4_and_special_uuids() {
        assert!(is_zod_uuid("00000000-0000-0000-0000-000000000000"));
        assert!(is_zod_uuid("00000000-0000-4000-8000-000000000099"));
        assert!(is_zod_uuid("ffffffff-ffff-ffff-ffff-ffffffffffff"));
        assert!(!is_zod_uuid("12345678-1234-9234-8234-1234567890ab"));
        assert!(!is_zod_uuid("12345678-1234-4234-0234-1234567890ab"));
        assert!(!is_zod_uuid("not-a-uuid"));
    }

    #[test]
    fn boat_and_vps_identifiers_match_original_patterns() {
        assert!(is_boat_id("bx_23456789"));
        assert!(is_boat_id("bx_abcdefgh"));
        assert!(!is_boat_id("00000000-0000-4000-8000-000000000099"));
        assert!(!is_boat_id("bx_01ilo234")); // 0, 1, i, l, o excluded from Crockford-like set
        let name = vps_container_name("bot-alpha_1");
        assert!(is_managed_vps_container_name(&name));
        assert!(name.starts_with("openmausbot-vps-botalpha1-"));
    }

    #[test]
    fn desktop_viewer_route_parsing_matches_original_regex() {
        assert_eq!(
            parse_desktop_viewer_route("/api/desktop-viewer/local/shared"),
            Some(("local/shared", false))
        );
        assert_eq!(
            parse_desktop_viewer_route("/api/desktop-viewer/local/shared/websockify"),
            Some(("local/shared", true))
        );
        assert_eq!(
            parse_desktop_viewer_route("/api/desktop-viewer/local/pool-0"),
            Some(("local/pool-0", false))
        );
        let digest = sha256_hex("bot-1");
        let bot_path = format!("/api/desktop-viewer/local/bot-{digest}");
        assert_eq!(
            parse_desktop_viewer_route(&bot_path),
            Some((format!("local/bot-{digest}").as_str(), false))
        );
        assert_eq!(
            parse_desktop_viewer_route("/api/desktop-viewer/vps/bot-1"),
            Some(("vps/bot-1", false))
        );
        assert_eq!(
            parse_desktop_viewer_route("/api/desktop-viewer/local/invalid"),
            None
        );
        assert_eq!(
            parse_desktop_viewer_route("/api/desktop-viewer/local/bot-short"),
            None
        );
    }

    #[test]
    fn team_computers_registry_validates_and_persists_mode_600() {
        let dir = std::env::temp_dir().join(format!("orb-tc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let env_id = auth_rs::load_environment_id(&dir).unwrap();
        let tc_id = "11111111-1111-4111-8111-111111111111";
        let reg = json!({
            "version": 1,
            "environmentId": env_id,
            "computers": [
                {
                    "id": tc_id,
                    "name": "Ops Desktop",
                    "section": "Ops",
                    "createdAt": 1_790_000_000_000i64
                }
            ]
        });
        std::fs::write(dir.join("team-computers.json"), reg.to_string()).unwrap();

        let mut loaded = TeamComputers::open(&dir);
        assert_eq!(loaded.list().unwrap().len(), 1);
        assert_eq!(loaded.for_section(Some("Ops")).unwrap().unwrap().id, tc_id);

        let updated = loaded.assign(tc_id, None).unwrap();
        assert_eq!(updated.section, None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("team-computers.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn team_computers_rejects_foreign_workspace_registry() {
        let dir = std::env::temp_dir().join(format!("orb-tc-bad-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let _ = auth_rs::load_environment_id(&dir).unwrap();
        let reg = json!({
            "version": 1,
            "environmentId": "22222222-2222-4222-8222-222222222222",
            "computers": []
        });
        std::fs::write(dir.join("team-computers.json"), reg.to_string()).unwrap();
        let loaded = TeamComputers::open(&dir);
        let err = loaded.list().unwrap_err();
        assert_eq!(err.0, 503);
        assert!(err.1.contains("registry belongs to another workspace"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn computer_control_holds_and_leases_match_original() {
        let mut ctrl = ComputerControl::default();
        assert!(!ctrl.snapshot("bot-1").held);

        let (snap1, changed) = ctrl.take("bot-1");
        assert!(snap1.held && changed);
        let since = snap1.held_since_ms;
        let (snap2, changed2) = ctrl.take("bot-1");
        assert!(snap2.held && !changed2 && snap2.held_since_ms == since);

        let (rel, changed3) = ctrl.release("bot-1");
        assert!(!rel.held && changed3);

        let (snap_l, owned, acquired, ch) =
            ctrl.acquire_lease("bot-1", "lease_1234567890abcd", false);
        assert!(snap_l.held && owned && acquired && ch);
        let (_, owned2, acquired2, ch2) =
            ctrl.acquire_lease("bot-1", "other_1234567890abcd", false);
        assert!(!owned2 && !acquired2 && !ch2);
        assert!(ctrl.beat("bot-1", "lease_1234567890abcd"));
        assert!(!ctrl.beat("bot-1", "other_1234567890abcd"));
        let (_, released_wrong, _) = ctrl.release_lease("bot-1", "other_1234567890abcd");
        assert!(!released_wrong);
        let (snap_r, released_ok, _) = ctrl.release_lease("bot-1", "lease_1234567890abcd");
        assert!(!snap_r.held && released_ok);
    }

    #[test]
    fn sealed_env_reports_no_container_runtimes() {
        let env = HashMap::from([
            ("OMB_TEST_SEALED_PATH".to_owned(), "1".to_owned()),
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
        ]);
        assert!(find_container_runtimes(&env).is_empty());
    }
}
