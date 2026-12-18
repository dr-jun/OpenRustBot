//! `<data>/doctor-backups/<time>/` (`server/doctor/backup.ts`): every fix puts what it is about to change
//! here first, at the same path it has in the data folder, and writes a line in `manifest.json`. Made
//! on the first fix of a run, so a run that changes nothing leaves no folder. Owner-only: it holds
//! copies of the registries.

use data_dir_lease_rs::path::{dirname, join};
use serde_json::{Map, Value, json};

use crate::files::{iso, relative, run_time};

pub const DOCTOR_BACKUPS_DIR: &str = "doctor-backups";
/// The newest runs' copies kept; an older run's go when a new run copies something.
pub const DOCTOR_BACKUPS_KEPT: usize = 10;
/// A run that kept a copy of `bots.json` or `groups.json` is kept this long whatever else.
pub const DOCTOR_BACKUPS_REGISTRY_DAYS: f64 = 30.0;
/// The older runs together stay under this; the oldest go first.
pub const DOCTOR_BACKUPS_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct BackupLimits {
    pub kept: usize,
    pub registry_days: f64,
    pub max_bytes: u64,
}

impl Default for BackupLimits {
    fn default() -> Self {
        Self {
            kept: DOCTOR_BACKUPS_KEPT,
            registry_days: DOCTOR_BACKUPS_REGISTRY_DAYS,
            max_bytes: DOCTOR_BACKUPS_MAX_BYTES,
        }
    }
}

fn tighten(path: &str, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
}

fn make_dir(path: &str, recursive: bool) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(recursive);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// `writeFileSync(path, text, { mode: 0o600 })`: the mode is for a file this makes.
fn write_private(path: &str, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(text.as_bytes())
}

/// `cpSync(from, to, { recursive: true, errorOnExist: true, force: false })`.
fn copy_tree(from: &str, to: &str) -> std::io::Result<()> {
    std::fs::create_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let (source, target) = (join(&[from, name]), join(&[to, name]));
        if entry.file_type()?.is_dir() {
            copy_tree(&source, &target)?;
        } else if std::path::Path::new(&target).exists() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "the copy is already there",
            ));
        } else {
            std::fs::copy(&source, &target)?;
        }
    }
    Ok(())
}

/// The run kept a copy of `bots.json` or `groups.json`; one whose manifest cannot be read is taken to have.
fn holds_registry(folder: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(join(&[folder, "manifest.json"])) else {
        return true;
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(manifest) => match manifest.get("entries") {
            Some(Value::Array(entries)) => entries
                .iter()
                .any(|entry| entry.get("check").and_then(Value::as_str) == Some("registry")),
            _ => true,
        },
        Err(_) => true,
    }
}

fn bytes_in(path: &str) -> u64 {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if !metadata.is_dir() {
        return metadata.len();
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .map(|name| bytes_in(&join(&[path, &name])))
        .sum()
}

/// `^\d{4}-\d{2}-\d{2}T`: a run's folder.
fn looks_like_run(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() >= 11
        && bytes[..11].iter().enumerate().all(|(at, byte)| match at {
            4 | 7 => *byte == b'-',
            10 => *byte == b'T',
            _ => byte.is_ascii_digit(),
        })
}

pub struct DoctorBackup<'a> {
    data_dir: String,
    now: &'a dyn Fn() -> f64,
    limits: BackupLimits,
    folder: Option<String>,
    entries: Vec<Value>,
}

impl<'a> DoctorBackup<'a> {
    pub fn new(data_dir: &str, now: &'a dyn Fn() -> f64, limits: BackupLimits) -> Self {
        Self {
            data_dir: data_dir.to_owned(),
            now,
            limits,
            folder: None,
            entries: Vec::new(),
        }
    }

    /// The run's folder, once anything was put in it.
    pub fn path(&self) -> Option<&str> {
        self.folder.as_deref()
    }

