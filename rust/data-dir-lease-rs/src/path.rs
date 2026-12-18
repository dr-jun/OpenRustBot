//! `node:path` for POSIX paths, as far as the lease uses it: `join` (which normalizes) and `dirname`.
//! The lease names its files in refusals and in `describe`, so the text of a path has to be the text
//! Node makes of it.

/// `path.posix.normalize(path)`.
pub fn normalize(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let absolute = path.starts_with('/');
    let trailing = path.ends_with('/');
    let mut kept: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if kept.last().is_some_and(|last| *last != "..") {
                    kept.pop();
                } else if !absolute {
                    kept.push("..");
                }
            }
            segment => kept.push(segment),
        }
    }
    let mut out = kept.join("/");
    if out.is_empty() {
        return if absolute {
            "/".to_owned()
        } else if trailing {
            "./".to_owned()
        } else {
            ".".to_owned()
        };
    }
    if trailing {
        out.push('/');
    }
    if absolute { format!("/{out}") } else { out }
}

/// `path.posix.join(...parts)`.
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

/// `path.posix.dirname(path)`.
pub fn dirname(path: &str) -> String {
    let bytes = path.as_bytes();
    if bytes.is_empty() {
        return ".".to_owned();
    }
    let has_root = bytes[0] == b'/';
    let mut end = None;
    let mut matched_slash = true;
    for at in (1..bytes.len()).rev() {
        if bytes[at] == b'/' {
            if !matched_slash {
                end = Some(at);
                break;
            }
        } else {
            matched_slash = false;
        }
    }
    match end {
        None if has_root => "/".to_owned(),
        None => ".".to_owned(),
        Some(1) if has_root => "//".to_owned(),
        Some(end) => path[..end].to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers of Node v24's `path.posix` to the same arguments.
    #[test]
    fn joins_and_parents_are_nodes() {
        for (parts, joined) in [
            (
                vec!["/tmp/x", "openmausbot-server.lease"],
                "/tmp/x/openmausbot-server.lease",
            ),
            (vec!["/tmp/x/", "a"], "/tmp/x/a"),
            (vec!["/tmp//x/../y/.", "a"], "/tmp/y/a"),
            (vec!["rel", ".child", "a"], "rel/.child/a"),
            (vec!["./rel/", "a"], "rel/a"),
            (vec!["../up", "a"], "../up/a"),
            (vec!["/..", "a"], "/a"),
            (vec!["/", "a"], "/a"),
            (vec![" ", "a"], " /a"),
        ] {
            assert_eq!(join(&parts), joined, "{parts:?}");
        }
        assert_eq!(normalize("a/.."), ".");
        assert_eq!(normalize("a/../"), "./");
        assert_eq!(normalize("/a/.."), "/");
        for (path, parent) in [
            ("/tmp/x/openmausbot-server.lease", "/tmp/x"),
            ("/lease", "/"),
            ("lease", "."),
            ("rel/lease", "rel"),
            ("//lease", "//"),
            ("/a/b/", "/a"),
        ] {
            assert_eq!(dirname(path), parent, "{path}");
        }
    }
}
