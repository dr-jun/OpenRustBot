//! What the comparison beside the original (`scripts/sessions-diff.sh`) cannot show: the order the
//! randomness is drawn in, what never reaches the file, and the two places a Rust string cannot hold
//! what a JavaScript string holds.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use auth_rs::{
    Exchange, ExchangeResult, Issue, OpenPairing, Options, Scope, SessionRegistry, sha256_hex,
};

const START: f64 = 1_790_000_000_000.0;
static FOLDERS: AtomicU64 = AtomicU64::new(0);

fn folder() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "orb-auth-{}-{}",
        std::process::id(),
        FOLDERS.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// A registry on `dir/data/sessions.json` whose clock stands at `START` and whose randomness is the
/// bytes 0, 1, 2, … in the order they are asked for.
fn options(dir: &std::path::Path) -> Options {
    let mut options = Options::new(dir.join("data/sessions.json").to_string_lossy());
    options.now = Box::new(|| START);
    let mut next = 0_u8;
    options.entropy = Box::new(move |bytes| {
        for byte in bytes {
            *byte = next;
            next = next.wrapping_add(1);
        }
        Ok(())
    });
    options
}

fn exchange(registry: &mut SessionRegistry, code: &str, label: &str) -> ExchangeResult {
    registry
        .exchange(&Exchange {
            code: code.to_owned(),
            label: label.to_owned(),
            source: "203.0.113.7".to_owned(),
            ..Exchange::default()
        })
        .expect("an answer")
}

fn token_of(result: ExchangeResult) -> String {
    match result {
        ExchangeResult::Opened { token, .. } => token,
        ExchangeResult::Refused { code, .. } => panic!("refused: {code}"),
    }
}

