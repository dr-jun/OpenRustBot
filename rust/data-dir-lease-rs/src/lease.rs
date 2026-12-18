//! The lease protocol of `electron/data-dir-lease.mjs`: one live server per data directory.
//!
//! A lease is a file, `openmausbot-server.lease`, published by hard-linking a privately written
//! candidate onto its name: the link either makes the file or fails because one is there, so two
//! contenders can never both hold it. A holder that is gone (its process, its boot or its machine's
//! record says so) is retired by whoever first publishes a recovery record for its token, by the same
//! link. Nothing here uses the wall clock to call a holder dead, and every doubt refuses to start.
//!
//! Every refusal carries the original's own words: a person may be reading either program's.

use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::host::{Host, Platform, Signalled, token_digest, windows_creation_fits_lease};
use crate::path::{dirname, join};
use crate::record::{Field, NewRecord, Record, is_token};

/// `LEASE_NAME`.
pub const LEASE_NAME: &str = "openmausbot-server.lease";
/// `DELEGATED_CHILD_DIR`.
pub const DELEGATED_CHILD_DIR: &str = ".openmausbot-server-child";
/// `CHILD_LEASE_ENV`: the private parent-to-child capability. Never public configuration.
pub const CHILD_LEASE_ENV: &str = "OPENMAUSBOT_INTERNAL_DATA_DIR_LEASE";
/// `MAX_REAPER_GENERATIONS`.
const MAX_REAPER_GENERATIONS: usize = 128;

/// `DataDirLeaseError`.
#[derive(Debug)]
pub struct LeaseError {
    message: String,
    cause: Option<std::io::Error>,
}

impl LeaseError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cause: None,
        }
    }

    fn caused(message: impl Into<String>, cause: std::io::Error) -> Self {
        Self {
            message: message.into(),
            cause: Some(cause),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for LeaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LeaseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause.as_ref().map(|cause| cause as _)
    }
}

type Res<T> = Result<T, LeaseError>;

const INVALID_LEASE: &str =
    "The OpenMausBot data-directory lease is invalid; refusing to start to protect its state.";
const INVALID_REAPER: &str = "The OpenMausBot stale-lease recovery record is invalid; refusing to start to protect its state.";
const INVALID_DELEGATION: &str =
    "The OpenMausBot desktop lease delegation is invalid; refusing to start to protect its state.";

/// `JSON.stringify(path)`.
fn quoted(path: &str) -> String {
    serde_json::to_string(path).unwrap_or_else(|_| format!("\"{path}\""))
}

/// `otherMachineAdvice(path)` without a translator.
fn other_machine_advice(path: &str) -> String {
    format!(
        " If OpenMausBot is not running on another computer or container that shares this folder, quit OpenMausBot, delete {} and start again.",
        quoted(path)
    )
}

/// `validateDataDir`.
fn validate_data_dir(data_dir: &str) -> Res<&str> {
    if crate::record::js_trim(data_dir).is_empty() || data_dir.contains(['\r', '\n', '\0']) {
        return Err(LeaseError::new(
            "OpenMausBot cannot lease an invalid data directory.",
        ));
    }
    Ok(data_dir)
}

/// `unlinkExact`: gone already is gone.
fn unlink_exact(path: &str, message: &str) -> Res<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(LeaseError::caused(message, error)),
    }
}

/// `writeFileSync(path, text, { flag: "wx", mode: 0o600, flush: true })`.
fn write_new_private(path: &str, text: &str) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

/// A JS `try { … } finally { cleanup() }`: a cleanup that fails is the error that leaves.
fn finally<T>(outcome: Res<T>, cleanup: Res<()>) -> Res<T> {
    cleanup?;
    outcome
}

/// What `describe` found, read only.
#[derive(Debug, Clone, PartialEq)]
pub enum LeaseState {
    /// No lease.
    None,
    /// A running process on this machine holds it.
    Alive,
    /// A process of this machine that is gone holds it; the next acquisition retires it.
    Dead,
    /// A process on another machine holds it.
    OtherMachine,
    /// A record that cannot be read, which acquiring refuses.
    Invalid,
}

