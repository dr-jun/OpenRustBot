//! `refusalReason`: the folders no checkpoint is ever taken of.

use crate::path::{is_absolute, join, realpath_native, resolve};

/// `os.homedir()`: `HOME` when it is set (even to nothing), else the account's home.
pub fn homedir() -> String {
    match std::env::var_os("HOME") {
        Some(home) => home.to_string_lossy().into_owned(),
        None => std::env::home_dir()
            .map(|home| home.to_string_lossy().into_owned())
            .unwrap_or_default(),
    }
}

/// `refusalReason(cwd)`: never the home folder, Desktop, Documents, Downloads or the root, which
/// would trawl unbounded personal data into a repository. `None` when the folder may be snapshotted.
pub fn refusal_reason(cwd: &str) -> Option<String> {
    refusal_reason_at(cwd, &homedir())
}

/// `refusalReason(cwd)` with `home` for `os.homedir()`.
pub fn refusal_reason_at(cwd: &str, home: &str) -> Option<String> {
    if !is_absolute(cwd) {
        return Some("the working folder must be an absolute path".to_owned());
    }
    let requested = resolve(&[cwd]);
    let (Ok(stat), Ok(dir)) = (std::fs::metadata(&requested), realpath_native(&requested)) else {
        return Some("the working folder does not exist".to_owned());
    };
    if !stat.is_dir() {
        return Some("the working folder is not a folder".to_owned());
    }
    if dir == "/" {
        return Some("checkpoints are not taken at the filesystem root".to_owned());
    }
    // Where the original would throw (a home that exists and whose real path cannot be read), the
    // path as asked for stands in.
    let real = |path: &str| {
        if crate::fs::exists(path) {
            realpath_native(path).unwrap_or_else(|_| path.to_owned())
        } else {
            path.to_owned()
        }
    };
    let requested_home = resolve(&[home]);
    if requested == requested_home || dir == real(&requested_home) {
        return Some("checkpoints are not taken in the home folder".to_owned());
    }
    for name in ["Desktop", "Documents", "Downloads"] {
        let requested_protected = join(&[&requested_home, name]);
        if requested == requested_protected || dir == real(&requested_protected) {
            return Some(format!("checkpoints are not taken in the {name} folder"));
        }
    }
    None
}