    fn open(&mut self) -> std::io::Result<String> {
        if let Some(folder) = &self.folder {
            return Ok(folder.clone());
        }
        let root = join(&[&self.data_dir, DOCTOR_BACKUPS_DIR]);
        make_dir(&root, true)?;
        tighten(&root, 0o700);
        // No colons: the folder name is valid on Windows too.
        let stamp = iso((self.now)());
        let base = format!("{}Z", &stamp[..19]).replace(':', "-");
        let mut name = base.clone();
        let mut n = 2;
        while std::path::Path::new(&join(&[&root, &name])).exists() {
            name = format!("{base}-{n}");
            n += 1;
        }
        let folder = join(&[&root, &name]);
        make_dir(&folder, false)?;
        self.folder = Some(folder.clone());
        self.prune(&root, &name);
        Ok(folder)
    }

    /// Beyond the newest runs, and while the older runs together are over the size cap, the oldest go;
    /// never one that kept a registry copy in the last 30 days.
    fn prune(&self, root: &str, current: &str) {
        let hold_since = (self.now)() - self.limits.registry_days * 86_400_000.0;
        let Ok(entries) = std::fs::read_dir(root) else {
            return;
        };
        // The names sort by time.
        let mut runs: Vec<String> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name != current && looks_like_run(name))
            .collect();
        runs.sort();
        let sizes: Vec<u64> = runs
            .iter()
            .map(|run| bytes_in(&join(&[root, run])))
            .collect();
        let mut total: u64 = sizes.iter().sum();
        for (at, run) in runs.iter().enumerate() {
            let beyond = runs.len() - at > self.limits.kept.saturating_sub(1);
            let folder = join(&[root, run]);
            let held =
                run_time(run).unwrap_or(f64::INFINITY) >= hold_since && holds_registry(&folder);
            if (!beyond && total <= self.limits.max_bytes) || held {
                continue;
            }
            if std::fs::remove_dir_all(&folder).is_ok() {
                total -= sizes[at];
            }
        }
    }

    fn target(&mut self, path: &str) -> std::io::Result<String> {
        let in_data = relative(&self.data_dir, path);
        let safe = if in_data.is_empty() || in_data.starts_with("..") || in_data.contains("../") {
            path.split(['\\', '/'])
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("_")
        } else {
            in_data
        };
        let to = join(&[&self.open()?, &safe]);
        make_dir(&dirname(&to), true)?;
        Ok(to)
    }

    /// A copy of `path` (a file or a folder); the original stays. Returns where the copy is.
    pub fn copy(
        &mut self,
        check: &str,
        path: &str,
        action: Option<&str>,
    ) -> std::io::Result<String> {
        let to = self.target(path)?;
        if std::fs::metadata(path)?.is_dir() {
            copy_tree(path, &to)?;
        } else {
            std::fs::copy(path, &to)?;
            tighten(&to, 0o600);
        }
        self.record(
            check,
            action.unwrap_or("copied before the fix"),
            path,
            Some(&to),
            None,
        )?;
        Ok(to)
    }

    /// Moves `path` into the backup (one rename, the data folder and its backups being one filesystem).
    pub fn move_in(
        &mut self,
        check: &str,
        path: &str,
        action: Option<&str>,
    ) -> std::io::Result<String> {
        let to = self.target(path)?;
        std::fs::rename(path, &to)?;
        self.record(
            check,
            action.unwrap_or("moved out of the data folder"),
            path,
            Some(&to),
            None,
        )?;
        Ok(to)
    }

    /// A change with nothing to copy (a mode, a folder made): written down only.
    pub fn note(
        &mut self,
        check: &str,
        action: &str,
        path: &str,
        mode: Option<u32>,
    ) -> std::io::Result<()> {
        self.open()?;
        self.record(check, action, path, None, mode)
    }

    fn record(
        &mut self,
        check: &str,
        action: &str,
        path: &str,
        saved_as: Option<&str>,
        mode: Option<u32>,
    ) -> std::io::Result<()> {
        let mut entry = Map::new();
        entry.insert("check".into(), json!(check));
        entry.insert("action".into(), json!(action));
        entry.insert("path".into(), json!(path));
        if let Some(saved_as) = saved_as {
            entry.insert("savedAs".into(), json!(saved_as));
        }
        if let Some(mode) = mode {
            entry.insert("mode".into(), json!(format!("0{:o}", mode & 0o777)));
        }
        self.entries.push(Value::Object(entry));
        let manifest = join(&[&self.open()?, "manifest.json"]);
        let text =
            serde_json::to_string_pretty(&json!({ "entries": self.entries })).unwrap_or_default();
        write_private(&manifest, &format!("{text}\n"))
    }
}