impl LeaseState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Alive => "alive",
            Self::Dead => "dead",
            Self::OtherMachine => "other-machine",
            Self::Invalid => "invalid",
        }
    }
}

/// `describeDataDirLease`'s answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Description {
    pub state: LeaseState,
    pub path: String,
    /// The holder, unless there is none or its record is invalid.
    pub holder: Option<Holder>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Holder {
    pub pid: u32,
    pub host: String,
    pub created_at: f64,
}

/// A record `clear_records_*` removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleared {
    pub path: String,
    pub host: String,
    pub pid: u32,
}

/// `options` of `acquireDataDirLease`.
#[derive(Debug, Clone, Default)]
pub struct AcquireOptions {
    /// A data directory of an older install, renamed onto the new one before anything else.
    pub legacy_data_dir: Option<String>,
}

/// The protocol over one host.
#[derive(Clone)]
pub struct Leases {
    host: Arc<dyn Host>,
}

struct Owned {
    data_dir: String,
    lease_path: String,
    pid: u32,
    host: String,
    token: String,
    guard_delegated_child: bool,
    released: AtomicBool,
}

/// A held lease. It is not released when dropped: a process that ends without releasing leaves a
/// record the next start retires, exactly as the original's does.
pub struct Lease {
    leases: Leases,
    owned: Owned,
    delegated: bool,
}

impl std::fmt::Debug for Lease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lease")
            .field("path", &self.owned.lease_path)
            .field("owner_pid", &self.owned.pid)
            .field("delegated", &self.delegated)
            .finish_non_exhaustive()
    }
}

impl Lease {
    /// `ownerPid`.
    pub fn owner_pid(&self) -> u32 {
        self.owned.pid
    }

    /// `delegated`: held under a parent's lease, in the child directory.
    pub fn delegated(&self) -> bool {
        self.delegated
    }

    /// The lease file.
    pub fn path(&self) -> &str {
        &self.owned.lease_path
    }

    /// `release()`: `Ok(false)` when already released. Never removes another process's lease.
    pub fn release(&self) -> Res<bool> {
        let owned = &self.owned;
        if owned.released.load(Ordering::SeqCst) {
            return Ok(false);
        }
        if owned.guard_delegated_child {
            self.leases
                .assert_no_live_delegated_child(&owned.data_dir)?;
        }
        let current = self.leases.read_owner(&owned.lease_path)?;
        if !current.is_some_and(|current| {
            current.pid == owned.pid && current.host == owned.host && current.token == owned.token
        }) {
            return Err(LeaseError::new(
                "OpenMausBot will not release a data-directory lease owned by another process.",
            ));
        }
        std::fs::remove_file(&owned.lease_path).map_err(|error| {
            LeaseError::caused(
                "OpenMausBot could not release its data-directory lease.",
                error,
            )
        })?;
        owned.released.store(true, Ordering::SeqCst);
        Ok(true)
    }

    /// `utilityServerLeaseEnvironment()`: the one variable a utility server child is started with, so
    /// it may hold the subordinate lease. `Ok(None)` for a delegated lease, which has nothing to
    /// delegate (the original's has no such method).
    pub fn utility_server_lease_environment(&self) -> Res<Option<(&'static str, String)>> {
        if self.delegated {
            return Ok(None);
        }
        if self.owned.released.load(Ordering::SeqCst) {
            return Err(LeaseError::new(
                "OpenMausBot cannot delegate a released data-directory lease.",
            ));
        }
        Ok(Some((
            CHILD_LEASE_ENV,
            format!("v1:{}:{}", self.owned.pid, self.owned.token),
        )))
    }
}

/// `parseCapability`: `v1:<pid>:<token>`.
fn parse_capability(value: &str) -> Option<(u32, &str)> {
    let rest = value.strip_prefix("v1:")?;
    let (pid, token) = rest.split_once(':')?;
    let digits = pid.as_bytes();
    if !(1..=10).contains(&digits.len())
        || digits[0] == b'0'
        || !digits.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    if !is_token(token) {
        return None;
    }
    let pid: u64 = pid.parse().ok()?;
    (pid <= crate::record::MAX_PID as u64).then_some((pid as u32, token))
}

