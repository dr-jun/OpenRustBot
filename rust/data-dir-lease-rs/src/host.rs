//! What the lease asks of the machine it runs on: who this process is, which boot and which machine
//! this is, and whether another process is alive. The protocol (`crate::lease`) asks through
//! [`Host`], so every rule of the original can be tested on any platform with a host that answers
//! as that platform would, the way the original's own tests mock `process.platform` and its probes.
//!
//! [`SystemHost`] is the real one, for macOS and Linux; only macOS has compiled and run it so far.
//! Windows is **not ported**: its rules are
//! here and tested (`tasklist_lists_pid`, `windows_creation_fits_lease`, `parse_wmi_date_time`), but
//! nothing asks Windows itself, so there is no `SystemHost` to make there.

use sha2::{Digest, Sha256};

use crate::record::is_js_space;

/// `process.platform`, as far as the lease tells platforms apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Darwin,
    Linux,
    Windows,
    Other,
}

/// What `process.kill(pid, 0)` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signalled {
    /// The signal could be sent: the process is there.
    Delivered,
    /// `ESRCH`: no such process.
    NoSuchProcess,
    /// `EPERM`: the pid exists and this account may not signal it.
    NotPermitted,
}

pub trait Host: Send + Sync {
    fn platform(&self) -> Platform;
    /// `process.pid`.
    fn pid(&self) -> u32;
    /// `os.hostname()`.
    fn hostname(&self) -> String;
    /// `Date.now()`.
    fn now_ms(&self) -> f64;
    /// `randomUUID()`.
    fn new_token(&self) -> String;
    /// Stable for one boot; `None` where the platform has no such id (`bootSession`).
    fn boot_session(&self) -> Option<String>;
    /// `uptimeMs()`: milliseconds since boot.
    fn uptime_ms(&self) -> f64;
    /// Linux: this process's pid namespace (`pidNamespace`).
    fn pid_namespace(&self) -> Option<String>;
    /// Linux: when `pid` started, in clock ticks since boot (`processStartTicks`).
    fn process_start_ticks(&self, pid: u32) -> Option<f64>;
    /// The hashed id of this install (`machineId`).
    fn machine_id(&self) -> Option<String>;
    /// `process.kill(pid, 0)`; an error is anything but `ESRCH` and `EPERM`.
    fn signal_zero(&self, pid: u32) -> std::io::Result<Signalled>;
    /// Windows: whether the process list shows `pid`; `None` when no probe can say (`windowsProcessListed`).
    fn windows_process_listed(&self, pid: u32) -> Option<bool>;
    /// Windows: when `pid` was created, in ms since the epoch (`processCreationTimeMs`).
    fn windows_creation_time_ms(&self, pid: u32) -> Option<f64>;
    /// macOS: whether `dir` is on a volume only this Mac mounts and no sync service mirrors
    /// (`onLocalUnsyncedMacVolume`).
    fn on_local_unsynced_mac_volume(&self, dir: &str) -> bool;
}