#[test]
fn the_randomness_is_drawn_in_the_originals_order() {
    let dir = folder();
    let mut registry = SessionRegistry::open(options(&dir)).expect("a registry");
    let opened = registry
        .open_pairing(OpenPairing::default())
        .expect("a pairing");
    // 12 bytes for the code, each the index of its symbol; 32 for the credential; 16 for the id.
    assert_eq!(opened.code, "23456789ABCD");
    assert_eq!(
        opened.credential,
        "omb_pair_DA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKis"
    );
    assert_eq!(opened.id, "2c2d2e2f-3031-4233-b435-363738393a3b");
    // Then 32 for the token and 16 for the session's id.
    let ExchangeResult::Opened { token, session } = exchange(&mut registry, &opened.code, "Phone")
    else {
        panic!("the code did not open a session");
    };
    assert_eq!(
        token,
        "omb_sess_PD0-P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWls"
    );
    assert_eq!(session.id, "5c5d5e5f-6061-4263-a465-666768696a6b");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn only_the_digest_of_a_token_reaches_the_file() {
    let dir = folder();
    let file = dir.join("data/sessions.json");
    let marker = dir.join("data/sessions.json.open");
    let mut registry = SessionRegistry::open(options(&dir)).expect("a registry");
    assert!(marker.exists() && !file.exists());
    let opened = registry
        .open_pairing(OpenPairing::default())
        .expect("a pairing");
    let token = token_of(exchange(&mut registry, &opened.credential, "Phone"));
    let text = std::fs::read_to_string(&file).expect("sessions.json");
    assert!(text.contains(&sha256_hex(&token)));
    for secret in [&token, &opened.code, &opened.credential] {
        assert!(!text.contains(secret.as_str()));
    }
    assert!(!text.contains(&sha256_hex(&opened.code)));
    registry.close().expect("a clean stop");
    assert!(!marker.exists());

    let mut again = SessionRegistry::open(options(&dir)).expect("a registry");
    let record = again
        .authenticate(Some(&token))
        .expect("an answer")
        .expect("the session");
    assert_eq!(record.label, "Phone");
    assert_eq!(
        again
            .authenticate(Some("omb_sess_wrong"))
            .expect("an answer"),
        None
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unclean_stop_restores_no_session_that_has_an_account() {
    let dir = folder();
    let listed = |mut options: Options| {
        options.email_scopes = Some(Arc::new(|_| Ok(Some(vec![Scope::Admin, Scope::Client]))));
        options
    };
    let mut registry = SessionRegistry::open(listed(options(&dir))).expect("a registry");
    let opened = registry
        .open_pairing(OpenPairing::default())
        .expect("a pairing");
    let device = token_of(exchange(&mut registry, &opened.code, "Phone"));
    let account = registry
        .issue(Issue {
            label: "Laptop".to_owned(),
            scopes: vec![Scope::Admin, Scope::Client],
            email: Some("a@example.com".to_owned()),
            ..Issue::default()
        })
        .expect("a session")
        .token;
    drop(registry); // the server stopped without closing: the open marker stays

    let mut again = SessionRegistry::open(listed(options(&dir))).expect("a registry");
    assert!(
        again
            .authenticate(Some(&device))
            .expect("an answer")
            .is_some()
    );
    assert_eq!(again.authenticate(Some(&account)).expect("an answer"), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn half_of_a_surrogate_pair_stored_by_the_original_does_not_lose_the_sessions() {
    // The original cuts a label at 80 UTF-16 units, which can leave half of a pair, and writes it
    // `\ud83d`. Read here as U+FFFD: the label differs by that one character, and the session is kept.
    let dir = folder();
    std::fs::create_dir_all(dir.join("data")).expect("a folder");
    let token = "omb_sess_known";
    std::fs::write(
        dir.join("data/sessions.json"),
        format!(
            r#"{{"version":1,"sessions":[{{"id":"one","tokenHash":"{}","label":"cut \ud83d","scopes":["admin"],"createdAt":1,"lastSeenAt":1,"expiresAt":{}}}]}}"#,
            sha256_hex(token),
            START + 1.0
        ),
    )
    .expect("sessions.json");
    let mut registry = SessionRegistry::open(options(&dir)).expect("a registry");
    let record = registry
        .authenticate(Some(token))
        .expect("an answer")
        .expect("the session");
    assert_eq!(record.label, "cut \u{fffd}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_label_cut_inside_a_pair_ends_in_the_replacement_character() {
    let dir = folder();
    let mut registry = SessionRegistry::open(options(&dir)).expect("a registry");
    let opened = registry
        .open_pairing(OpenPairing::default())
        .expect("a pairing");
    let ExchangeResult::Opened { session, .. } = exchange(
        &mut registry,
        &opened.code,
        &format!("{}😀", "a".repeat(79)),
    ) else {
        panic!("the code did not open a session");
    };
    assert_eq!(session.label, format!("{}\u{fffd}", "a".repeat(79)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_listener_hears_until_it_is_stopped() {
    let dir = folder();
    let mut registry = SessionRegistry::open(options(&dir)).expect("a registry");
    let heard = Arc::new(Mutex::new(Vec::new()));
    let (issued, revoked) = (heard.clone(), heard.clone());
    let on_issued = registry.on_session_issued(Box::new(move |record| {
        issued
            .lock()
            .expect("a list")
            .push(format!("issued {}", record.label));
    }));
    registry.on_session_revoked(Box::new(move |_| {
        revoked.lock().expect("a list").push("revoked".to_owned());
    }));
    let issue = |registry: &mut SessionRegistry, label: &str| {
        registry
            .issue(Issue {
                label: label.to_owned(),
                scopes: vec![Scope::Admin],
                ..Issue::default()
            })
            .expect("a session")
            .session
            .id
    };
    let first = issue(&mut registry, "One");
    registry.stop_listening(on_issued);
    issue(&mut registry, "Two");
    assert!(registry.revoke(&first).expect("an answer"));
    assert_eq!(*heard.lock().expect("a list"), ["issued One", "revoked"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_registry_can_be_kept_behind_a_lock_by_a_server() {
    fn sendable<T: Send>() {}
    sendable::<SessionRegistry>();
}
