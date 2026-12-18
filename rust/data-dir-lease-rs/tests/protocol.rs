//! The lease protocol on a host that answers as the test says: the scenarios of the original's own
//! tests (`electron/data-dir-lease.node-test.mjs`, `data-dir-lease-windows.node-test.mjs`,
//! `server/data-dir-lease.test.ts`), each named after the test it follows. Where the original mocks
//! `process.platform`, a pid's liveness or a probe, the host here is told the same thing.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use data_dir_lease_rs::host::token_digest;
use data_dir_lease_rs::{
    AcquireOptions, CHILD_LEASE_ENV, Cleared, Host, LeaseState, Leases, Platform, Signalled,
};
use serde_json::{Value, json};

const LEASE: &str = "openmausbot-server.lease";
const CHILD_DIR: &str = ".openmausbot-server-child";
const BOOT: &str = "82CF8E2C-4138-4E6F-A0EA-38EBFFC5C58A";
const OTHER_BOOT: &str = "11111111-2222-3333-4444-555555555555";
const MACHINE: &str = "6ee96204f9987518e97375e556bfb6a5";
const OTHER_MACHINE: &str = "00000000000000000000000000000000";

struct State {
    platform: Platform,
    pid: u32,
    hostname: String,
    boot: Option<String>,
    uptime: f64,
    ns: Option<String>,
    machine: Option<String>,
    /// Pids `kill(pid, 0)` reaches.
    alive: HashSet<u32>,
    /// Pids that answer `EPERM`.
    not_permitted: HashSet<u32>,
    /// Pids whose probe fails outright.
    unverifiable: HashSet<u32>,
    start_ticks: HashMap<u32, f64>,
    windows_listed: HashMap<u32, bool>,
    windows_created: HashMap<u32, f64>,
    local_mac_volume: bool,
}

struct FakeHost {
    state: Mutex<State>,
    tokens: AtomicU64,
    clock: AtomicU64,
}

impl FakeHost {
    fn new(platform: Platform) -> Arc<Self> {
        let linux = platform == Platform::Linux;
        Arc::new(Self {
            state: Mutex::new(State {
                platform,
                pid: 4711,
                hostname: "this-host.local".to_owned(),
                boot: (platform != Platform::Windows).then(|| BOOT.to_owned()),
                uptime: 3_600_000.0,
                ns: linux.then(|| "4026531836".to_owned()),
                machine: Some(MACHINE.to_owned()),
                alive: HashSet::from([4711]),
                not_permitted: HashSet::new(),
                unverifiable: HashSet::new(),
                start_ticks: if linux {
                    HashMap::from([(4711, 900.0)])
                } else {
                    HashMap::new()
                },
                windows_listed: HashMap::new(),
                windows_created: HashMap::new(),
                local_mac_volume: false,
            }),
            tokens: AtomicU64::new(1),
            clock: AtomicU64::new(1_795_575_707_116),
        })
    }

    /// Tells the host something else; whatever the change returns is dropped.
    fn set<T>(&self, change: impl FnOnce(&mut State) -> T) {
        let _ = change(&mut self.state.lock().expect("state"));
    }
}

impl Host for FakeHost {
    fn platform(&self) -> Platform {
        self.state.lock().expect("state").platform
    }
    fn pid(&self) -> u32 {
        self.state.lock().expect("state").pid
    }
    fn hostname(&self) -> String {
        self.state.lock().expect("state").hostname.clone()
    }
    fn now_ms(&self) -> f64 {
        self.clock.fetch_add(1, Ordering::SeqCst) as f64
    }
    fn new_token(&self) -> String {
        format!(
            "00000000-0000-4000-8000-{:012x}",
            self.tokens.fetch_add(1, Ordering::SeqCst)
        )
    }
    fn boot_session(&self) -> Option<String> {
        self.state.lock().expect("state").boot.clone()
    }
    fn uptime_ms(&self) -> f64 {
        self.state.lock().expect("state").uptime
    }
    fn pid_namespace(&self) -> Option<String> {
        self.state.lock().expect("state").ns.clone()
    }
    fn process_start_ticks(&self, pid: u32) -> Option<f64> {
        self.state
            .lock()
            .expect("state")
            .start_ticks
            .get(&pid)
            .copied()
    }
    fn machine_id(&self) -> Option<String> {
        self.state.lock().expect("state").machine.clone()
    }
    fn signal_zero(&self, pid: u32) -> std::io::Result<Signalled> {
        let state = self.state.lock().expect("state");
        if state.unverifiable.contains(&pid) {
            return Err(std::io::Error::other("EIO"));
        }
        Ok(if state.not_permitted.contains(&pid) {
            Signalled::NotPermitted
        } else if state.alive.contains(&pid) {
            Signalled::Delivered
        } else {
            Signalled::NoSuchProcess
        })
    }
    fn windows_process_listed(&self, pid: u32) -> Option<bool> {
        self.state
            .lock()
            .expect("state")
            .windows_listed
            .get(&pid)
            .copied()
    }
    fn windows_creation_time_ms(&self, pid: u32) -> Option<f64> {
        self.state
            .lock()
            .expect("state")
            .windows_created
            .get(&pid)
            .copied()
    }
    fn on_local_unsynced_mac_volume(&self, _dir: &str) -> bool {
        self.state.lock().expect("state").local_mac_volume
    }
}

/// A data directory that goes away with the test.
struct Place {
    root: PathBuf,
    data_dir: String,
}