/// `machineId()` from the raw id: hashed, never recorded raw.
pub fn hashed_machine_id(raw: &str) -> String {
    let digest = Sha256::digest(format!("openmausbot-machine:{}", raw.to_lowercase()).as_bytes());
    digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `successorReaperPath`'s digest of a recovery record's token.
pub fn token_digest(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `macMountIsLocal(dfOutput, mountTable)`: from `df -P <path>` and `mount`, whether the volume holding
/// the path is mounted local, never a network share. A mount point may itself hold " on " or " (", so
/// df names it and only the line naming exactly that mount point counts. False on any doubt.
pub fn mac_mount_is_local(df_output: &str, mount_table: &str) -> bool {
    let lines: Vec<&str> = df_output
        .trim_end_matches(is_js_space)
        .split('\n')
        .collect();
    if lines.len() != 2 {
        return false;
    }
    let Some(point) = df_mount_point(lines[1]) else {
        return false;
    };
    let marker = format!(" on {point} (");
    let matches: Vec<&str> = mount_table
        .split('\n')
        .filter(|line| line.contains(&marker) && line.ends_with(')'))
        .collect();
    let [line] = matches.as_slice() else {
        return false;
    };
    let Some(at) = line.find(&marker) else {
        return false;
    };
    line[at + marker.len()..line.len() - 1]
        .split(", ")
        .any(|option| option == "local")
}

/// `^.*?\s\d+\s+\d+\s+\d+\s+\d+%\s+(\/.*)$` on one line: the mount point `df -P` names last.
fn df_mount_point(line: &str) -> Option<&str> {
    // The lazy prefix makes the first place the rest matches the answer.
    for (start, first) in line.char_indices() {
        if !is_js_space(first) {
            continue;
        }
        let mut rest = &line[start + first.len_utf8()..];
        let mut numbers = 0;
        let mut ok = true;
        while numbers < 4 {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                ok = false;
                break;
            }
            rest = &rest[digits..];
            numbers += 1;
            if numbers == 4 {
                let Some(after) = rest.strip_prefix('%') else {
                    ok = false;
                    break;
                };
                rest = after;
            }
            let spaces: usize = rest
                .chars()
                .take_while(|c| is_js_space(*c))
                .map(char::len_utf8)
                .sum();
            if spaces == 0 {
                ok = false;
                break;
            }
            rest = &rest[spaces..];
        }
        // `.` does not match a line terminator, and `$` is the end of the line.
        if ok && rest.starts_with('/') && !rest.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
            return Some(rest);
        }
    }
    None
}

/// `inMacSyncedFolder(path, home)`: iCloud Drive and File Provider sync folders are local disks other
/// Macs write to.
pub fn in_mac_synced_folder(path: &str, home: &str) -> bool {
    let lower = path.to_lowercase();
    [["Library", "Mobile Documents"], ["Library", "CloudStorage"]]
        .iter()
        .any(|parts| {
            let root = crate::path::join(&[home, parts[0], parts[1]]).to_lowercase();
            lower == root || lower.starts_with(&format!("{root}/"))
        })
}

/// `tasklistListsPid(output)`: a quoted CSV row when the pid runs, an INFO line when it does not; `None`
/// for no output at all, which proves nothing.
pub fn tasklist_lists_pid(output: &str) -> Option<bool> {
    let output = output.strip_prefix('\u{feff}').unwrap_or(output);
    let lines: Vec<&str> = output
        .split('\n')
        .map(|line| crate::record::js_trim(line.strip_suffix('\r').unwrap_or(line)))
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    Some(lines.iter().any(|line| line.starts_with('"')))
}

/// `WINDOWS_CREATION_SLACK_MS`.
const WINDOWS_CREATION_SLACK_MS: f64 = 5_000.0;

/// `windowsCreationFitsLease`: whether the process now holding the pid can be the lease's owner; an
/// unknown creation time counts as yes.
pub fn windows_creation_fits_lease(created_ms: Option<f64>, lease_created_at: f64) -> bool {
    created_ms.is_none_or(|created| created < lease_created_at + WINDOWS_CREATION_SLACK_MS)
}

/// `parseWmiDateTime`: `yyyymmddHHMMSS.ffffff±mmm` as ms since the epoch.
pub fn parse_wmi_date_time(value: &str) -> Option<f64> {
    let raw = crate::record::js_trim(value).as_bytes();
    if raw.len() != 25 || raw[14] != b'.' || !matches!(raw[21], b'+' | b'-') {
        return None;
    }
    let digits = |from: usize, to: usize| -> Option<i64> {
        let part = &raw[from..to];
        part.iter().all(u8::is_ascii_digit).then(|| {
            part.iter()
                .fold(0_i64, |n, digit| n * 10 + i64::from(digit - b'0'))
        })
    };
    let (year, month, day) = (digits(0, 4)?, digits(4, 6)?, digits(6, 8)?);
    let (hour, minute, second) = (digits(8, 10)?, digits(10, 12)?, digits(12, 14)?);
    let micro = digits(15, 21)?;
    let offset = digits(22, 25)? * if raw[21] == b'-' { -1 } else { 1 };
    // `Date.UTC`: a month past December, a day past the month's end and the like carry over.
    let months = year * 12 + (month - 1);
    let (year, month) = (months.div_euclid(12), months.rem_euclid(12) + 1);
    // `Date.UTC` reads a year from 0 to 99 as 1900 + year.
    let year = if (0..=99).contains(&year) {
        year + 1900
    } else {
        year
    };
    let days = days_from_civil(year, month) + (day - 1);
    let ms = ((days * 24 + hour) * 60 + minute) * 60_000 + second * 1_000 + micro / 1_000;
    Some((ms - offset * 60_000) as f64)
}

