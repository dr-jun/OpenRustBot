use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Creates an unpredictable owner-only (`0o700`) temporary directory inside `std::env::temp_dir()`.
/// Never uses `recursive(true)` and never `chmod`s after creation: fails if the path already exists.
pub fn create_private_temp_dir(prefix: &str) -> Result<PathBuf, String> {
    create_private_temp_dir_in(&std::env::temp_dir(), prefix)
}

pub(super) fn create_private_temp_dir_in(base: &Path, prefix: &str) -> Result<PathBuf, String> {
    let dir = base.join(format!("{prefix}{}", uuid::Uuid::new_v4().simple()));
    create_private_dir_at(&dir)?;
    Ok(dir)
}

pub(super) fn temp_base_for(env: &HashMap<String, String>) -> PathBuf {
    env.get("TMPDIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

fn create_private_dir_at(dir: &Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .map_err(|e| format!("could not create private temp dir {}: {e}", dir.display()))
}

/// Creates a private (`0o700`) temporary directory and a `0o600` file inside it with `create_new(true)`.
/// Removes the directory on any write error so no partial temp directory leaks.
pub(super) fn create_private_temp_file_in(
    base: &Path,
    prefix: &str,
    filename: &str,
    contents: &str,
) -> Result<(PathBuf, PathBuf), String> {
    let dir = create_private_temp_dir_in(base, prefix)?;
    let file = dir.join(filename);
    if let Err(err) = write_new_private_file(&file, contents) {
        let _ = remove_private_temp_dir(&dir);
        return Err(err);
    }
    Ok((dir, file))
}

#[cfg(test)]
fn create_private_temp_file(
    prefix: &str,
    filename: &str,
    contents: &str,
) -> Result<(PathBuf, PathBuf), String> {
    create_private_temp_file_in(&std::env::temp_dir(), prefix, filename, contents)
}

pub(super) fn write_new_private_file(file: &Path, contents: &str) -> Result<(), String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut handle = options
        .open(file)
        .map_err(|e| format!("could not create private temp file {}: {e}", file.display()))?;
    handle
        .write_all(contents.as_bytes())
        .map_err(|e| format!("could not write private temp file {}: {e}", file.display()))
}

/// Port of `removePrivateTempDir` (`server/drivers/claude.ts:323-331`): removes a private temp dir
/// with up to 3 retries (50 ms delay) and returns true when absent or removed.
pub(super) fn remove_private_temp_dir(dir: &Path) -> bool {
    for attempt in 0..=3 {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) if attempt < 3 => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return false,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_temp_file_enforces_700_600_unpredictable_and_create_new() {
        let (dir1, file1) =
            create_private_temp_file("orb-test-prompt-", "prompt.txt", "secret one").unwrap();
        let (dir2, file2) =
            create_private_temp_file("orb-test-prompt-", "prompt.txt", "secret two").unwrap();
        assert_ne!(dir1, dir2);
        assert_eq!(std::fs::read_to_string(&file1).unwrap(), "secret one");
        assert_eq!(std::fs::read_to_string(&file2).unwrap(), "secret two");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&dir1).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&file1).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(&dir2).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&file2).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        // Error writing file inside freshly created dir removes the temp dir cleanly.
        let fail_prefix = format!("orb-test-filefail-{}-", uuid::Uuid::new_v4());
        assert!(create_private_temp_file(&fail_prefix, "missing/prompt.txt", "x").is_err());
        let leftover: Vec<_> = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(&fail_prefix))
            .collect();
        assert!(leftover.is_empty(), "temp dir leaked on file write failure");

        remove_private_temp_dir(&dir1);
        remove_private_temp_dir(&dir2);
        assert!(!dir1.exists());
        assert!(!dir2.exists());
    }
}
