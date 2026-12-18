//! `execFileInGroup` of `server/group-exec.ts` for the one program checkpoints run, and `gitFailure`:
//! git in a process group of its own, so a timeout or a stop also ends what git started (pack and gc
//! helpers), SIGTERM first and SIGKILL to what is left after two seconds.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::js;
use crate::stop::{self, StopSignal};

/// The environment of one git call.
pub type GitEnv = BTreeMap<OsString, OsString>;

/// `KILL_GRACE_MS`.
const KILL_GRACE: Duration = Duration::from_millis(2_000);

/// `maxBuffer` of `startGit`, in UTF-16 units of output as the original counts them.
pub const MAX_BUFFER: usize = 16 * 1024 * 1024;

/// What a failed git call rejects with: a `GitTimeoutError` (`timeout`), or any other `Error`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub timeout: bool,
    pub message: String,
}

impl Failure {
    pub(crate) fn error(message: impl Into<String>) -> Self {
        Self {
            timeout: false,
            message: message.into(),
        }
    }

    /// `signal.throwIfAborted()`'s rejection.
    pub(crate) fn aborted() -> Self {
        Self::error(stop::ABORTED)
    }
}

/// What `execFileInGroup` hands its callback when the run failed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecError {
    /// `err.killed`: the run was stopped by the timeout, the signal or the output limit.
    pub killed: bool,
    /// `err.name`.
    pub name: String,
    /// `err.message`.
    pub message: String,
}

/// `gitFailure(command, err, stderr, signal)`: a stopped child that no signal cancelled is a timeout.
pub fn git_failure(
    command: &str,
    err: &ExecError,
    stderr: &str,
    signal_aborted: bool,
    timeout: Duration,
) -> Failure {
    if err.killed && err.name != "AbortError" && !signal_aborted {
        return Failure {
            timeout: true,
            message: format!(
                "git {command} timed out after {} s",
                timeout.as_millis() as f64 / 1000.0
            ),
        };
    }
    let text = if stderr.is_empty() {
        &err.message
    } else {
        stderr
    };
    Failure::error(format!(
        "git {command}: {}",
        js::prefix_utf16(js::trim(text), 400)
    ))
}

/// The UTF-16 units `chunk` adds to a decoded string: one per character and two past the BMP.
fn utf16_units(chunk: &[u8]) -> usize {
    chunk
        .iter()
        .map(|byte| match byte {
            0x80..=0xbf => 0,
            0xf0..=0xff => 2,
            _ => 1,
        })
        .sum()
}

#[cfg(unix)]
fn signal_group(pid: u32, kill: bool) -> bool {
    use rustix::process::{Pid, Signal, kill_process_group};
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return false;
    };
    kill_process_group(pid, if kill { Signal::KILL } else { Signal::TERM }).is_ok()
}

#[cfg(unix)]
fn signal_child(pid: u32) {
    use rustix::process::{Pid, Signal, kill_process};
    if let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) {
        let _ = kill_process(pid, Signal::TERM);
    }
}

/// `stopGroup(child)` for a child not yet seen to exit.
fn stop_group(pid: Option<u32>) {
    let Some(pid) = pid else { return };
    if !signal_group(pid, false) {
        signal_child(pid);
        return;
    }
    tokio::spawn(async move {
        tokio::time::sleep(KILL_GRACE).await;
        signal_group(pid, true);
    });
}

/// The text Node gives a spawn error: `spawn git ENOENT`.
fn spawn_error(err: &std::io::Error) -> String {
    match crate::fs::errno_name(err) {
        Some(code) => format!("spawn git {code}"),
        None => format!("spawn git: {err}"),
    }
}