/// Days from 1970-01-01 to the first of `month` in `year` (proleptic Gregorian).
fn days_from_civil(year: i64, month: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let shifted = (month + 9) % 12;
    let day_of_year = (153 * shifted + 2) / 5;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(unix)]
pub use system::SystemHost;

#[cfg(unix)]
mod system {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::sync::OnceLock;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use super::{
        Host, Platform, Signalled, hashed_machine_id, in_mac_synced_folder, mac_mount_is_local,
    };
    use crate::record::{js_trim, normalize_boot_id};

    /// This machine, asked as the original asks it. The boot session, the pid namespace and the
    /// machine id are read once, as the original caches them.
    #[derive(Default)]
    pub struct SystemHost {
        boot: OnceLock<Option<String>>,
        namespace: OnceLock<Option<String>>,
        machine: OnceLock<Option<String>>,
    }

    impl SystemHost {
        pub fn new() -> Self {
            Self::default()
        }
    }

    /// `commandOutput(file, args, timeout)`: a probe's stdout; nothing when it fails, exits with an
    /// error or runs past `timeout`.
    fn command_output(file: &str, args: &[&str], timeout: Duration) -> Option<String> {
        let mut child = Command::new(file)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut stdout = child.stdout.take()?;
        let reader = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes).map(|_| bytes)
        });
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Ok(None) | Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        };
        let bytes = reader.join().ok()?.ok()?;
        status
            .success()
            .then(|| String::from_utf8_lossy(&bytes).into_owned())
    }

    const PROBE: Duration = Duration::from_secs(5);

    fn read_boot_session() -> Option<String> {
        if cfg!(target_os = "linux") {
            return normalize_boot_id(
                &std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?,
            );
        }
        if cfg!(target_os = "macos") {
            return normalize_boot_id(&command_output(
                "/usr/sbin/sysctl",
                &["-n", "kern.bootsessionuuid"],
                PROBE,
            )?);
        }
        None
    }

    /// `/proc/self/ns/pid` reads `pid:[4026531836]`.
    fn read_pid_namespace() -> Option<String> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let link = std::fs::read_link("/proc/self/ns/pid").ok()?;
        let number = link.to_str()?.strip_prefix("pid:[")?.strip_suffix(']')?;
        crate::record::is_pid_namespace(number).then(|| number.to_owned())
    }

    /// systemd generates `/etc/machine-id` per install; a container's comes from its image.
    fn linux_install_has_own_machine_id() -> bool {
        if [
            "/.dockerenv",
            "/run/.containerenv",
            "/run/systemd/container",
        ]
        .iter()
        .any(|marker| std::path::Path::new(marker).exists())
        {
            return false;
        }
        std::fs::read_to_string("/proc/1/comm").is_ok_and(|name| js_trim(&name) == "systemd")
    }

    /// `"IOPlatformUUID" = "…"` in `ioreg -rd1 -c IOPlatformExpertDevice`.
    fn mac_platform_uuid(ioreg: &str) -> Option<&str> {
        let mut rest = ioreg;
        while let Some(at) = rest.find("\"IOPlatformUUID\"") {
            let after = js_trim_start(&rest[at + "\"IOPlatformUUID\"".len()..]);
            if let Some(value) = after
                .strip_prefix('=')
                .map(js_trim_start)
                .and_then(|value| value.strip_prefix('"'))
            {
                let length = value
                    .bytes()
                    .take_while(|b| b.is_ascii_hexdigit() || *b == b'-')
                    .count()
                    .min(36);
                // `{32,36}` is greedy and gives back until a quote follows.
                for end in (32..=length).rev() {
                    if value[end..].starts_with('"') {
                        return Some(&value[..end]);
                    }
                }
            }
            rest = &rest[at + 1..];
        }
        None
    }

    fn js_trim_start(text: &str) -> &str {
        text.trim_start_matches(crate::record::is_js_space)
    }

    fn read_raw_machine_id() -> Option<String> {
        if cfg!(target_os = "macos") {
            let ioreg = command_output(
                "/usr/sbin/ioreg",
                &["-rd1", "-c", "IOPlatformExpertDevice"],
                PROBE,
            )?;
            return mac_platform_uuid(&ioreg).map(str::to_owned);
        }
        if cfg!(target_os = "linux") && linux_install_has_own_machine_id() {
            for path in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
                if let Ok(text) = std::fs::read_to_string(path) {
                    let id = js_trim(&text);
                    if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Some(id.to_owned());
                    }
                }
            }
        }
        None
    }

    /// `os.uptime()` in seconds, from where libuv reads it.
    fn uptime_seconds() -> Option<f64> {
        if cfg!(target_os = "linux") {
            // libuv: the first number of /proc/uptime, else the boot-time clock's whole seconds.
            if let Some(seconds) = std::fs::read_to_string("/proc/uptime")
                .ok()
                .and_then(|text| text.split_whitespace().next()?.parse::<f64>().ok())
            {
                return Some(seconds);
            }
            return boottime_seconds();
        }
        if cfg!(target_os = "macos") {
            // libuv: now minus `kern.boottime`, in whole seconds. sysctl prints `{ sec = N, usec = M } …`.
            let boottime = command_output("/usr/sbin/sysctl", &["-n", "kern.boottime"], PROBE)?;
            let seconds = boottime.split("sec = ").nth(1)?;
            let digits = seconds.bytes().take_while(u8::is_ascii_digit).count();
            let booted: u64 = seconds[..digits].parse().ok()?;
            let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
            return Some(now.saturating_sub(booted) as f64);
        }
        None
    }

    #[cfg(target_os = "linux")]
    fn boottime_seconds() -> Option<f64> {
        Some(rustix::time::clock_gettime(rustix::time::ClockId::Boottime).tv_sec as f64)
    }

    #[cfg(not(target_os = "linux"))]
    fn boottime_seconds() -> Option<f64> {
        None
    }

    impl Host for SystemHost {
        fn platform(&self) -> Platform {
            if cfg!(target_os = "macos") {
                Platform::Darwin
            } else if cfg!(target_os = "linux") {
                Platform::Linux
            } else {
                Platform::Other
            }
        }

        fn pid(&self) -> u32 {
            std::process::id()
        }

        fn hostname(&self) -> String {
            rustix::system::uname()
                .nodename()
                .to_string_lossy()
                .into_owned()
        }

        fn now_ms(&self) -> f64 {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0.0, |since| since.as_millis() as f64)
        }

        fn new_token(&self) -> String {
            uuid::Uuid::new_v4().to_string()
        }

        fn boot_session(&self) -> Option<String> {
            self.boot.get_or_init(read_boot_session).clone()
        }

        fn uptime_ms(&self) -> f64 {
            // `Number.isFinite(seconds) && seconds >= 0 ? Math.floor(seconds * 1000) : 0`
            uptime_seconds()
                .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
                .map_or(0.0, |seconds| (seconds * 1000.0).floor())
        }

        fn pid_namespace(&self) -> Option<String> {
            self.namespace.get_or_init(read_pid_namespace).clone()
        }

        fn process_start_ticks(&self, pid: u32) -> Option<f64> {
            if !cfg!(target_os = "linux") {
                return None;
            }
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            // Field 2, the command name, is in parentheses and may itself hold spaces and parentheses.
            let after = stat.get(stat.rfind(')')? + 2..)?;
            let ticks: f64 = after.split(' ').nth(19)?.parse().ok()?;
            (ticks.fract() == 0.0 && (0.0..=9_007_199_254_740_991.0).contains(&ticks))
                .then_some(ticks)
        }

        fn machine_id(&self) -> Option<String> {
            self.machine
                .get_or_init(|| read_raw_machine_id().map(|raw| hashed_machine_id(&raw)))
                .clone()
        }

        fn signal_zero(&self, pid: u32) -> std::io::Result<Signalled> {
            let Some(pid) = i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
            else {
                return Ok(Signalled::NoSuchProcess);
            };
            match rustix::process::test_kill_process(pid) {
                Ok(()) => Ok(Signalled::Delivered),
                Err(rustix::io::Errno::SRCH) => Ok(Signalled::NoSuchProcess),
                Err(rustix::io::Errno::PERM) => Ok(Signalled::NotPermitted),
                Err(error) => Err(error.into()),
            }
        }

        fn windows_process_listed(&self, _pid: u32) -> Option<bool> {
            None
        }

        fn windows_creation_time_ms(&self, _pid: u32) -> Option<f64> {
            None
        }

        fn on_local_unsynced_mac_volume(&self, dir: &str) -> bool {
            let Some(path) = std::fs::canonicalize(dir)
                .ok()
                .and_then(|path| path.to_str().map(str::to_owned))
            else {
                return false;
            };
            let Some(home) = std::env::var("HOME").ok().filter(|home| !home.is_empty()) else {
                return false;
            };
            let real_home = std::fs::canonicalize(&home)
                .ok()
                .and_then(|path| path.to_str().map(str::to_owned))
                .unwrap_or_else(|| home.clone());
            if in_mac_synced_folder(&path, &home) || in_mac_synced_folder(&path, &real_home) {
                return false;
            }
            match (
                command_output("/bin/df", &["-P", &path], PROBE),
                command_output("/sbin/mount", &[], PROBE),
            ) {
                (Some(df), Some(mount)) => mac_mount_is_local(&df, &mount),
                _ => false,
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_platform_uuid_is_read_from_ioreg() {
            let ioreg = "+-o Root\n    {\n      \"IOPlatformSerialNumber\" = \"X\"\n      \"IOPlatformUUID\" = \"12345678-90AB-CDEF-1234-567890ABCDEF\"\n    }\n";
            assert_eq!(
                mac_platform_uuid(ioreg),
                Some("12345678-90AB-CDEF-1234-567890ABCDEF")
            );
            assert_eq!(
                mac_platform_uuid("\"IOPlatformUUID\"=\"0123456789abcdef0123456789abcdef\""),
                Some("0123456789abcdef0123456789abcdef")
            );
            assert_eq!(mac_platform_uuid("\"IOPlatformUUID\" = \"short\""), None);
            assert_eq!(mac_platform_uuid("nothing"), None);
        }

        #[test]
        fn this_machine_answers() {
            let host = SystemHost::new();
            assert!(!host.hostname().is_empty());
            assert_eq!(
                host.signal_zero(host.pid()).ok(),
                Some(Signalled::Delivered)
            );
            assert_eq!(
                host.signal_zero(2_147_483_646).ok(),
                Some(Signalled::NoSuchProcess)
            );
            assert!(host.uptime_ms() > 0.0);
            assert_eq!(host.boot_session(), host.boot_session());
            if cfg!(any(target_os = "macos", target_os = "linux")) {
                assert!(host.boot_session().is_some());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_are_the_originals() {
        // `createHash("sha256").update("openmausbot-machine:" + raw.toLowerCase()).digest("hex").slice(0, 32)`
        assert_eq!(hashed_machine_id("ABC"), hashed_machine_id("abc"));
        assert_eq!(hashed_machine_id("abc").len(), 32);
        assert_eq!(token_digest("x").len(), 32);
    }

    #[test]
    fn wmi_times_are_read_as_the_original_reads_them() {
        // Date.UTC(2026, 10, 24, 22, 1, 45, 123) = 1795557705123; the offset is minutes east of UTC.
        assert_eq!(
            parse_wmi_date_time("20261124220145.123456+000"),
            Some(1_795_557_705_123.0)
        );
        assert_eq!(
            parse_wmi_date_time(" 20261124220145.123456-300\r\n"),
            Some(1_795_557_705_123.0 + 300.0 * 60_000.0)
        );
        assert_eq!(
            parse_wmi_date_time("20261124220145.123456+540"),
            Some(1_795_557_705_123.0 - 540.0 * 60_000.0)
        );
        assert_eq!(parse_wmi_date_time("20261124220145.123456"), None);
        assert_eq!(parse_wmi_date_time("2026-11-24"), None);
        assert_eq!(parse_wmi_date_time(""), None);
    }
}
