//! The doctor's parts (`server/doctor/types.ts`): a check looks at one thing in a server's data folder
//! and says ok or what is wrong; a check whose problem has a repair that cannot lose data also has a
//! fix, which the runner calls only after the data is this process's (it holds the folder's lease)
//! and after the backup has taken a copy of what the repair changes.

use data_dir_lease_rs::Description;
use serde_json::{Map, Value, json};

use crate::backup::DoctorBackup;

/// `"start"`: the server's own run as it starts, holding the lease; `"command"`: `doctor --data`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Start,
    Command,
}

/// `DoctorContext`.
pub struct Context<'a> {
    pub data_dir: &'a str,
    /// The version running the checks.
    pub version: &'a str,
    pub mode: Mode,
    /// `Date.now()`.
    pub now: &'a dyn Fn() -> f64,
    /// When this process started (ms): a temp file with its pid from before then is a predecessor's.
    pub started_at: f64,
    /// `process.pid`.
    pub pid: u32,
    /// Whether a process with this pid runs on this machine (`EPERM` counts as running).
    pub pid_alive: &'a dyn Fn(u32) -> bool,
    /// Who holds the data folder's lease (`describeDataDirLease`).
    pub describe_lease: &'a dyn Fn(&str) -> Description,
    /// This server's own engine-run tag (`engineRunTag()`), which the engine-run check never touches.
    pub own_engine_run: Option<&'a str>,
    /// Set in the looks the runner takes again, right before and after a fix: what the first look found.
    pub earlier: Option<&'a Finding>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Problem,
}

/// SQLite's own answer about `messages.db`, from the first look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Sound,
    Damaged(String),
    /// Not looked at because the file could not be opened or read, which says nothing about the file.
    Unchecked(String),
}

/// A registry file that does not read as a whole list, and the whole copy an interrupted save left.
#[derive(Debug, Clone, PartialEq)]
pub struct Damage {
    pub file: String,
    pub path: String,
    pub copy: Option<crate::files::LeftoverTemp>,
}

/// A private file others can read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loose {
    pub name: String,
    pub path: String,
    pub mode: u32,
}

/// What a fix needs, from the same look (`Finding.detail`).
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Detail {
    #[default]
    None,
    Lease(Description),
    /// Folders to make.
    Missing(Vec<String>),
    Damaged(Vec<Damage>),
    /// Files or folders to move into the backup.
    Paths(Vec<String>),
    /// `messages.db`: the file to checkpoint, and SQLite's verdict (`None`: too large to read at start).
    Db {
        file: Option<String>,
        verdict: Option<Verdict>,
    },
    Loose(Vec<Loose>),
}

/// `Finding`.
#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    pub status: Status,
    /// One plain sentence: what was found. Never a secret, never a file's contents.
    pub summary: String,
    /// The fix can repair this, or the part of it that is safe to, without losing anything.
    pub fixable: bool,
    /// Not repairable, but the fix still runs to keep a copy of what is damaged.
    pub keep_copy: bool,
    /// A problem that makes starting unsafe; no fix of any check runs while one is found.
    pub blocking: bool,
    /// What a person does about a problem the doctor does not fix.
    pub instruction: Option<String>,
    pub detail: Detail,
    /// The check itself failed (`look` caught what it threw).
    pub failed: bool,
}

impl Finding {
    pub fn ok(summary: impl Into<String>) -> Self {
        Self {
            status: Status::Ok,
            summary: summary.into(),
            fixable: false,
            keep_copy: false,
            blocking: false,
            instruction: None,
            detail: Detail::None,
            failed: false,
        }
    }

    pub fn problem(summary: impl Into<String>) -> Self {
        Self {
            status: Status::Problem,
            ..Self::ok(summary)
        }
    }

    pub fn fixable(mut self, fixable: bool) -> Self {
        self.fixable = fixable;
        self
    }

    pub fn blocking(mut self) -> Self {
        self.blocking = true;
        self
    }

