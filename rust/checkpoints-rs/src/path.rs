//! `node:path` (POSIX) and `fs.realpathSync` as far as `server/checkpoints.ts` uses them.
//!
//! The shadow repository's name is a hash of the text `resolve(realpathSync(resolve(cwd)))` makes, so
//! the text of a path has to be the text Node makes of it: `realpathSync` is the JavaScript walk (it
//! resolves symbolic links and keeps the spelling it was given), not `realpath(3)`, which on macOS
//! also restores the case and the Unicode form stored on disk. `refusalReason` uses the native one.

use std::collections::{HashMap, HashSet};
use std::io;
use std::os::unix::fs::MetadataExt;

/// `normalizeString(path, allowAboveRoot, "/", isPosixPathSeparator)` of Node's `lib/path.js`.
fn normalize_string(path: &str, allow_above_root: bool) -> String {
    let bytes = path.as_bytes();
    let mut res = String::new();
    let mut last_segment_length: isize = 0;
    let mut last_slash: isize = -1;
    let mut dots: isize = 0;
    let mut code = 0u8;
    let len = bytes.len() as isize;
    let mut i: isize = 0;
    while i <= len {
        if i < len {
            code = bytes[i as usize];
        } else if code == b'/' {
            break;
        } else {
            code = b'/';
        }
        if code == b'/' {
            if last_slash == i - 1 || dots == 1 {
                // nothing
            } else if dots == 2 {
                let tail = res.as_bytes();
                if tail.len() < 2
                    || last_segment_length != 2
                    || tail[tail.len() - 1] != b'.'
                    || tail[tail.len() - 2] != b'.'
                {
                    if res.len() > 2 {
                        match res.rfind('/') {
                            None => {
                                res.clear();
                                last_segment_length = 0;
                            }
                            Some(at) => {
                                res.truncate(at);
                                last_segment_length = res.len() as isize
                                    - 1
                                    - res.rfind('/').map_or(-1, |found| found as isize);
                            }
                        }
                        last_slash = i;
                        dots = 0;
                        i += 1;
                        continue;
                    } else if !res.is_empty() {
                        res.clear();
                        last_segment_length = 0;
                        last_slash = i;
                        dots = 0;
                        i += 1;
                        continue;
                    }
                }
                if allow_above_root {
                    res.push_str(if res.is_empty() { ".." } else { "/.." });
                    last_segment_length = 2;
                }
            } else {
                let segment = &path[(last_slash + 1) as usize..i as usize];
                if !res.is_empty() {
                    res.push('/');
                }
                res.push_str(segment);
                last_segment_length = i - last_slash - 1;
            }
            last_slash = i;
            dots = 0;
        } else if code == b'.' && dots != -1 {
            dots += 1;
        } else {
            dots = -1;
        }
        i += 1;
    }
    res
}

/// `path.isAbsolute(path)`.
pub fn is_absolute(path: &str) -> bool {
    path.starts_with('/')
}

/// `path.resolve(...parts)` with the working directory `cwd` for a relative result.
pub fn resolve_from(cwd: &str, parts: &[&str]) -> String {
    let mut resolved = String::new();
    let mut absolute = false;
    for part in parts.iter().rev().chain(std::iter::once(&cwd)) {
        if absolute {
            break;
        }
        if part.is_empty() {
            continue;
        }
        resolved = format!("{part}/{resolved}");
        absolute = part.starts_with('/');
    }
    let normalized = normalize_string(&resolved, !absolute);
    if absolute {
        format!("/{normalized}")
    } else if normalized.is_empty() {
        ".".to_owned()
    } else {
        normalized
    }
}

/// `path.resolve(...parts)`: `process.cwd()` is read only when no part is absolute.
pub fn resolve(parts: &[&str]) -> String {
    if parts.iter().any(|part| part.starts_with('/')) {
        return resolve_from("", parts);
    }
    let cwd = std::env::current_dir()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    resolve_from(&cwd, parts)
}

/// `path.normalize(path)`.
pub fn normalize(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let absolute = path.starts_with('/');
    let trailing = path.ends_with('/');
    let mut out = normalize_string(path, !absolute);
    if out.is_empty() {
        if absolute {
            return "/".to_owned();
        }
        return if trailing { "./" } else { "." }.to_owned();
    }
    if trailing {
        out.push('/');
    }
    if absolute { format!("/{out}") } else { out }
}

