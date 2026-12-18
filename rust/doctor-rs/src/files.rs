//! What the checks share about files (`server/doctor/files.ts`): the temp file an interrupted atomic
//! write leaves (`server/atomic.ts`), whether a registry file holds a list, and the few rules of
//! JavaScript's dates and paths the doctor's words and folder names depend on.

use std::time::UNIX_EPOCH;

use data_dir_lease_rs::path::join;
use serde_json::Value;

use crate::types::Context;

/// A temp file whose writer is no longer running.
#[derive(Debug, Clone, PartialEq)]
pub struct LeftoverTemp {
    pub name: String,
    pub path: String,
    /// The file the save was for.
    pub of: String,
    pub pid: u32,
    pub mtime_ms: f64,
}

fn is_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
}

/// `ATOMIC_TEMP`: `<file>.<pid>.<uuid>.tmp`, exactly; nothing else is ever taken for one.
pub fn atomic_temp(name: &str) -> Option<(&str, u32)> {
    let rest = name.strip_suffix(".tmp")?;
    let (rest, uuid) = rest.rsplit_once('.')?;
    if !is_uuid(uuid) {
        return None;
    }
    let (of, pid) = rest.rsplit_once('.')?;
    let digits = pid.as_bytes();
    if of.is_empty()
        || !(1..=10).contains(&digits.len())
        || digits[0] == b'0'
        || !digits.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    // `.` does not match a line terminator, so the name before the pid has none.
    if of.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
        return None;
    }
    // A pid of ten digits may be beyond any process: it is then nobody's, and never alive.
    Some((
        of,
        pid.parse::<u64>()
            .ok()
            .and_then(|pid| u32::try_from(pid).ok())
            .unwrap_or(u32::MAX),
    ))
}

/// `stat.mtimeMs`.
pub fn mtime_ms(metadata: &std::fs::Metadata) -> f64 {
    metadata
        .modified()
        .ok()
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .map_or(0.0, |since| since.as_nanos() as f64 / 1e6)
}

/// `leftoverTemps(ctx, dir)`: the temp files in `dir` (not below it) whose writer is no longer running:
/// never a live process's, and this process's pid only for a file older than this process.
pub fn leftover_temps(ctx: &Context<'_>, dir: &str) -> Vec<LeftoverTemp> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    // `readdirSync` gives the directory's order; sorted, so what is reported does not depend on it.
    names.sort();
    let mut found = Vec::new();
    for name in names {
        let Some((of, pid)) = atomic_temp(&name) else {
            continue;
        };
        if pid != ctx.pid && (ctx.pid_alive)(pid) {
            continue;
        }
        let path = join(&[dir, &name]);
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        let mtime = mtime_ms(&metadata);
        if !metadata.is_file() || (pid == ctx.pid && mtime >= ctx.started_at) {
            continue;
        }
        found.push(LeftoverTemp {
            of: of.to_owned(),
            name,
            path,
            pid,
            mtime_ms: mtime,
        });
    }
    found
}

/// `RegistryState`: "missing"; "ok" when the file parses as a JSON list; "damaged" when it was read and
/// is not one; "unreadable" when it could not be read at all, which says nothing about the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryState {
    Missing,
    Ok,
    Damaged,
    /// The error's code only: a message would carry the full path.
    Unreadable(String),
}

/// Node's code for an I/O error, as far as a read meets them.
pub fn error_code(error: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::NotFound => "ENOENT",
        ErrorKind::PermissionDenied => "EACCES",
        ErrorKind::IsADirectory => "EISDIR",
        ErrorKind::NotADirectory => "ENOTDIR",
        ErrorKind::InvalidData => "EINVAL",
        _ => "read error",
    }
    .to_owned()
}

/// `readFileSync(path, "utf8")`: bytes that are not UTF-8 read as U+FFFD.
pub fn read_text(path: &str) -> std::io::Result<String> {
    Ok(String::from_utf8_lossy(&std::fs::read(path)?).into_owned())
}

pub fn registry_state(path: &str) -> RegistryState {
    match read_text(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => RegistryState::Missing,
        Err(error) => RegistryState::Unreadable(error_code(&error)),
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Array(_)) => RegistryState::Ok,
            _ => RegistryState::Damaged,
        },
    }
}

/// `pidAlive(pid)`: `EPERM` counts as running.
#[cfg(unix)]
pub fn pid_alive(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return false;
    };
    match rustix::process::test_kill_process(pid) {
        Ok(()) => true,
        Err(error) => error == rustix::io::Errno::PERM,
    }
}

/// Without a way to ask, no pid is taken for alive, as `process.kill` throwing anything but `EPERM` is.
#[cfg(not(unix))]
pub fn pid_alive(_pid: u32) -> bool {
    false
}

/// Days from 1970-01-01 to a civil date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let shifted = (month + 9) % 12;
    let day_of_year = (153 * shifted + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// `new Date(ms).toISOString()`.
pub fn iso(ms: f64) -> String {
    let ms = ms.floor() as i64;
    let days = ms.div_euclid(86_400_000);
    let of_day = ms.rem_euclid(86_400_000);
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_shifted = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_shifted + 2) / 5 + 1;
    let month = if month_shifted < 10 {
        month_shifted + 3
    } else {
        month_shifted - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        of_day / 3_600_000,
        of_day / 60_000 % 60,
        of_day / 1_000 % 60,
        of_day % 1_000
    )
}