impl Leases {
    pub fn new(host: Arc<dyn Host>) -> Self {
        Self { host }
    }

    /// The protocol on this machine.
    #[cfg(unix)]
    pub fn system() -> Self {
        Self::new(Arc::new(crate::host::SystemHost::new()))
    }

    // ---- whose record is it, and is its writer alive --------------------------------------------

    /// `fromAnotherPidNamespace`: unless the record provably predates this boot, one made in another
    /// pid namespace belongs to another container.
    fn in_another_pid_namespace(&self, record: &Record) -> bool {
        let current = self.host.boot_session();
        if let (Some(current), Some(boot)) = (&current, record.boot.value())
            && boot != current
        {
            return false;
        }
        match (self.host.pid_namespace(), record.ns.value()) {
            (Some(ns), Some(recorded)) => *recorded != ns,
            _ => false,
        }
    }

    /// `ownerPredatesThisBoot`.
    fn owner_predates_this_boot(&self, owner: &Record) -> bool {
        if let (Some(current), Some(boot)) = (self.host.boot_session(), owner.boot.value()) {
            return *boot != current;
        }
        // A since-boot clock never runs backwards within one boot, so a larger recorded uptime predates a reboot.
        owner
            .uptime
            .is_some_and(|uptime| self.host.uptime_ms() < uptime)
    }

    /// `processIsAlive`.
    fn process_is_alive(&self, pid: u32) -> Res<bool> {
        match self.host.signal_zero(pid) {
            Ok(Signalled::Delivered) => Ok(true),
            Ok(Signalled::NoSuchProcess) => Ok(false),
            // EPERM means the pid exists but this account cannot signal it.
            Ok(Signalled::NotPermitted) => Ok(self.host.platform() != Platform::Windows
                || self.host.windows_process_listed(pid) != Some(false)),
            Err(error) => Err(LeaseError::caused(
                "OpenMausBot could not verify the data-directory lease owner; refusing to start.",
                error,
            )),
        }
    }

    /// `ownerIdentityMatches`: pids are reused within a boot.
    fn owner_identity_matches(&self, owner: &Record) -> bool {
        match self.host.platform() {
            Platform::Linux => {
                let (Some(start), Some(ns)) = (owner.start.value(), owner.ns.value()) else {
                    return true;
                };
                if self.host.pid_namespace().as_deref() != Some(ns.as_str()) {
                    return true;
                }
                self.host
                    .process_start_ticks(owner.pid)
                    .is_none_or(|started| started == *start)
            }
            Platform::Windows => windows_creation_fits_lease(
                self.host.windows_creation_time_ms(owner.pid),
                owner.created_at,
            ),
            Platform::Darwin | Platform::Other => true,
        }
    }

    /// `ownerIsAlive`: the only liveness question ever asked about a record.
    fn owner_is_alive(&self, owner: &Record) -> Res<bool> {
        Ok(!self.owner_predates_this_boot(owner)
            && self.process_is_alive(owner.pid)?
            && self.owner_identity_matches(owner))
    }

    /// `olderBuildRecordFromEarlierMacBoot`.
    fn older_build_record_from_earlier_mac_boot(&self, record: &Record, dir: Option<&str>) -> bool {
        let Some(dir) = dir else { return false };
        if self.host.platform() != Platform::Darwin || record.machine.is_defined() {
            return false;
        }
        match (self.host.boot_session(), record.boot.value()) {
            (Some(boot), Some(recorded)) if *recorded != boot => {
                self.host.on_local_unsynced_mac_volume(dir)
            }
            _ => false,
        }
    }

    /// `sameMachine(record, dir)`.
    fn same_machine(&self, record: &Record, dir: Option<&str>) -> bool {
        if self.in_another_pid_namespace(record) {
            return false;
        }
        if let (Some(machine), Some(recorded)) = (self.host.machine_id(), record.machine.value()) {
            if *recorded != machine {
                return false;
            }
            if self.host.platform() == Platform::Darwin {
                return true;
            }
        }
        if record.host == self.host.hostname() {
            return true;
        }
        if let (Some(boot), Some(recorded)) = (self.host.boot_session(), record.boot.value())
            && *recorded == boot
        {
            return true;
        }
        self.older_build_record_from_earlier_mac_boot(record, dir)
    }