/// `startGit(args, cwd, env, signal, input)` without the slot: runs `git` and resolves to its
/// standard output, decoded as UTF-8.
pub(crate) async fn start_git(
    args: &[String],
    cwd: &str,
    env: &GitEnv,
    signal: Option<&StopSignal>,
    input: Option<&str>,
    timeout: Duration,
) -> Result<String, Failure> {
    if stop::aborted(signal) {
        return Err(Failure::aborted());
    }
    let command = args.first().map_or("", String::as_str);
    let fail = |err: ExecError, stderr: &str| {
        git_failure(command, &err, stderr, stop::aborted(signal), timeout)
    };
    let mut git = Command::new("git");
    git.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(false);
    let mut child = match git.spawn() {
        Ok(child) => child,
        Err(err) => {
            let error = ExecError {
                killed: false,
                name: "Error".to_owned(),
                message: spawn_error(&err),
            };
            return Err(fail(error, ""));
        }
    };
    let pid = child.id();
    // Without input the pipe stays open until git ends, as the original leaves it.
    let mut stdin = child.stdin.take();
    if let (Some(input), Some(pipe)) = (input, stdin.as_mut()) {
        // A git that exits before reading its input is not an error of its own.
        let _ = pipe.write_all(input.as_bytes()).await;
        let _ = pipe.shutdown().await;
        stdin = None;
    }
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let (mut out_buf, mut err_buf) = (vec![0u8; 64 * 1024], vec![0u8; 16 * 1024]);
    let mut units = 0usize;
    let mut status = None;
    let (mut stopped, mut overflow, mut timed) = (false, false, false);
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    while stdout.is_some() || stderr.is_some() || status.is_none() {
        let mut stop_now = false;
        tokio::select! {
            read = async { stdout.as_mut().expect("stdout").read(&mut out_buf).await }, if stdout.is_some() => {
                match read {
                    Ok(count) if count > 0 => {
                        out.extend_from_slice(&out_buf[..count]);
                        units += utf16_units(&out_buf[..count]);
                    }
                    _ => stdout = None,
                }
            }
            read = async { stderr.as_mut().expect("stderr").read(&mut err_buf).await }, if stderr.is_some() => {
                match read {
                    Ok(count) if count > 0 => {
                        err.extend_from_slice(&err_buf[..count]);
                        units += utf16_units(&err_buf[..count]);
                    }
                    _ => stderr = None,
                }
            }
            ended = child.wait(), if status.is_none() => {
                status = Some(ended);
            }
            () = &mut deadline, if !timed => {
                timed = true;
                stop_now = true;
            }
            () = stop::wait(signal), if !stopped => {
                stop_now = true;
            }
        }
        if !overflow && units > MAX_BUFFER {
            overflow = true;
            stop_now = true;
        }
        if stop_now && !stopped {
            stopped = true;
            if status.is_none() {
                stop_group(pid);
            }
        }
    }
    drop(stdin);
    let stdout_text = String::from_utf8_lossy(&out).into_owned();
    let stderr_text = String::from_utf8_lossy(&err).into_owned();
    if overflow {
        let error = ExecError {
            killed: stopped,
            name: "RangeError".to_owned(),
            message: format!("git wrote more than {MAX_BUFFER} bytes"),
        };
        return Err(fail(error, &stderr_text));
    }
    match status {
        Some(Ok(status)) if status.success() => Ok(stdout_text),
        Some(Ok(_)) => {
            let error = ExecError {
                killed: stopped,
                name: "Error".to_owned(),
                message: format!("Command failed: git {}\n{stderr_text}", args.join(" ")),
            };
            Err(fail(error, &stderr_text))
        }
        Some(Err(wait)) => {
            let error = ExecError {
                killed: stopped,
                name: "Error".to_owned(),
                message: wait.to_string(),
            };
            Err(fail(error, &stderr_text))
        }
        None => unreachable!("the loop ends only once git has ended"),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    use super::*;

    #[test]
    fn counts_utf16_units_of_utf8() {
        for text in ["", "abc", "é", "한글", "😀", "a😀b\u{ff46}"] {
            assert_eq!(utf16_units(text.as_bytes()), js::utf16_len(text), "{text}");
        }
    }

    /// A folder with a stand-in `git` (a shell script), and the environment that finds it first.
    fn stand_in(script: &str) -> (tempfile::TempDir, GitEnv) {
        let folder = tempfile::tempdir().expect("temp folder");
        let git = folder.path().join("git");
        std::fs::write(&git, format!("#!/bin/sh\n{script}\n")).expect("script");
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).expect("mode");
        let mut env = GitEnv::new();
        env.insert(
            "PATH".into(),
            format!("{}:/usr/bin:/bin", folder.path().display()).into(),
        );
        env.insert("GIT_DIR".into(), "/shadow/.git".into());
        (folder, env)
    }

    async fn run(
        script: &str,
        args: &[&str],
        signal: Option<&StopSignal>,
        input: Option<&str>,
        timeout: Duration,
    ) -> Result<String, Failure> {
        let (folder, env) = stand_in(script);
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let cwd = folder.path().to_string_lossy().into_owned();
        start_git(&args, &cwd, &env, signal, input, timeout).await
    }

    const LONG: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn git_gets_only_the_environment_it_is_given_and_its_input() {
        let out = run(
            "env | grep '^GIT_' ; echo \"$1 $2\" ; cat",
            &["update-ref", "--stdin"],
            None,
            Some("line\n"),
            LONG,
        )
        .await;
        assert_eq!(
            out.as_deref(),
            Ok("GIT_DIR=/shadow/.git\nupdate-ref --stdin\nline\n")
        );
    }

    #[tokio::test]
    async fn a_failure_carries_what_git_wrote() {
        let failed = run(
            "echo '  fatal: no  ' >&2 ; exit 3",
            &["log", "-2"],
            None,
            None,
            LONG,
        )
        .await;
        assert_eq!(failed, Err(Failure::error("git log: fatal: no")));
        let silent = run("exit 1", &["log", "-2", "HEAD"], None, None, LONG).await;
        assert_eq!(
            silent,
            Err(Failure::error("git log: Command failed: git log -2 HEAD"))
        );
    }

    #[tokio::test]
    async fn a_timeout_ends_git_and_what_it_started() {
        let started = Instant::now();
        // The sleep holds git's output open: the run ends only once the whole group is gone.
        let failed = run(
            "sleep 30 & wait",
            &["add", "-A"],
            None,
            None,
            Duration::from_millis(300),
        )
        .await;
        assert_eq!(
            failed,
            Err(Failure {
                timeout: true,
                message: "git add timed out after 0.3 s".to_owned()
            })
        );
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn a_stop_ends_git_and_is_not_a_timeout() {
        let (folder, env) = stand_in("echo partial >&2 ; touch started ; sleep 30 & wait");
        let cwd = folder.path().to_string_lossy().into_owned();
        let signal = StopSignal::new();
        let (later, mark) = (signal.clone(), folder.path().join("started"));
        tokio::spawn(async move {
            // Once the stand-in has written its line, however long the machine takes to start it.
            while !mark.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            later.abort();
        });
        let failed = start_git(&["gc".to_owned()], &cwd, &env, Some(&signal), None, LONG).await;
        assert_eq!(failed, Err(Failure::error("git gc: partial")));
        let before = run("echo never", &["gc"], Some(&signal), None, LONG).await;
        assert_eq!(before, Err(Failure::aborted()));
    }

    #[tokio::test]
    async fn too_much_output_is_told_as_the_original_tells_it() {
        // 17 Mi characters: past maxBuffer, which the original reports as a timeout.
        let failed = run(
            "head -c 17825792 /dev/zero | tr '\\0' x ; sleep 30",
            &["ls-files"],
            None,
            None,
            LONG,
        )
        .await;
        assert_eq!(failed.map_err(|failure| failure.timeout), Err(true));
    }

    #[tokio::test]
    async fn a_missing_git_is_a_failure() {
        let folder = tempfile::tempdir().expect("temp folder");
        let mut env = GitEnv::new();
        env.insert("PATH".into(), folder.path().as_os_str().to_owned());
        let cwd = folder.path().to_string_lossy().into_owned();
        let failed = start_git(&["init".to_owned()], &cwd, &env, None, None, LONG).await;
        assert_eq!(failed, Err(Failure::error("git init: spawn git ENOENT")));
    }
}