    pub fn instruction(mut self, instruction: impl Into<String>) -> Self {
        self.instruction = Some(instruction.into());
        self
    }

    pub fn detail(mut self, detail: Detail) -> Self {
        self.detail = detail;
        self
    }
}

/// `DoctorCheck`.
pub trait Check {
    fn id(&self) -> &'static str;
    fn title(&self) -> &'static str;
    /// What it reads, in a few words.
    fn looks_at(&self) -> String;
    /// `Err`: the check itself failed, with what it would have thrown.
    fn check(&self, ctx: &Context<'_>) -> Result<Finding, String>;
    fn has_fix(&self) -> bool {
        false
    }
    /// Repairs the problem `finding` describes; copies what it changes into `backup` first. Returns
    /// what it did.
    fn fix(
        &self,
        _ctx: &Context<'_>,
        _finding: &Finding,
        _backup: &mut DoctorBackup,
    ) -> Result<String, String> {
        Err("this check has no fix".to_owned())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultStatus {
    Ok,
    Problem,
    Fixed,
    Failed,
}

impl ResultStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Problem => "problem",
            Self::Fixed => "fixed",
            Self::Failed => "failed",
        }
    }
}

/// `CheckResult`.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckResult {
    pub id: &'static str,
    pub title: &'static str,
    pub looks_at: String,
    pub status: ResultStatus,
    pub summary: String,
    pub fixable: bool,
    pub blocking: bool,
    pub instruction: Option<String>,
    /// What the fix did, when it ran.
    pub fixed: Option<String>,
    /// The fix repaired something (a copy kept of what it could not repair is not a repair).
    pub repaired: Option<bool>,
}

impl CheckResult {
    /// The object the original builds, key for key.
    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("id".into(), json!(self.id));
        out.insert("title".into(), json!(self.title));
        out.insert("looksAt".into(), json!(self.looks_at));
        out.insert("status".into(), json!(self.status.as_str()));
        out.insert("summary".into(), json!(self.summary));
        out.insert("fixable".into(), json!(self.fixable));
        out.insert("blocking".into(), json!(self.blocking));
        if let Some(instruction) = &self.instruction {
            out.insert("instruction".into(), json!(instruction));
        }
        if let Some(fixed) = &self.fixed {
            out.insert("fixed".into(), json!(fixed));
        }
        if let Some(repaired) = self.repaired {
            out.insert("repaired".into(), json!(repaired));
        }
        Value::Object(out)
    }
}

/// Whether fixes were asked for, and whether they could run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FixRun {
    pub asked: bool,
    pub ran: bool,
    pub why: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub checked: usize,
    pub problems: usize,
    pub fixed: usize,
    pub blocking: usize,
}

/// `DoctorReport`.
#[derive(Debug, Clone, PartialEq)]
pub struct DoctorReport {
    pub data_dir: String,
    pub version: String,
    pub at: String,
    pub fix: FixRun,
    pub checks: Vec<CheckResult>,
    /// The folder this run copied things into before changing them, when it changed anything.
    pub backup: Option<String>,
    pub counts: Counts,
}

impl DoctorReport {
    pub fn to_json(&self) -> Value {
        let mut fix = Map::new();
        fix.insert("asked".into(), json!(self.fix.asked));
        fix.insert("ran".into(), json!(self.fix.ran));
        if let Some(why) = &self.fix.why {
            fix.insert("why".into(), json!(why));
        }
        json!({
            "dataDir": self.data_dir,
            "version": self.version,
            "at": self.at,
            "fix": fix,
            "checks": self.checks.iter().map(CheckResult::to_json).collect::<Vec<_>>(),
            "backup": self.backup,
            "counts": {
                "checked": self.counts.checked,
                "problems": self.counts.problems,
                "fixed": self.counts.fixed,
                "blocking": self.counts.blocking,
            },
        })
    }
}