/// `path.join(...parts)`.
pub fn join(parts: &[&str]) -> String {
    let joined = parts
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("/");
    if joined.is_empty() {
        return ".".to_owned();
    }
    normalize(&joined)
}

/// `path.dirname(path)`.
pub fn dirname(path: &str) -> String {
    let bytes = path.as_bytes();
    if bytes.is_empty() {
        return ".".to_owned();
    }
    let has_root = bytes[0] == b'/';
    let mut end: isize = -1;
    let mut matched_slash = true;
    let mut i = bytes.len() as isize - 1;
    while i >= 1 {
        if bytes[i as usize] == b'/' {
            if !matched_slash {
                end = i;
                break;
            }
        } else {
            matched_slash = false;
        }
        i -= 1;
    }
    if end == -1 {
        return if has_root { "/" } else { "." }.to_owned();
    }
    if has_root && end == 1 {
        return "//".to_owned();
    }
    path[..end as usize].to_owned()
}

/// `fs.realpathSync(path)`, the JavaScript walk of Node's `lib/fs.js`: each component is `lstat`ed and
/// a symbolic link is read and resolved against its folder, then the walk starts over. The spelling
/// of every component that is not a link stays as given.
pub fn realpath_js(path: &str) -> io::Result<String> {
    let mut p = resolve(&[path]);
    let mut seen_links: HashMap<(u64, u64), String> = HashMap::new();
    let mut known_hard: HashSet<String> = HashSet::new();
    let mut current = "/".to_owned();
    let mut pos = 1usize;
    while pos < p.len() {
        let previous = current.clone();
        let base;
        match p[pos..].find('/').map(|at| at + pos) {
            None => {
                let last = &p[pos..];
                current.push_str(last);
                base = format!("{previous}{last}");
                pos = p.len();
            }
            Some(result) => {
                current.push_str(&p[pos..=result]);
                base = format!("{previous}{}", &p[pos..result]);
                pos = result + 1;
            }
        }
        if known_hard.contains(&base) {
            continue;
        }
        let stats = std::fs::symlink_metadata(&base)?;
        if !stats.file_type().is_symlink() {
            known_hard.insert(base);
            continue;
        }
        let id = (stats.dev(), stats.ino());
        let link_target = match seen_links.get(&id) {
            Some(target) => target.clone(),
            None => {
                std::fs::metadata(&base)?;
                let target = std::fs::read_link(&base)?.to_string_lossy().into_owned();
                seen_links.insert(id, target.clone());
                target
            }
        };
        let resolved_link = resolve(&[&previous, &link_target]);
        p = resolve(&[&resolved_link, &p[pos..]]);
        current = "/".to_owned();
        pos = 1;
    }
    Ok(p)
}

/// `fs.realpathSync.native(path)`: `realpath(3)`.
pub fn realpath_native(path: &str) -> io::Result<String> {
    Ok(std::fs::canonicalize(path)?.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_keeps_an_absolute_path_and_drops_dots() {
        assert_eq!(resolve(&["/a/b/../c/./d/"]), "/a/c/d");
        assert_eq!(resolve(&["/a", "/b", "c"]), "/b/c");
        assert_eq!(resolve(&["/"]), "/");
        assert_eq!(resolve(&["/.."]), "/");
        assert_eq!(resolve_from("/w", &["x/../y"]), "/w/y");
        assert_eq!(resolve_from("/w", &[""]), "/w");
    }

    #[test]
    fn join_normalizes() {
        assert_eq!(join(&["/a", "b", "../c"]), "/a/c");
        assert_eq!(join(&["/a", "", "b/"]), "/a/b/");
        assert_eq!(join(&["", ""]), ".");
    }

    #[test]
    fn dirname_is_nodes() {
        assert_eq!(dirname("/a/b/c"), "/a/b");
        assert_eq!(dirname("/a"), "/");
        assert_eq!(dirname("a"), ".");
        assert_eq!(dirname("/a/b/"), "/a");
    }
}