    // ---- records on disk ------------------------------------------------------------------------

    /// `parseRecord`: nothing there is `None`; anything unreadable refuses.
    fn parse_record(
        &self,
        path: &str,
        invalid: &str,
        valid: impl Fn(&Record) -> bool,
    ) -> Res<Option<Record>> {
        let raw = match std::fs::read(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(LeaseError::caused(
                    "OpenMausBot cannot read the data-directory lease; refusing to start to protect its state.",
                    error,
                ));
            }
        };
        // `readFileSync(path, "utf8")` reads bytes that are not UTF-8 as U+FFFD.
        match Record::parse(&String::from_utf8_lossy(&raw)) {
            Some(record) if valid(&record) => Ok(Some(record)),
            _ => Err(LeaseError::new(invalid)),
        }
    }

    fn read_owner(&self, path: &str) -> Res<Option<Record>> {
        self.parse_record(path, INVALID_LEASE, |_| true)
    }

    fn read_reaper(&self, path: &str, target_token: &str) -> Res<Option<Record>> {
        self.parse_record(path, INVALID_REAPER, |record| {
            record.target_token.as_deref() == Some(target_token)
        })
    }

    /// A record of this process, now.
    fn new_record(&self, target_token: Option<&str>) -> Record {
        let pid = self.host.pid();
        NewRecord {
            pid,
            host: self.host.hostname(),
            token: self.host.new_token(),
            created_at: self.host.now_ms(),
            boot: self.host.boot_session(),
            uptime: self.host.uptime_ms(),
            ns: self.host.pid_namespace(),
            start: self.host.process_start_ticks(pid),
            machine: self.host.machine_id(),
            target_token: target_token.map(str::to_owned),
        }
        .into()
    }

    /// `publishRecord`: `Ok(false)` when a record is already published at `path`.
    fn publish_record(
        &self,
        path: &str,
        record: &Record,
        prepare: &str,
        acquire: &str,
    ) -> Res<bool> {
        let candidate = format!("{path}.candidate-{}-{}", record.pid, record.token);
        write_new_private(&candidate, &format!("{}\n", record.to_json()))
            .map_err(|error| LeaseError::caused(prepare, error))?;
        let linked = match std::fs::hard_link(&candidate, path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(LeaseError::caused(acquire, error)),
        };
        finally(
            linked,
            unlink_exact(
                &candidate,
                "OpenMausBot could not remove its lease candidate.",
            ),
        )
    }

    /// `claimReaperAuthority`: election records are never unlinked, so no contender can delete a newer
    /// replacement between check and publish.
    fn claim_reaper_authority(&self, lease_path: &str, expected: &Record) -> Res<bool> {
        let mut reaper_path = format!("{lease_path}.reap-{}", expected.token);
        for _ in 0..MAX_REAPER_GENERATIONS {
            let candidate = self.new_record(Some(&expected.token));
            if self.publish_record(
                &reaper_path,
                &candidate,
                "OpenMausBot could not prepare stale-lease recovery.",
                "OpenMausBot could not safely recover the stale data-directory lease.",
            )? {
                return Ok(true);
            }
            let Some(current) = self.read_reaper(&reaper_path, &expected.token)? else {
                continue;
            };
            if !self.same_machine(&current, Some(&dirname(lease_path))) {
                return Err(LeaseError::new(format!(
                    "A stale OpenMausBot data-directory lease is being recovered on another machine. Recovery record: {}.",
                    quoted(&reaper_path)
                )));
            }
            if self.owner_is_alive(&current)? {
                return Ok(false);
            }
            reaper_path = format!(
                "{lease_path}.reap-{}-{}",
                expected.token,
                token_digest(&current.token)
            );
        }
        Err(LeaseError::new(
            "OpenMausBot could not recover the stale data-directory lease after repeated interrupted attempts.",
        ))
    }

    /// `retireDeadOwner`.
    fn retire_dead_owner(&self, lease_path: &str, expected: &Record) -> Res<bool> {
        if !self.claim_reaper_authority(lease_path, expected)? {
            return Ok(false);
        }
        let Some(current) = self
            .read_owner(lease_path)?
            .filter(|current| current.token == expected.token)
        else {
            return Ok(true);
        };
        if !self.same_machine(&current, Some(&dirname(lease_path))) {
            return Err(LeaseError::new(format!(
                "The stale OpenMausBot data-directory lease changed ownership to another machine. Lease record: {}.",
                quoted(lease_path)
            )));
        }
        if self.owner_is_alive(&current)? {
            return Ok(false);
        }
        unlink_exact(
            lease_path,
            "OpenMausBot could not retire the stale data-directory lease.",
        )?;
        Ok(true)
    }

    /// `prepareDataDir`: the lease's path, with the directory made.
    fn prepare_data_dir(&self, data_dir: &str, legacy_data_dir: Option<&str>) -> Res<String> {
        validate_data_dir(data_dir)?;
        if let Some(legacy) = legacy_data_dir {
            validate_data_dir(legacy)?;
            // Before acquiring: creating the new directory first would turn the one-time legacy rename into a no-op.
            if !std::path::Path::new(data_dir).exists() && std::path::Path::new(legacy).exists() {
                let _ = std::fs::rename(legacy, data_dir);
            }
        }
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(data_dir).map_err(|error| {
            LeaseError::caused("OpenMausBot cannot create its data directory.", error)
        })?;
        Ok(join(&[data_dir, LEASE_NAME]))
    }

    /// `assertNoLiveDelegatedChild`.
    fn assert_no_live_delegated_child(&self, data_dir: &str) -> Res<()> {
        let child_lease_path = join(&[data_dir, DELEGATED_CHILD_DIR, LEASE_NAME]);
        let Some(child) = self.read_owner(&child_lease_path)? else {
            return Ok(());
        };
        if !self.same_machine(&child, Some(data_dir)) {
            return Err(LeaseError::new(format!(
                "This OpenMausBot data directory still has a delegated server on another machine. Delegated server lease: {}.{}",
                quoted(&child_lease_path),
                other_machine_advice(&child_lease_path)
            )));
        }
        if self.owner_is_alive(&child)? {
            return Err(LeaseError::new(format!(
                "OpenMausBot's previous server process {} is still shutting down. Try again shortly.",
                child.pid
            )));
        }
        Ok(())
    }

    // ---- acquiring ------------------------------------------------------------------------------

    /// `acquireDataDirLeaseInternal`.
    fn acquire_internal(
        &self,
        data_dir: &str,
        legacy: Option<&str>,
        guard_delegated_child: bool,
    ) -> Res<Owned> {
        let lease_path = self.prepare_data_dir(data_dir, legacy)?;
        if guard_delegated_child {
            self.assert_no_live_delegated_child(data_dir)?;
        }
        let owner = self.new_record(None);
        let candidate = format!("{lease_path}.candidate-{}-{}", owner.pid, owner.token);
        write_new_private(&candidate, &format!("{}\n", owner.to_json())).map_err(|error| {
            LeaseError::caused(
                "OpenMausBot cannot prepare its data-directory lease.",
                error,
            )
        })?;
        let acquired = self.link_until_acquired(&candidate, &lease_path, data_dir);
        finally(
            acquired,
            unlink_exact(
                &candidate,
                "OpenMausBot could not remove its lease candidate.",
            ),
        )?;
        Ok(Owned {
            data_dir: data_dir.to_owned(),
            lease_path,
            pid: owner.pid,
            host: owner.host,
            token: owner.token,
            guard_delegated_child,
            released: AtomicBool::new(false),
        })
    }

    /// The loop of `acquireDataDirLeaseInternal`: link, or judge whoever is there and try again.
    fn link_until_acquired(&self, candidate: &str, lease_path: &str, data_dir: &str) -> Res<()> {
        loop {
            match std::fs::hard_link(candidate, lease_path) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(LeaseError::caused(
                        "OpenMausBot cannot acquire its data-directory lease.",
                        error,
                    ));
                }
            }
            let Some(current) = self.read_owner(lease_path)? else {
                continue;
            };
            if !self.same_machine(&current, Some(data_dir)) {
                return Err(LeaseError::new(format!(
                    "This OpenMausBot data directory is already owned by a process on another machine. Lease record: {}.{}",
                    quoted(lease_path),
                    other_machine_advice(lease_path)
                )));
            }
            if self.owner_is_alive(&current)? {
                return Err(LeaseError::new(format!(
                    "OpenMausBot is already using this data directory (process {}). Close the other instance first. If no OpenMausBot is running, delete this lease record and start again: {}.",
                    current.pid,
                    quoted(lease_path)
                )));
            }
            if !self.retire_dead_owner(lease_path, &current)? {
                return Err(LeaseError::new(
                    "A stale OpenMausBot data-directory lease is already being recovered; try again shortly.",
                ));
            }
        }
    }

    /// `acquireDataDirLease(dataDir, options)`.
    pub fn acquire(&self, data_dir: &str, options: &AcquireOptions) -> Res<Lease> {
        let owned = self.acquire_internal(data_dir, options.legacy_data_dir.as_deref(), true)?;
        Ok(Lease {
            leases: self.clone(),
            owned,
            delegated: false,
        })
    }

    /// `validateChildDelegation`: the subordinate lease of a utility server its parent started.
    fn validate_child_delegation(&self, data_dir: &str, encoded: &str) -> Res<Lease> {
        validate_data_dir(data_dir)?;
        let invalid = || LeaseError::new(INVALID_DELEGATION);
        let (pid, token) = parse_capability(encoded).ok_or_else(invalid)?;
        let parent_lease_path = join(&[data_dir, LEASE_NAME]);
        let matches_live_parent = |owner: Option<Record>| -> Res<bool> {
            let Some(owner) = owner else { return Ok(false) };
            Ok(owner.pid == pid
                && owner.token == token
                && self.same_machine(&owner, Some(data_dir))
                && self.owner_is_alive(&owner)?)
        };
        if !matches_live_parent(self.read_owner(&parent_lease_path)?)? {
            return Err(invalid());
        }
        // The parent capability may serve a fallback port, but only one live utility server holds this subordinate lease.
        let child = Lease {
            leases: self.clone(),
            owned: self.acquire_internal(&join(&[data_dir, DELEGATED_CHILD_DIR]), None, false)?,
            delegated: true,
        };
        if !matches_live_parent(self.read_owner(&parent_lease_path)?)? {
            child.release()?;
            return Err(invalid());
        }
        Ok(child)
    }

    /// `acquireDataDirLeaseForProcess(dataDir, environment)`: a standalone server's own lease, or,
    /// when the environment carries a parent's capability, the subordinate one. The capability is
    /// taken out of `environment` either way, so it reaches no further process.
    pub fn acquire_for_process(
        &self,
        data_dir: &str,
        environment: &mut HashMap<String, String>,
    ) -> Res<Lease> {
        match environment.remove(CHILD_LEASE_ENV) {
            None => self.acquire(data_dir, &AcquireOptions::default()),
            Some(encoded) => self.validate_child_delegation(data_dir, &encoded),
        }
    }

    // ---- clearing and describing ----------------------------------------------------------------

    /// `clearRecordsFromOtherMachines`: for a directory only one machine or container uses at a time.
    /// Never for a folder several computers share.
    pub fn clear_records_from_other_machines(&self, data_dir: &str) -> Res<Vec<Cleared>> {
        self.clear_records(data_dir, |record| !self.same_machine(record, None))
    }

    /// `clearRecordsFromEarlierRunOfThisContainer`: a record this same container left in an earlier
    /// run belongs to a process that died with that run.
    pub fn clear_records_from_earlier_run_of_this_container(
        &self,
        data_dir: &str,
    ) -> Res<Vec<Cleared>> {
        let (Some(boot), Some(ns)) = (self.host.boot_session(), self.host.pid_namespace()) else {
            return Ok(Vec::new());
        };
        let host = self.host.hostname();
        self.clear_records(data_dir, |record| {
            record.host == host
                && record.boot == Field::Value(boot.clone())
                && record.ns.value().is_some_and(|recorded| *recorded != ns)
        })
    }

    fn clear_records(&self, data_dir: &str, stale: impl Fn(&Record) -> bool) -> Res<Vec<Cleared>> {
        validate_data_dir(data_dir)?;
        let entries = match std::fs::read_dir(data_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(LeaseError::caused(
                    "OpenMausBot cannot read its data directory.",
                    error,
                ));
            }
        };
        let prefix = format!("{LEASE_NAME}.reap-");
        let mut reapers: Vec<String> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with(&prefix))
            .collect();
        // `readdirSync` order is the directory's; sorted here so the answer does not depend on it.
        reapers.sort();
        let mut paths = vec![
            join(&[data_dir, LEASE_NAME]),
            join(&[data_dir, DELEGATED_CHILD_DIR, LEASE_NAME]),
        ];
        paths.extend(reapers.iter().map(|name| join(&[data_dir, name])));
        let mut cleared = Vec::new();
        for path in paths {
            let Some(record) = self.read_owner(&path)? else {
                continue;
            };
            if !stale(&record) {
                continue;
            }
            unlink_exact(
                &path,
                "OpenMausBot could not remove the data-directory record another machine left.",
            )?;
            cleared.push(Cleared {
                path,
                host: record.host,
                pid: record.pid,
            });
        }
        Ok(cleared)
    }

    /// `describeDataDirLease`: who holds the lease, read only. Never changes a file.
    pub fn describe(&self, data_dir: &str) -> Res<Description> {
        let path = join(&[validate_data_dir(data_dir)?, LEASE_NAME]);
        let owner = match self.read_owner(&path) {
            Err(_) => {
                return Ok(Description {
                    state: LeaseState::Invalid,
                    path,
                    holder: None,
                });
            }
            Ok(None) => {
                return Ok(Description {
                    state: LeaseState::None,
                    path,
                    holder: None,
                });
            }
            Ok(Some(owner)) => owner,
        };
        let state = if !self.same_machine(&owner, Some(data_dir)) {
            LeaseState::OtherMachine
        } else {
            // Liveness that cannot be told is taken as alive, as acquiring would refuse it.
            match self.owner_is_alive(&owner) {
                Ok(false) => LeaseState::Dead,
                Ok(true) | Err(_) => LeaseState::Alive,
            }
        };
        Ok(Description {
            state,
            path,
            holder: Some(Holder {
                pid: owner.pid,
                host: owner.host,
                created_at: owner.created_at,
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capability_is_a_pid_and_a_token() {
        let token = "3978709f-9e07-42d7-b448-2a9a8d4376a7";
        assert_eq!(
            parse_capability(&format!("v1:4711:{token}")),
            Some((4711, token))
        );
        assert_eq!(
            parse_capability(&format!("v1:2147483647:{token}")).map(|c| c.0),
            Some(2_147_483_647)
        );
        for refused in [
            format!("v1:0:{token}"),
            format!("v1:04711:{token}"),
            format!("v1:2147483648:{token}"),
            format!("v1:12345678901:{token}"),
            format!("v2:4711:{token}"),
            format!("v1:4711:{}", token.to_uppercase()),
            format!("v1:4711:{token}x"),
            format!("v1:-1:{token}"),
            "v1:4711".to_owned(),
            String::new(),
        ] {
            assert_eq!(parse_capability(&refused), None, "{refused}");
        }
    }

    #[test]
    fn a_data_directory_must_be_a_name() {
        for refused in ["", "   ", "a\nb", "a\rb", "a\0b"] {
            assert_eq!(
                validate_data_dir(refused)
                    .err()
                    .map(|error| error.message().to_owned())
                    .as_deref(),
                Some("OpenMausBot cannot lease an invalid data directory."),
                "{refused:?}"
            );
        }
        assert!(validate_data_dir("/tmp/x").is_ok());
    }
}