/// `Date.parse("<date>T<hh>:<mm>:<ss>Z")` for a backup run's folder name (`2026-11-17T09-30-00Z…`).
pub fn run_time(run: &str) -> Option<f64> {
    let bytes = run.as_bytes();
    let number = |from: usize, to: usize| -> Option<i64> {
        let part = bytes.get(from..to)?;
        part.iter().all(u8::is_ascii_digit).then(|| {
            part.iter()
                .fold(0, |n, digit| n * 10 + i64::from(digit - b'0'))
        })
    };
    let separators = [
        (4, b'-'),
        (7, b'-'),
        (10, b'T'),
        (13, b'-'),
        (16, b'-'),
        (19, b'Z'),
    ];
    if separators
        .iter()
        .any(|(at, byte)| bytes.get(*at) != Some(byte))
    {
        return None;
    }
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    // `Date.parse` refuses a date or time out of range (it reads an ISO string strictly).
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => return None,
    };
    if day < 1
        || day > days_in_month
        || hour > 24
        || minute > 59
        || second > 59
        || (hour == 24 && (minute, second) != (0, 0))
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some((((days * 24 + hour) * 60 + minute) * 60 + second) as f64 * 1000.0)
}

/// `path.posix.relative(from, to)` for two paths, resolved against the working directory when they are
/// not absolute.
pub fn relative(from: &str, to: &str) -> String {
    let resolve = |path: &str| -> Vec<String> {
        let absolute = if path.starts_with('/') {
            path.to_owned()
        } else {
            let cwd = std::env::current_dir()
                .ok()
                .and_then(|cwd| cwd.to_str().map(str::to_owned))
                .unwrap_or_else(|| "/".to_owned());
            format!("{cwd}/{path}")
        };
        data_dir_lease_rs::path::normalize(&absolute)
            .split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let (from, to) = (resolve(from), resolve(to));
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = vec!["..".to_owned(); from.len() - shared];
    parts.extend(to[shared..].iter().cloned());
    parts.join("/")
}

/// `text.slice(0, units)` in UTF-16 code units.
pub fn slice_units(text: &str, units: usize) -> String {
    let all: Vec<u16> = text.encode_utf16().collect();
    String::from_utf16_lossy(&all[..units.min(all.len())])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_atomic_writes_temp_file_is_one() {
        let uuid = "3978709f-9e07-42d7-b448-2a9a8d4376a7";
        assert_eq!(
            atomic_temp(&format!("bots.json.4711.{uuid}.tmp")),
            Some(("bots.json", 4711))
        );
        assert_eq!(
            atomic_temp(&format!("a.b.c.1.{uuid}.tmp")),
            Some(("a.b.c", 1))
        );
        for not_one in [
            format!("bots.json.4711.{uuid}.tmp.bak"),
            format!("bots.json.0711.{uuid}.tmp"),
            format!("bots.json.0.{uuid}.tmp"),
            format!("bots.json.12345678901.{uuid}.tmp"),
            format!("bots.json.4711.{}.tmp", uuid.to_uppercase()),
            format!(".4711.{uuid}.tmp"),
            format!("4711.{uuid}.tmp"),
            "bots.json.tmp".to_owned(),
            "bots.json".to_owned(),
        ] {
            assert_eq!(atomic_temp(&not_one), None, "{not_one}");
        }
    }

    #[test]
    fn dates_and_paths_are_javascripts() {
        assert_eq!(iso(1_795_575_734_790.0), "2026-11-25T03:02:14.790Z");
        assert_eq!(iso(0.0), "1970-01-01T00:00:00.000Z");
        assert_eq!(run_time("2026-11-25T03-02-14Z"), Some(1_795_575_734_000.0));
        assert_eq!(
            run_time("2026-11-25T03-02-14Z-2"),
            Some(1_795_575_734_000.0)
        );
        assert_eq!(run_time("2000-02-29T00-00-00Z"), Some(951_782_400_000.0));
        for not_a_run in [
            "2026-11-25",
            "2026-13-01T00-00-00Z",
            "2026-02-30T00-00-00Z",
            "2026-11-25T25-00-00Z",
            "manifest.json",
        ] {
            assert_eq!(run_time(not_a_run), None, "{not_a_run}");
        }
        assert_eq!(relative("/data", "/data/bots.json"), "bots.json");
        assert_eq!(
            relative("/data", "/data/engine-runs/abc"),
            "engine-runs/abc"
        );
        assert_eq!(relative("/data", "/data"), "");
        assert_eq!(relative("/data/x", "/data/y/z"), "../y/z");
        assert_eq!(relative("/data/", "/other/file"), "../other/file");
        assert_eq!(slice_units("a🚇b", 2), "a\u{fffd}");
        assert_eq!(slice_units("abc", 9), "abc");
    }
}
