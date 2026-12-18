//! A folder a test may write, delete and compare: the Rust side of what
//! `scripts/record-move-freeze.mjs` and `scripts/record-themes.mjs` do to their own temp folders
//! (`applySetup`, `snapshot`).
//! Every folder is a fresh one under the system temp directory and is removed when dropped.

use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// A fresh folder, removed when dropped (folders made read-only by a test are opened first).
pub(crate) struct TempFolder(PathBuf);

impl TempFolder {
    pub(crate) fn new(label: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "orb-{label}-test-{}-{n}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        make_dir(&dir);
        Self(dir)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFolder {
    fn drop(&mut self) {
        unlock(&self.0);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn unlock(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) {
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700));
            unlock(&path);
        }
    }
}

pub(crate) fn make_dir(path: &Path) {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .expect("make dir");
}

pub(crate) fn unhex(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex"))
        .collect()
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The recorders' `applySetup`: each entry is `{ path, text | hex | size | link | dir: true, mode? }`.
/// Parents and folders are made with `dir_mode`, files `0644` unless a mode is given; modes are
/// set last, the last entry first, so that a folder made read-only can still be filled. `<root>`
/// in a link is the folder itself; `size` makes a file of that many bytes that begins with `head`.
pub(crate) fn apply_setup_as(root: &Path, entries: &Value, dir_mode: u32) {
    let dirs = |path: &Path| {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(dir_mode)
            .create(path)
            .expect("make dir");
    };
    let mut late = Vec::new();
    for entry in entries.as_array().expect("setup entries") {
        let path = root.join(entry["path"].as_str().unwrap());
        dirs(path.parent().unwrap());
        let is_dir = entry["dir"].as_bool().unwrap_or(false);
        if is_dir {
            dirs(&path);
        } else if let Some(target) = entry["link"].as_str() {
            let target = target.replace("<root>", &root.to_string_lossy());
            std::os::unix::fs::symlink(target, &path).expect("symlink");
            continue;
        } else if let Some(size) = entry["size"].as_u64() {
            std::fs::write(&path, unhex(entry["head"].as_str().unwrap_or(""))).expect("write head");
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .expect("open");
            file.set_len(size).expect("set size");
        } else if let Some(hex) = entry["hex"].as_str() {
            std::fs::write(&path, unhex(hex)).expect("write hex");
        } else {
            std::fs::write(&path, entry["text"].as_str().unwrap()).expect("write text");
        }
        let mode =
            entry["mode"]
                .as_u64()
                .unwrap_or(if is_dir { u64::from(dir_mode) } else { 0o644 }) as u32;
        late.push((path, mode));
    }
    for (path, mode) in late.into_iter().rev() {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("chmod");
    }
}

/// [`apply_setup_as`] with folders of mode `0700`.
pub(crate) fn apply_setup(root: &Path, entries: &Value) {
    apply_setup_as(root, entries, 0o700);
}

/// The folder's own path in a text, as the recorders write it: `<root>`, whether the text names
/// the folder as it was given or by its real path.
pub(crate) fn unrooted(root: &Path, text: &str) -> String {
    let real = std::fs::canonicalize(root).expect("real path");
    text.replace(&*real.to_string_lossy(), "<root>")
        .replace(&*root.to_string_lossy(), "<root>")
}

/// The recorders' `snapshot`: every entry under the folder with its kind, mode and contents, in
/// JavaScript's default order of names (UTF-16 code units). A file over 100,000 bytes is its size
/// and SHA-256.
pub(crate) fn snapshot(root: &Path) -> Value {
    use sha2::Digest;
    fn walk(top: &Path, dir: &Path, prefix: &str, out: &mut Vec<Value>) {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("read dir")
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        for name in names {
            let path = dir.join(&name);
            let rel = format!("{prefix}{name}");
            let meta = std::fs::symlink_metadata(&path).expect("lstat");
            let bits = meta.permissions().mode();
            let mode = format!("{:o}", bits & 0o777);
            if meta.file_type().is_symlink() {
                let link = std::fs::read_link(&path).unwrap();
                out.push(json!({ "path": rel, "link": unrooted(top, &link.to_string_lossy()) }));
            } else if meta.is_dir() {
                out.push(json!({ "path": rel, "dir": true, "mode": mode }));
                if bits & 0o400 != 0 {
                    walk(top, &path, &format!("{rel}/"), out);
                }
            } else if !meta.is_file() {
                out.push(json!({ "path": rel, "mode": mode, "special": true }));
            } else if bits & 0o400 == 0 {
                out.push(json!({ "path": rel, "mode": mode, "unreadable": true }));
            } else {
                let bytes = std::fs::read(&path).expect("read file");
                if bytes.len() > 100_000 {
                    let digest = hex(&sha2::Sha256::digest(&bytes));
                    out.push(
                        json!({ "path": rel, "mode": mode, "bytes": bytes.len(), "sha256": digest }),
                    );
                    continue;
                }
                match String::from_utf8(bytes) {
                    Ok(text) => out.push(json!({ "path": rel, "mode": mode, "text": text })),
                    Err(error) => {
                        out.push(
                            json!({ "path": rel, "mode": mode, "hex": hex(error.as_bytes()) }),
                        );
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, "", &mut out);
    Value::Array(out)
}