impl Place {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "orb-lease-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let data = root.join("data");
        std::fs::create_dir_all(&data).expect("a data directory");
        Self {
            data_dir: data.to_str().expect("a UTF-8 path").to_owned(),
            root,
        }
    }

    fn lease_path(&self) -> String {
        format!("{}/{LEASE}", self.data_dir)
    }

    fn child_lease_path(&self) -> String {
        format!("{}/{CHILD_DIR}/{LEASE}", self.data_dir)
    }

    fn plant(&self, path: &str, record: &Value) {
        if let Some(parent) = std::path::Path::new(path).parent() {
            std::fs::create_dir_all(parent).expect("a folder");
        }
        std::fs::write(path, format!("{record}\n")).expect("a planted record");
    }

    fn read(&self, path: &str) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).expect("a record")).expect("JSON")
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn token(n: u64) -> String {
    format!("99999999-9999-4999-8999-{n:012x}")
}

/// A token no other planted record has. A recovery record stays where it is published, so a second
/// stale lease with a token already recovered would meet the first one's recovery; the original's
/// tests plant `randomUUID()` for the same reason.
fn fresh_token() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0x1000);
    token(NEXT.fetch_add(1, Ordering::SeqCst))
}

/// A record as this host would have written it, with `overrides`.
fn record_of(host: &FakeHost, overrides: Value) -> Value {
    let state = host.state.lock().expect("state");
    let mut record = json!({
        "version": 1, "pid": state.pid, "host": state.hostname, "token": fresh_token(), "createdAt": 1_795_575_000_000_u64,
        "boot": state.boot, "uptime": 1_000, "ns": state.ns, "start": state.start_ticks.get(&state.pid), "machine": state.machine,
    });
    for (key, value) in overrides.as_object().expect("overrides") {
        record[key] = value.clone();
    }
    record
}

fn refusal(result: Result<data_dir_lease_rs::Lease, data_dir_lease_rs::LeaseError>) -> String {
    result.expect_err("a refusal").message().to_owned()
}

fn acquire(
    leases: &Leases,
    place: &Place,
) -> Result<data_dir_lease_rs::Lease, data_dir_lease_rs::LeaseError> {
    leases.acquire(&place.data_dir, &AcquireOptions::default())
}

// ---- server/data-dir-lease.test.ts ---------------------------------------------------------------

