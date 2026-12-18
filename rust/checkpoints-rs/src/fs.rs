//! The `node:fs` calls of `server/checkpoints.ts`, with the modes it gives what it writes and the
//! text Node gives an error (which reaches only the warnings the original logs).

use std::fs::{DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

use crate::exec::Failure;

/// The `code` of a Node file-system error, for the errors a shadow repository can meet.
pub(crate) fn errno_name(err: &io::Error) -> Option<&'static str> {
    use io::ErrorKind as Kind;
    Some(match err.kind() {
        Kind::NotFound => "ENOENT",
        Kind::PermissionDenied => match err.raw_os_error() {
            Some(1) => "EPERM",
            _ => "EACCES",
        },
        Kind::AlreadyExists => "EEXIST",
        Kind::NotADirectory => "ENOTDIR",
        Kind::IsADirectory => "EISDIR",
        Kind::DirectoryNotEmpty => "ENOTEMPTY",
        Kind::InvalidFilename => "ENAMETOOLONG",
        Kind::StorageFull => "ENOSPC",
        Kind::ReadOnlyFilesystem => "EROFS",
        Kind::ResourceBusy => "EBUSY",
        Kind::InvalidInput => "EINVAL",
        _ => return None,
    })
}

fn description(code: &str) -> &'static str {
    match code {
        "ENOENT" => "no such file or directory",
        "EPERM" => "operation not permitted",
        "EACCES" => "permission denied",
        "EEXIST" => "file already exists",
        "ENOTDIR" => "not a directory",
        "EISDIR" => "illegal operation on a directory",
        "ENOTEMPTY" => "directory not empty",
        "ENAMETOOLONG" => "name too long",
        "ENOSPC" => "no space left on device",
        "EROFS" => "read-only file system",
        "EBUSY" => "resource busy or locked",
        _ => "invalid argument",
    }
}

/// `ENOENT: no such file or directory, open '/path'`.
pub(crate) fn node_error(err: &io::Error, syscall: &str, path: &str) -> Failure {
    Failure::error(match errno_name(err) {
        Some(code) => format!("{code}: {}, {syscall} '{path}'", description(code)),
        None => format!("{err}, {syscall} '{path}'"),
    })
}

/// `existsSync(path)`: follows links, and any error is "no".
pub(crate) fn exists(path: &str) -> bool {
    std::fs::metadata(path).is_ok()
}

/// `mkdirSync(path, { recursive: true, mode })`; `None` is Node's default 0o777.
pub(crate) fn mkdir_recursive(path: &str, mode: Option<u32>) -> Result<(), Failure> {
    DirBuilder::new()
        .recursive(true)
        .mode(mode.unwrap_or(0o777))
        .create(path)
        .map_err(|err| node_error(&err, "mkdir", path))
}

/// `writeFileSync(path, data, { mode })`; `None` is Node's default 0o666. The mode is given only to
/// a file this call creates.
pub(crate) fn write_file(path: &str, data: &[u8], mode: Option<u32>) -> Result<(), Failure> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode.unwrap_or(0o666))
        .open(path)
        .and_then(|mut file| file.write_all(data))
        .map_err(|err| node_error(&err, "open", path))
}

/// `readFileSync(path, "utf8")`.
pub(crate) fn read_utf8(path: &str) -> io::Result<String> {
    Ok(String::from_utf8_lossy(&std::fs::read(path)?).into_owned())
}

/// `rmSync(path, { force: true })`: one file or link; nothing there is not an error.
pub(crate) fn rm_force(path: &str) -> Result<(), Failure> {
    match std::fs::symlink_metadata(path) {
        Err(err) if matches!(err.kind(), io::ErrorKind::NotFound) => Ok(()),
        Err(err) => Err(node_error(&err, "lstat", path)),
        Ok(stats) if stats.is_dir() => Err(Failure::error(format!(
            "Path is a directory: rm returned EISDIR (is a directory) {path}"
        ))),
        Ok(_) => match std::fs::remove_file(path) {
            Err(err) if !matches!(err.kind(), io::ErrorKind::NotFound) => {
                Err(node_error(&err, "rm", path))
            }
            _ => Ok(()),
        },
    }
}

/// `rmSync(path, { recursive: true, force: true })`. A link is removed, never followed.
pub(crate) fn rm_recursive_force(path: &str) -> Result<(), Failure> {
    let removed = match std::fs::symlink_metadata(path) {
        Err(err) if matches!(err.kind(), io::ErrorKind::NotFound) => return Ok(()),
        Err(err) => return Err(node_error(&err, "lstat", path)),
        Ok(stats) if stats.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
    };
    match removed {
        Err(err) if !matches!(err.kind(), io::ErrorKind::NotFound) => {
            Err(node_error(&err, "rm", path))
        }
        _ => Ok(()),
    }
}

/// `statSync(path, { throwIfNoEntry: false })?.mtimeMs`: `None` where nothing is there.
pub(crate) fn mtime_ms(path: &str) -> Result<Option<f64>, Failure> {
    match std::fs::metadata(path) {
        Ok(stats) => {
            let modified = stats
                .modified()
                .map_err(|err| node_error(&err, "stat", path))?;
            Ok(Some(match modified.duration_since(std::time::UNIX_EPOCH) {
                Ok(since) => since.as_secs_f64() * 1000.0,
                Err(before) => -before.duration().as_secs_f64() * 1000.0,
            }))
        }
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(node_error(&err, "stat", path)),
    }
}