#[test]
fn holds_one_directory_until_its_matching_handle_releases_it() {
    let (place, host) = (Place::new(), FakeHost::new(Platform::Darwin));
    let leases = Leases::new(host.clone());
    let lease = acquire(&leases, &place).expect("the lease");
    assert_eq!(
        (lease.owner_pid(), lease.delegated(), lease.path()),
        (4711, false, place.lease_path().as_str())
    );
    // The record on disk: the original's keys in the original's order, and nothing left beside it.
    let text = std::fs::read_to_string(place.lease_path()).expect("the lease file");
    assert_eq!(
        text,
        format!(
            "{{\"version\":1,\"pid\":4711,\"host\":\"this-host.local\",\"token\":\"00000000-0000-4000-8000-000000000001\",\"createdAt\":1795575707116,\"boot\":\"{BOOT}\",\"uptime\":3600000,\"ns\":null,\"start\":null,\"machine\":\"{MACHINE}\"}}\n"
        )
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(place.lease_path())
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let names: Vec<String> = std::fs::read_dir(&place.data_dir)
        .expect("entries")
        .map(|e| e.expect("entry").file_name().into_string().expect("name"))
        .collect();
    assert_eq!(names, [LEASE]);

    // "the contention error names the lease record so a stuck owner is recoverable"
    assert_eq!(
        refusal(acquire(&leases, &place)),
        format!(
            "OpenMausBot is already using this data directory (process 4711). Close the other instance first. If no OpenMausBot is running, delete this lease record and start again: \"{}\".",
            place.lease_path()
        )
    );
    assert_eq!(lease.release().ok(), Some(true));
    assert_eq!(lease.release().ok(), Some(false));
    assert!(!std::path::Path::new(&place.lease_path()).exists());
    assert_eq!(
        lease
            .utility_server_lease_environment()
            .expect_err("released")
            .message(),
        "OpenMausBot cannot delegate a released data-directory lease."
    );
    let again = acquire(&leases, &place).expect("free again");
    assert_eq!(again.release().ok(), Some(true));
}

#[test]
fn will_not_release_a_lease_whose_owner_token_changed() {
    let (place, host) = (Place::new(), FakeHost::new(Platform::Darwin));
    let leases = Leases::new(host.clone());
    let lease = acquire(&leases, &place).expect("the lease");
    let mut record = place.read(&place.lease_path());
    record["token"] = json!(token(7));
    place.plant(&place.lease_path(), &record);
    assert_eq!(
        lease.release().expect_err("another's lease").message(),
        "OpenMausBot will not release a data-directory lease owned by another process."
    );
    assert_eq!(place.read(&place.lease_path())["token"], json!(token(7)));
    std::fs::remove_file(place.lease_path()).expect("removed");
    assert_eq!(
        lease.release().expect_err("no lease").message(),
        "OpenMausBot will not release a data-directory lease owned by another process."
    );
}

#[test]
fn recovers_the_complete_lease_left_by_a_crashed_child() {
    let (place, host) = (Place::new(), FakeHost::new(Platform::Darwin));
    let leases = Leases::new(host.clone());
    // A process that is gone left its lease.
    place.plant(
        &place.lease_path(),
        &record_of(&host, json!({ "pid": 999, "token": token(1) })),
    );
    let lease = acquire(&leases, &place).expect("recovered");
    assert_eq!(place.read(&place.lease_path())["pid"], json!(4711));
    // The recovery record stays: election records are never unlinked.
    let reaper = place.read(&format!("{}.reap-{}", place.lease_path(), token(1)));
    assert_eq!(
        (reaper["targetToken"].clone(), reaper["pid"].clone()),
        (json!(token(1)), json!(4711))
    );
    assert_eq!(lease.release().ok(), Some(true));
}

#[test]
fn fails_closed_on_a_corrupt_owner_record() {
    let (place, host) = (Place::new(), FakeHost::new(Platform::Darwin));
    let leases = Leases::new(host);
    for corrupt in ["{", "[]", "null", "{\"version\":1}", ""] {
        std::fs::write(place.lease_path(), corrupt).expect("a corrupt record");
        assert_eq!(
            refusal(acquire(&leases, &place)),
            "The OpenMausBot data-directory lease is invalid; refusing to start to protect its state.",
            "{corrupt}"
        );
        assert_eq!(
            std::fs::read_to_string(place.lease_path()).expect("kept"),
            corrupt
        );
        assert_eq!(
            leases.describe(&place.data_dir).expect("described").state,
            LeaseState::Invalid
        );
        // "clearing refuses an unreadable record rather than guess whose it is"
        assert!(
            leases
                .clear_records_from_other_machines(&place.data_dir)
                .is_err()
        );
    }
    // No candidate is left behind by a refusal.
    assert_eq!(
        std::fs::read_dir(&place.data_dir).expect("entries").count(),
        1
    );
}

// ---- electron/data-dir-lease.node-test.mjs: delegation -------------------------------------------

#[test]
fn an_electron_parent_delegates_one_child_claim_without_releasing_its_own_lease() {
    let (place, host) = (Place::new(), FakeHost::new(Platform::Darwin));
    let parent_leases = Leases::new(host.clone());
    let parent = acquire(&parent_leases, &place).expect("the parent's lease");
    let (name, capability) = parent
        .utility_server_lease_environment()
        .expect("a live lease")
        .expect("an owner's lease");
    assert_eq!(name, CHILD_LEASE_ENV);
    assert_eq!(capability, "v1:4711:00000000-0000-4000-8000-000000000001");

    // The utility server is another process of this machine.
    let child_host = FakeHost::new(Platform::Darwin);
    child_host.set(|state| {
        state.pid = 5000;
        state.alive = HashSet::from([4711, 5000]);
    });
    host.set(|state| state.alive = HashSet::from([4711, 5000]));
    let child_leases = Leases::new(child_host.clone());
    let mut environment = HashMap::from([
        (name.to_owned(), capability.clone()),
        ("PATH".to_owned(), "/usr/bin".to_owned()),
    ]);
    let child = child_leases
        .acquire_for_process(&place.data_dir, &mut environment)
        .expect("the child's lease");
    assert_eq!((child.delegated(), child.owner_pid()), (true, 5000));
    assert_eq!(child.path(), place.child_lease_path());
    // The capability is consumed: nothing the child starts inherits it.
    assert_eq!(environment.keys().collect::<Vec<_>>(), ["PATH"]);
    assert_eq!(
        child
            .utility_server_lease_environment()
            .expect("delegated")
            .map(|_| ()),
        None
    );
    // The parent keeps its own lease.
    assert_eq!(place.read(&place.lease_path())["pid"], json!(4711));

    // "fallback children serialize": a second utility server is refused while the first lives.
    let second_host = FakeHost::new(Platform::Darwin);
    second_host.set(|state| {
        state.pid = 5001;
        state.alive = HashSet::from([4711, 5000, 5001]);
    });
    let mut again = HashMap::from([(name.to_owned(), capability.clone())]);
    assert_eq!(
        refusal(Leases::new(second_host.clone()).acquire_for_process(&place.data_dir, &mut again)),
        format!(
            "OpenMausBot is already using this data directory (process 5000). Close the other instance first. If no OpenMausBot is running, delete this lease record and start again: \"{}\".",
            place.child_lease_path()
        )
    );
    // "a standalone contender cannot enter the same directory as the Electron parent"
    assert!(
        refusal(acquire(&Leases::new(second_host.clone()), &place))
            .starts_with("OpenMausBot's previous server process 5000 is still shutting down.")
    );
    // The parent cannot leave while its child serves.
    assert_eq!(
        parent.release().expect_err("a live child").message(),
        "OpenMausBot's previous server process 5000 is still shutting down. Try again shortly."
    );

    // "…and recover a predecessor that exited without release"
    second_host.set(|state| state.alive = HashSet::from([4711, 5001]));
    let mut once_more = HashMap::from([(name.to_owned(), capability)]);
    let successor = Leases::new(second_host)
        .acquire_for_process(&place.data_dir, &mut once_more)
        .expect("the successor");
    assert_eq!(successor.owner_pid(), 5001);
    assert_eq!(successor.release().ok(), Some(true));
    host.set(|state| state.alive = HashSet::from([4711]));
    assert_eq!(parent.release().ok(), Some(true));
}

#[test]
fn an_invalid_child_capability_fails_closed_without_acquisition() {
    let (place, host) = (Place::new(), FakeHost::new(Platform::Darwin));
    let leases = Leases::new(host.clone());
    let invalid = "The OpenMausBot desktop lease delegation is invalid; refusing to start to protect its state.";
    let parent = acquire(&leases, &place).expect("the parent's lease");
    let parent_token = "00000000-0000-4000-8000-000000000001";
    for capability in [
        String::new(),
        "nonsense".to_owned(),
        format!("v1:4712:{parent_token}"),
        format!("v1:4711:{}", token(3)),
        format!("v1:4711:{parent_token} "),
    ] {
        let mut environment = HashMap::from([(CHILD_LEASE_ENV.to_owned(), capability.clone())]);
        assert_eq!(
            refusal(leases.acquire_for_process(&place.data_dir, &mut environment)),
            invalid,
            "{capability:?}"
        );
        assert!(environment.is_empty());
        assert!(!std::path::Path::new(&place.child_lease_path()).exists());
    }
    // A capability of a parent that is gone.
    assert_eq!(parent.release().ok(), Some(true));
    let mut environment = HashMap::from([(
        CHILD_LEASE_ENV.to_owned(),
        format!("v1:4711:{parent_token}"),
    )]);
    assert_eq!(
        refusal(leases.acquire_for_process(&place.data_dir, &mut environment)),
        invalid
    );
    // "process entry API remains compatible with a standalone server"
    let standalone = leases
        .acquire_for_process(&place.data_dir, &mut HashMap::new())
        .expect("a standalone lease");
    assert_eq!(
        (standalone.delegated(), standalone.owner_pid()),
        (false, 4711)
    );
    assert_eq!(standalone.release().ok(), Some(true));
}

#[test]
fn a_new_parent_refuses_to_pass_an_orphaned_live_delegated_child() {
    let (place, host) = (Place::new(), FakeHost::new(Platform::Darwin));
    host.set(|state| state.alive.insert(6000));
    place.plant(
        &place.child_lease_path(),
        &record_of(&host, json!({ "pid": 6000 })),
    );
    let leases = Leases::new(host.clone());
    assert_eq!(
        refusal(acquire(&leases, &place)),
        "OpenMausBot's previous server process 6000 is still shutting down. Try again shortly."
    );
    assert!(!std::path::Path::new(&place.lease_path()).exists());
    // "a delegated child from an earlier boot cannot block a new parent"
    place.plant(
        &place.child_lease_path(),
        &record_of(&host, json!({ "pid": 6000, "boot": OTHER_BOOT })),
    );
    let parent = acquire(&leases, &place).expect("the parent's lease");
    let (name, capability) = parent
        .utility_server_lease_environment()
        .expect("live")
        .expect("owner");
    let child = leases
        .acquire_for_process(
            &place.data_dir,
            &mut HashMap::from([(name.to_owned(), capability)]),
        )
        .expect("the child");
    assert!(child.delegated());
    assert_eq!(child.release().ok(), Some(true));
    assert_eq!(parent.release().ok(), Some(true));
}

// ---- recovery ------------------------------------------------------------------------------------

#[test]
fn a_crashed_stale_lease_reaper_can_be_succeeded_without_concurrent_ownership() {
    let (place, host) = (Place::new(), FakeHost::new(Platform::Darwin));
    let leases = Leases::new(host.clone());
    let lease_path = place.lease_path();
    let older = json!({ "version": 1, "pid": 801, "host": "this-host.local", "token": token(1), "createdAt": 1_000 });
    let reaper = json!({ "version": 1, "pid": 802, "host": "this-host.local", "token": token(2), "createdAt": 2_000, "targetToken": token(1) });
    place.plant(&lease_path, &older);
    place.plant(&format!("{lease_path}.reap-{}", token(1)), &reaper);

    let lease = acquire(&leases, &place).expect("recovered");
    let successor = place.read(&format!(
        "{lease_path}.reap-{}-{}",
        token(1),
        token_digest(&token(2))
    ));
    assert_eq!(
        (successor["targetToken"].clone(), successor["pid"].clone()),
        (json!(token(1)), json!(4711))
    );
    // The dead reaper's own record is still there.
    assert_eq!(
        place.read(&format!("{lease_path}.reap-{}", token(1))),
        reaper
    );
    assert_eq!(lease.release().ok(), Some(true));

    // A live reaper is at work: wait, do not take over.
    host.set(|state| state.alive.insert(802));
    place.plant(&lease_path, &json!({ "version": 1, "pid": 801, "host": "this-host.local", "token": token(5), "createdAt": 1_000 }));
    place.plant(&format!("{lease_path}.reap-{}", token(5)), &json!({ "version": 1, "pid": 802, "host": "this-host.local", "token": token(6), "createdAt": 2_000, "targetToken": token(5) }));
    assert_eq!(
        refusal(acquire(&leases, &place)),
        "A stale OpenMausBot data-directory lease is already being recovered; try again shortly."
    );
    // A recovery record that names another lease is no recovery record of this one.
    place.plant(&format!("{lease_path}.reap-{}", token(5)), &json!({ "version": 1, "pid": 802, "host": "this-host.local", "token": token(6), "createdAt": 2_000, "targetToken": token(9) }));
    assert_eq!(
        refusal(acquire(&leases, &place)),
        "The OpenMausBot stale-lease recovery record is invalid; refusing to start to protect its state."
    );
}

#[test]
fn a_foreign_host_owner_child_or_reaper_fails_closed_and_names_the_preserved_record() {
    let (place, host) = (Place::new(), FakeHost::new(Platform::Linux));
    host.set(|state| state.machine = None);
    let leases = Leases::new(host.clone());
    let lease_path = place.lease_path();
    let advice = |path: &str| {
        format!(
            " If OpenMausBot is not running on another computer or container that shares this folder, quit OpenMausBot, delete \"{path}\" and start again."
        )
    };
    let foreign = json!({ "version": 1, "pid": 999, "host": "other-host.example", "token": token(1), "createdAt": 1_000 });

    place.plant(&lease_path, &foreign);
    assert_eq!(
        refusal(acquire(&leases, &place)),
        format!(
            "This OpenMausBot data directory is already owned by a process on another machine. Lease record: \"{lease_path}\".{}",
            advice(&lease_path)
        )
    );
    assert_eq!(place.read(&lease_path), foreign);
    let described = leases.describe(&place.data_dir).expect("described");
    assert_eq!(
        (described.state, described.holder.map(|holder| holder.host)),
        (
            LeaseState::OtherMachine,
            Some("other-host.example".to_owned())
        )
    );

    std::fs::remove_file(&lease_path).expect("removed");
    let child_path = place.child_lease_path();
    place.plant(&child_path, &foreign);
    assert_eq!(
        refusal(acquire(&leases, &place)),
        format!(
            "This OpenMausBot data directory still has a delegated server on another machine. Delegated server lease: \"{child_path}\".{}",
            advice(&child_path)
        )
    );
    assert!(!std::path::Path::new(&lease_path).exists());

    std::fs::remove_file(&child_path).expect("removed");
    let reaper_path = format!("{lease_path}.reap-{}", token(1));
    place.plant(&lease_path, &json!({ "version": 1, "pid": 999, "host": "this-host.local", "token": token(1), "createdAt": 1_000 }));
    place.plant(&reaper_path, &json!({ "version": 1, "pid": 4711, "host": "other-host.example", "token": token(2), "createdAt": 2_000, "targetToken": token(1) }));
    assert_eq!(
        refusal(acquire(&leases, &place)),
        format!(
            "A stale OpenMausBot data-directory lease is being recovered on another machine. Recovery record: \"{reaper_path}\"."
        )
    );
}

#[test]
fn legacy_data_is_moved_before_lease_creation() {
    let (place, host) = (Place::new(), FakeHost::new(Platform::Darwin));
    let leases = Leases::new(host);
    let legacy = place.root.join("legacy");
    std::fs::create_dir_all(&legacy).expect("a legacy folder");
    std::fs::write(legacy.join("bots.json"), "[]").expect("legacy data");
    let fresh = place.root.join("fresh");
    let options = AcquireOptions {
        legacy_data_dir: Some(legacy.to_str().expect("path").to_owned()),
    };
    let lease = leases
        .acquire(fresh.to_str().expect("path"), &options)
        .expect("the lease");
    assert_eq!(
        std::fs::read_to_string(fresh.join("bots.json")).expect("moved"),
        "[]"
    );
    assert!(!legacy.exists());
    assert_eq!(lease.release().ok(), Some(true));
    // An existing data directory is never replaced by a legacy one.
    std::fs::create_dir_all(&legacy).expect("legacy again");
    let lease = leases
        .acquire(fresh.to_str().expect("path"), &options)
        .expect("the lease");
    assert!(legacy.exists());
    assert_eq!(lease.release().ok(), Some(true));
}

// ---- boot, namespace and machine identity --------------------------------------------------------

#[test]
fn a_lease_left_behind_by_an_earlier_boot_is_retired_even_though_its_pid_is_live() {
    let (place, host) = (Place::new(), FakeHost::new(Platform::Darwin));
    let leases = Leases::new(host.clone());
    place.plant(
        &place.lease_path(),
        &record_of(&host, json!({ "boot": OTHER_BOOT })),
    );
    assert_eq!(
        leases.describe(&place.data_dir).expect("described").state,
        LeaseState::Dead
    );
    let lease = acquire(&leases, &place).expect("retired");
    assert_eq!(lease.release().ok(), Some(true));

    // "a live owner from the current boot still blocks a second instance"
    place.plant(&place.lease_path(), &record_of(&host, json!({})));
    assert_eq!(
        leases.describe(&place.data_dir).expect("described").state,
        LeaseState::Alive
    );
    assert!(
        refusal(acquire(&leases, &place))
            .starts_with("OpenMausBot is already using this data directory (process 4711).")
    );

    // "a stale lease whose pid was recycled by a root-owned daemon no longer blocks startup": EPERM
    // reads as alive, and only the earlier boot proves the lease dead.
    host.set(|state| {
        state.alive.clear();
        state.not_permitted.insert(1);
    });
    place.plant(&place.lease_path(), &record_of(&host, json!({ "pid": 1 })));
    assert!(refusal(acquire(&leases, &place)).contains("(process 1)"));
    place.plant(
        &place.lease_path(),
        &record_of(&host, json!({ "pid": 1, "boot": OTHER_BOOT })),
    );
    assert!(acquire(&leases, &place).is_ok());
}

#[test]
fn a_lease_recorded_above_the_machines_current_uptime_is_retired() {
    let (place, host) = (Place::new(), FakeHost::new(Platform::Windows));
    let leases = Leases::new(host.clone());
    // No boot identity (Windows): only a recorded uptime beyond the current one proves an earlier boot.
    let record = |uptime: f64| json!({ "version": 1, "pid": 4711, "host": "this-host.local", "token": token(1), "createdAt": 1_000, "uptime": uptime });
    place.plant(&place.lease_path(), &record(3_600_000.0));
    assert!(refusal(acquire(&leases, &place)).contains("already using this data directory"));
    place.plant(&place.lease_path(), &record(3_600_001.0));
    let lease = acquire(&leases, &place).expect("retired");
    assert_eq!(place.read(&place.lease_path())["boot"], Value::Null);
    assert_eq!(lease.release().ok(), Some(true));
    // A liveness that cannot be told refuses, and reads as alive.
    host.set(|state| state.unverifiable.insert(77));
    place.plant(&place.lease_path(), &json!({ "version": 1, "pid": 77, "host": "this-host.local", "token": token(1), "createdAt": 1_000 }));
    assert_eq!(
        refusal(acquire(&leases, &place)),
        "OpenMausBot could not verify the data-directory lease owner; refusing to start."
    );
    assert_eq!(
        leases.describe(&place.data_dir).expect("described").state,
        LeaseState::Alive
    );
}

#[test]
fn a_lease_another_container_on_this_host_left_is_never_judged_by_this_containers_pids() {
    let (place, host) = (Place::new(), FakeHost::new(Platform::Linux));
    let leases = Leases::new(host.clone());
    let lease_path = place.lease_path();
    // The new container's server got the pid the dead one recorded.
    let planted = record_of(&host, json!({ "ns": "4026531837" }));
    place.plant(&lease_path, &planted);
    assert!(
        refusal(acquire(&leases, &place)).contains("already owned by a process on another machine")
    );
    assert_eq!(place.read(&lease_path), planted);
    assert_eq!(
        leases
            .clear_records_from_other_machines(&place.data_dir)
            .expect("cleared"),
        [Cleared {
            path: lease_path.clone(),
            host: "this-host.local".to_owned(),
            pid: 4711
        }]
    );
    let lease = acquire(&leases, &place).expect("free");
    // "a Linux record names its pid namespace and when its process started"
    let written = place.read(&lease_path);
    assert_eq!(
        (written["ns"].clone(), written["start"].clone()),
        (json!("4026531836"), json!(900))
    );
    assert_eq!(lease.release().ok(), Some(true));

    // "a lease this host left before a reboot is recovered whatever pid namespace wrote it"
    place.plant(
        &lease_path,
        &record_of(&host, json!({ "ns": "4026531837", "boot": OTHER_BOOT })),
    );
    assert!(
        acquire(&leases, &place)
            .expect("recovered")
            .release()
            .is_ok()
    );

    // "a pid this container reused for another process is not the lease's owner"
    place.plant(&lease_path, &record_of(&host, json!({ "start": 901 })));
    assert!(
        acquire(&leases, &place)
            .expect("a reused pid")
            .release()
            .is_ok()
    );
    place.plant(&lease_path, &record_of(&host, json!({ "start": 900 })));
    assert!(refusal(acquire(&leases, &place)).contains("already using this data directory"));
}

#[test]
fn a_containers_launcher_clears_the_lease_its_own_earlier_run_left_never_another_containers() {
    let (place, host) = (Place::new(), FakeHost::new(Platform::Linux));
    let leases = Leases::new(host.clone());
    let lease_path = place.lease_path();
    place.plant(
        &lease_path,
        &record_of(
            &host,
            json!({ "host": "this-host.local-another-container", "ns": "4026531837" }),
        ),
    );
    assert_eq!(
        leases
            .clear_records_from_earlier_run_of_this_container(&place.data_dir)
            .expect("nothing"),
        []
    );
    assert!(refusal(acquire(&leases, &place)).contains("another machine"));

    place.plant(
        &lease_path,
        &record_of(&host, json!({ "ns": "4026531837" })),
    );
    assert!(refusal(acquire(&leases, &place)).contains("another machine"));
    assert_eq!(
        leases
            .clear_records_from_earlier_run_of_this_container(&place.data_dir)
            .expect("cleared"),
        [Cleared {
            path: lease_path.clone(),
            host: "this-host.local".to_owned(),
            pid: 4711
        }]
    );
    let lease = acquire(&leases, &place).expect("free");
    // This run's own lease is live, and stays.
    assert_eq!(
        leases
            .clear_records_from_earlier_run_of_this_container(&place.data_dir)
            .expect("nothing"),
        []
    );
    assert!(refusal(acquire(&leases, &place)).contains("already using this data directory"));
    assert_eq!(lease.release().ok(), Some(true));
    // Outside a container (no pid namespace) there is no earlier run to clear.
    let mac = Leases::new(FakeHost::new(Platform::Darwin));
    place.plant(
        &lease_path,
        &record_of(&host, json!({ "ns": "4026531837" })),
    );
    assert_eq!(
        mac.clear_records_from_earlier_run_of_this_container(&place.data_dir)
            .expect("nothing"),
        []
    );
}

#[test]
fn this_machine_id_under_another_hostname_is_this_machine_on_macos_only() {
    for (platform, same) in [
        (Platform::Darwin, true),
        (Platform::Linux, false),
        (Platform::Windows, false),
    ] {
        let (place, host) = (Place::new(), FakeHost::new(platform));
        let leases = Leases::new(host.clone());
        // From an earlier boot, with a live pid and with a dead one.
        for pid in [999, 4711] {
            let boot = if platform == Platform::Windows {
                Value::Null
            } else {
                json!(OTHER_BOOT)
            };
            let planted = record_of(
                &host,
                json!({ "host": "Renamed-Host.lan", "boot": boot, "uptime": 7_200_000, "pid": pid }),
            );
            place.plant(&place.lease_path(), &planted);
            if same {
                let lease = acquire(&leases, &place).expect("this Mac's own lease");
                let written = place.read(&place.lease_path());
                assert_eq!(
                    (written["host"].clone(), written["machine"].clone()),
                    (json!("this-host.local"), json!(MACHINE))
                );
                assert_eq!(lease.release().ok(), Some(true));
            } else {
                assert!(
                    refusal(acquire(&leases, &place))
                        .contains("already owned by a process on another machine"),
                    "{platform:?}"
                );
                assert_eq!(place.read(&place.lease_path()), planted);
            }
        }
    }
    // "a live owner with this machine id under another hostname still blocks a second instance"
    let (place, host) = (Place::new(), FakeHost::new(Platform::Darwin));
    let leases = Leases::new(host.clone());
    place.plant(
        &place.lease_path(),
        &record_of(&host, json!({ "host": "Renamed-Host.lan" })),
    );
    assert!(refusal(acquire(&leases, &place)).contains("already using this data directory"));
    // "a lease with another machine id fails closed even under this hostname"
    place.plant(
        &place.lease_path(),
        &record_of(&host, json!({ "machine": OTHER_MACHINE, "pid": 999 })),
    );
    assert!(
        refusal(acquire(&leases, &place)).contains("already owned by a process on another machine")
    );
}

#[test]
fn an_older_builds_lease_under_another_hostname() {
    let older = |host: &FakeHost, overrides: Value| {
        let mut record = record_of(host, overrides);
        record.as_object_mut().expect("a record").remove("machine");
        record
    };
    // From an earlier boot: recovered on a Mac's local disk, refused elsewhere.
    for (platform, local, recovered) in [
        (Platform::Darwin, true, true),
        (Platform::Darwin, false, false),
        (Platform::Linux, true, false),
    ] {
        let (place, host) = (Place::new(), FakeHost::new(platform));
        host.set(|state| state.local_mac_volume = local);
        let leases = Leases::new(host.clone());
        place.plant(
            &place.lease_path(),
            &older(
                &host,
                json!({ "host": "Old-Name.local", "boot": OTHER_BOOT, "pid": 999 }),
            ),
        );
        assert_eq!(
            acquire(&leases, &place).is_ok(),
            recovered,
            "{platform:?} local={local}"
        );
        // Clearing a single-machine volume never presumes it: with no folder to judge, it is another machine's.
        if !recovered {
            assert_eq!(
                leases
                    .clear_records_from_other_machines(&place.data_dir)
                    .expect("cleared")
                    .len(),
                1
            );
        }
    }
    // "…from this boot under another hostname is judged by its pid"
    let (place, host) = (Place::new(), FakeHost::new(Platform::Darwin));
    let leases = Leases::new(host.clone());
    place.plant(
        &place.lease_path(),
        &older(&host, json!({ "host": "Old-Name.local" })),
    );
    assert!(refusal(acquire(&leases, &place)).contains("already using this data directory"));
    place.plant(
        &place.lease_path(),
        &older(&host, json!({ "host": "Old-Name.local", "pid": 999 })),
    );
    assert!(acquire(&leases, &place).is_ok());
    // "a lease under another name from another boot still fails closed" when the record has no boot at all.
    let (place, host) = (Place::new(), FakeHost::new(Platform::Darwin));
    host.set(|state| state.local_mac_volume = true);
    let leases = Leases::new(host);
    place.plant(&place.lease_path(), &json!({ "version": 1, "pid": 999, "host": "Old-Name.local", "token": token(1), "createdAt": 1_000 }));
    assert!(refusal(acquire(&leases, &place)).contains("delete"));
}

// ---- electron/data-dir-lease-windows.node-test.mjs -----------------------------------------------

#[test]
fn windows_owners_are_judged_by_the_process_list_and_their_creation_time() {
    let (place, host) = (Place::new(), FakeHost::new(Platform::Windows));
    let leases = Leases::new(host.clone());
    let owner = |pid: u32| json!({ "version": 1, "pid": pid, "host": "this-host.local", "token": fresh_token(), "createdAt": 1_000_000, "boot": null, "uptime": 1_000 });
    let outcome = |leases: &Leases, place: &Place| {
        acquire(leases, place).map(|lease| lease.release().is_ok())
    };

    // "an exited Windows lease owner that still answers EPERM is retired, not served forever"
    host.set(|state| {
        state.not_permitted.insert(300);
        state.windows_listed.insert(300, false);
    });
    place.plant(&place.lease_path(), &owner(300));
    assert_eq!(outcome(&leases, &place).ok(), Some(true));
    // "a Windows owner this account cannot signal but that still runs keeps blocking startup"
    host.set(|state| state.windows_listed.insert(300, true));
    place.plant(&place.lease_path(), &owner(300));
    assert!(outcome(&leases, &place).is_err());
    // "a Windows owner that can be neither signalled nor listed still fails closed"
    host.set(|state| state.windows_listed.remove(&300));
    assert!(outcome(&leases, &place).is_err());

    // "a live but unrelated Windows pid reused within the same boot is treated as stale"
    host.set(|state| {
        state.alive.insert(400);
        state.windows_created.insert(400, 1_000_000.0 + 600_000.0);
    });
    place.plant(&place.lease_path(), &owner(400));
    assert_eq!(outcome(&leases, &place).ok(), Some(true));
    // "a live Windows owner Windows says started a moment after its lease's clock still blocks startup"
    host.set(|state| state.windows_created.insert(400, 1_000_000.0 + 4_999.0));
    place.plant(&place.lease_path(), &owner(400));
    assert!(outcome(&leases, &place).is_err());
    // An unknown creation time counts as the owner's.
    host.set(|state| state.windows_created.remove(&400));
    assert!(outcome(&leases, &place).is_err());
}

// ---- clearing ------------------------------------------------------------------------------------

#[test]
fn on_request_the_records_another_machine_left_are_cleared_and_their_holder_named() {
    let (place, host) = (Place::new(), FakeHost::new(Platform::Linux));
    host.set(|state| state.machine = None);
    let leases = Leases::new(host.clone());
    let lease_path = place.lease_path();
    let foreign = |n: u64, extra: Value| {
        let mut record = json!({ "version": 1, "pid": 100 + n, "host": "other-host.example", "token": token(n), "createdAt": 1_000 });
        for (key, value) in extra.as_object().expect("extra") {
            record[key] = value.clone();
        }
        record
    };
    let reaper_path = format!("{lease_path}.reap-{}", token(1));
    place.plant(&lease_path, &foreign(1, json!({})));
    place.plant(&place.child_lease_path(), &foreign(2, json!({})));
    place.plant(
        &reaper_path,
        &foreign(3, json!({ "targetToken": token(1) })),
    );
    std::fs::write(format!("{}/bots.json", place.data_dir), "[]").expect("other files stay");
    assert_eq!(
        leases
            .clear_records_from_other_machines(&place.data_dir)
            .expect("cleared"),
        [
            Cleared {
                path: lease_path.clone(),
                host: "other-host.example".to_owned(),
                pid: 101
            },
            Cleared {
                path: place.child_lease_path(),
                host: "other-host.example".to_owned(),
                pid: 102
            },
            Cleared {
                path: reaper_path,
                host: "other-host.example".to_owned(),
                pid: 103
            },
        ]
    );
    assert!(acquire(&leases, &place).expect("free").release().is_ok());
    assert!(std::path::Path::new(&format!("{}/bots.json", place.data_dir)).exists());

    // "clearing never touches this machine's records"
    place.plant(&lease_path, &record_of(&host, json!({})));
    assert_eq!(
        leases
            .clear_records_from_other_machines(&place.data_dir)
            .expect("nothing"),
        []
    );
    assert!(refusal(acquire(&leases, &place)).contains("already using this data directory"));
    place.plant(&lease_path, &record_of(&host, json!({ "pid": 999 })));
    assert_eq!(
        leases
            .clear_records_from_other_machines(&place.data_dir)
            .expect("nothing"),
        []
    );
    assert!(acquire(&leases, &place).is_ok());
    // A directory that is not there has nothing to clear.
    assert_eq!(
        leases
            .clear_records_from_other_machines(&format!("{}/missing", place.data_dir))
            .expect("nothing"),
        []
    );
}

#[test]
fn describing_never_changes_a_file() {
    let (place, host) = (Place::new(), FakeHost::new(Platform::Darwin));
    let leases = Leases::new(host.clone());
    let none = leases.describe(&place.data_dir).expect("described");
    assert_eq!(
        (none.state.as_str(), none.path.as_str(), none.holder),
        ("none", place.lease_path().as_str(), None)
    );
    place.plant(
        &place.lease_path(),
        &record_of(&host, json!({ "pid": 999, "createdAt": 1234.5 })),
    );
    let before = std::fs::read_to_string(place.lease_path()).expect("the record");
    let dead = leases
        .describe(&format!("{}/", place.data_dir))
        .expect("described");
    assert_eq!(dead.state, LeaseState::Dead);
    assert_eq!(dead.path, place.lease_path());
    let holder = dead.holder.expect("a holder");
    assert_eq!(
        (holder.pid, holder.host.as_str(), holder.created_at),
        (999, "this-host.local", 1234.5)
    );
    assert_eq!(
        std::fs::read_to_string(place.lease_path()).expect("the record"),
        before
    );
    assert_eq!(
        std::fs::read_dir(&place.data_dir).expect("entries").count(),
        1
    );
    assert_eq!(
        leases.describe("  ").expect_err("no name").message(),
        "OpenMausBot cannot lease an invalid data directory."
    );
}

// ---- exclusion -----------------------------------------------------------------------------------

/// "boot identity does not weaken exclusion: only one of many live racers wins"
#[test]
fn only_one_of_many_live_racers_wins() {
    let place = Place::new();
    let data_dir = place.data_dir.clone();
    // A dead owner's lease to recover, so the racers also race for the recovery.
    let seed = FakeHost::new(Platform::Darwin);
    place.plant(
        &place.lease_path(),
        &record_of(&seed, json!({ "pid": 999 })),
    );
    let racers: Vec<_> = (0..12_u32)
        .map(|n| {
            let data_dir = data_dir.clone();
            std::thread::spawn(move || {
                let host = FakeHost::new(Platform::Darwin);
                host.set(|state| {
                    state.pid = 7000 + n;
                    state.alive = (7000..7012).collect();
                });
                // Tokens must differ between racers, as random ones do.
                host.tokens
                    .store(u64::from(n) * 1_000 + 1, Ordering::SeqCst);
                Leases::new(host)
                    .acquire(&data_dir, &AcquireOptions::default())
                    .map(|lease| lease.owner_pid())
            })
        })
        .collect();
    let outcomes: Vec<_> = racers
        .into_iter()
        .map(|racer| racer.join().expect("a racer"))
        .collect();
    let winners: Vec<u32> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().ok().copied())
        .collect();
    assert_eq!(winners.len(), 1, "{outcomes:?}");
    assert_eq!(place.read(&place.lease_path())["pid"], json!(winners[0]));
    for outcome in outcomes.iter().filter_map(|outcome| outcome.as_ref().err()) {
        let message = outcome.message();
        assert!(
            message.contains("already using this data directory")
                || message.contains("already being recovered"),
            "{message}"
        );
    }
    // No candidate file survives the race.
    let leftovers: Vec<String> = std::fs::read_dir(&data_dir)
        .expect("entries")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.contains(".candidate-"))
        .collect();
    assert_eq!(leftovers, Vec::<String>::new());
}
