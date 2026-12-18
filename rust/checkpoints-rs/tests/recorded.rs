//! The pure parts of the port against what the original answered for the same inputs
//! (`tests/data/checkpoints-cases.json`, written by `scripts/record-checkpoints.mjs` from
//! `server/checkpoints.ts` and `server/job-slots.ts` of OpenMausBot v0.1.177).

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use checkpoints_rs::exec::{ExecError, git_failure};
use checkpoints_rs::{path, pure};
use serde_json::{Value, json};

fn recorded() -> Value {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data")
        .join("checkpoints-cases.json");
    serde_json::from_str(&std::fs::read_to_string(file).expect("checkpoints-cases.json"))
        .expect("valid JSON")
}

fn cases<'a>(data: &'a Value, name: &str) -> &'a Vec<Value> {
    let found = data[name].as_array().unwrap_or_else(|| panic!("{name}"));
    assert!(!found.is_empty(), "{name} has no cases");
    found
}

fn text(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("a string: {value}"))
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("a list: {value}"))
        .iter()
        .map(|item| text(item).to_owned())
        .collect()
}

/// The recorded files, made again under a folder of this test's own.
struct Fixture {
    _folder: tempfile::TempDir,
    root: String,
}

impl Fixture {
    fn make(data: &Value) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let folder = tempfile::tempdir().expect("temp folder");
        let root = std::fs::canonicalize(folder.path())
            .expect("real path")
            .join("root")
            .to_string_lossy()
            .into_owned();
        std::fs::create_dir(&root).expect("root");
        let fixture = Self {
            _folder: folder,
            root,
        };
        for entry in cases(data, "fixture") {
            let at = Path::new(&fixture.root).join(text(&entry[1]));
            if let Some(parent) = at.parent() {
                std::fs::create_dir_all(parent).expect("parent");
            }
            match text(&entry[0]) {
                "dir" => std::fs::create_dir_all(&at).expect("dir"),
                "link" => {
                    std::os::unix::fs::symlink(fixture.real(text(&entry[2])), &at).expect("link")
                }
                _ => {
                    let hex = text(&entry[2]);
                    let bytes: Vec<u8> = (0..hex.len() / 2)
                        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex"))
                        .collect();
                    std::fs::write(&at, bytes).expect("file");
                    if let Some(mode) = entry[3].as_u64() {
                        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(mode as u32))
                            .expect("mode");
                    }
                }
            }
        }
        fixture
    }

    fn real(&self, recorded: &str) -> String {
        recorded.replace("{ROOT}", &self.root)
    }

    fn told(&self, real: &str) -> String {
        real.replace(&self.root, "{ROOT}")
    }
}

#[test]
fn constants_are_the_originals() {
    let data = recorded();
    let c = &data["constants"];
    assert_eq!(pure::EXCLUDES, text(&c["EXCLUDES"]));
    assert_eq!(pure::GITCONFIG, text(&c["GITCONFIG"]));
    assert_eq!(json!(pure::GIT_TIMEOUT_MS), c["GIT_TIMEOUT_MS"]);
    assert_eq!(json!(pure::GC_EVERY_COMMITS), c["GC_EVERY_COMMITS"]);
    assert_eq!(json!(pure::FAILURES_BEFORE_OFF), c["FAILURES_BEFORE_OFF"]);
    assert_eq!(json!(pure::GC_LOOSE_OBJECTS as u64), c["GC_LOOSE_OBJECTS"]);
    assert_eq!(json!(pure::GC_NEW_DATA_KIB as u64), c["GC_NEW_DATA_KIB"]);
    assert_eq!(json!(pure::STALE_LOCK_MS as u64), c["STALE_LOCK_MS"]);
    assert_eq!(json!(pure::SHORT_LOCKS), c["SHORT_LOCKS"]);
    assert_eq!(json!(pure::LIVE_REFS), c["LIVE_REFS"]);
    assert_eq!(json!(pure::INDEX_POINTER), c["INDEX_POINTER"]);
    assert_eq!(json!(pure::COLLECTING), c["COLLECTING"]);
    assert_eq!(json!(pure::CACHE_TAG), c["CACHE_TAG"]);
    assert_eq!(json!(pure::TAG_LISTING), c["TAG_LISTING"]);
    assert_eq!(json!(pure::STAGED_LISTING), c["STAGED_LISTING"]);
    assert_eq!(json!(pure::IGNORED_LISTING), c["IGNORED_LISTING"]);
    let whole: serde_json::Map<String, Value> = pure::WHOLE_PROJECT
        .iter()
        .map(|(name, value)| ((*name).to_owned(), json!(value)))
        .collect();
    assert_eq!(Value::Object(whole), c["WHOLE_PROJECT"]);
    // With no OMB_CHECKPOINT_GIT_MAX, as the recording ran.
    assert_eq!(
        json!(checkpoints_rs::slot_limit(None, 4)),
        c["checkpointGitSlots"]
    );
    assert_eq!(
        path::join(&["/omb-record-data", "checkpoints"]),
        text(&c["CHECKPOINTS_DIR"])
    );
}

#[test]
fn paths_are_nodes() {
    let data = recorded();
    let p = &data["pathCases"];
    for case in cases(p, "resolve") {
        let args = strings(&case["args"]);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        assert_eq!(path::resolve(&args), text(&case["out"]), "resolve {args:?}");
    }
    for case in cases(p, "join") {
        let args = strings(&case["args"]);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        assert_eq!(path::join(&args), text(&case["out"]), "join {args:?}");
    }
    for case in cases(p, "dirname") {
        assert_eq!(
            path::dirname(text(&case["arg"])),
            text(&case["out"]),
            "dirname {case}"
        );
    }
    for case in cases(p, "normalize") {
        assert_eq!(
            path::normalize(text(&case["arg"])),
            text(&case["out"]),
            "normalize {case}"
        );
    }
    for case in cases(p, "isAbsolute") {
        assert_eq!(
            json!(path::is_absolute(text(&case["arg"]))),
            case["out"],
            "{case}"
        );
    }
}

#[test]
fn names_are_the_originals() {
    let data = recorded();
    for case in cases(&data, "shadowDirCases") {
        assert_eq!(
            pure::shadow_dir(
                "/omb-record-data/checkpoints",
                text(&case["bot"]),
                text(&case["cwd"])
            ),
            text(&case["out"]),
            "{case}"
        );
        assert!(pure::plain_bot_id(text(&case["bot"])));
    }
    for case in cases(&data, "liveRefCases") {
        assert_eq!(
            pure::live_ref(text(&case["pin"])),
            text(&case["out"]),
            "{case}"
        );
    }
    for case in cases(&data, "commitHashCases") {
        assert_eq!(
            json!(pure::is_commit_hash(text(&case["text"]))),
            case["out"],
            "{case}"
        );
    }
    for case in cases(&data, "indexNameCases") {
        assert_eq!(
            json!(pure::is_index_name(text(&case["text"]))),
            case["out"],
            "{case}"
        );
    }
}

#[test]
fn a_bot_id_names_one_folder() {
    for bad in ["", ".", "..", "../x", "a/b", "/abs", "a/../../b", "a\0b"] {
        assert!(!pure::plain_bot_id(bad), "{bad:?}");
    }
}

#[test]
fn git_environment_is_the_originals() {
    let data = recorded();
    let base: Vec<(OsString, OsString)> = data["baseEnv"]
        .as_object()
        .expect("baseEnv")
        .iter()
        .map(|(name, value)| (name.into(), text(value).into()))
        .collect();
    for case in cases(&data, "gitEnvCases") {
        let env = pure::git_env(
            base.clone(),
            text(&case["shadow"]),
            text(&case["cwd"]),
            "index",
        );
        let ours: std::collections::BTreeMap<String, String> = env
            .iter()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect();
        let theirs: std::collections::BTreeMap<String, String> = case["out"]
            .as_object()
            .expect("out")
            .iter()
            .map(|(name, value)| (name.clone(), text(value).to_owned()))
            .collect();
        assert_eq!(ours, theirs, "{}", case["shadow"]);
        assert!(ours.keys().filter(|name| name.starts_with("GIT_")).count() == 9);
    }
}

#[test]
fn git_failures_are_told_as_the_original_tells_them() {
    let data = recorded();
    for case in cases(&data, "failureCases") {
        let err = ExecError {
            killed: case["err"]["killed"].as_bool().unwrap_or(false),
            name: text(&case["err"]["name"]).to_owned(),
            message: text(&case["err"]["message"]).to_owned(),
        };
        let failure = git_failure(
            text(&case["command"]),
            &err,
            text(&case["stderr"]),
            text(&case["signal"]) == "aborted",
            Duration::from_millis(pure::GIT_TIMEOUT_MS),
        );
        assert_eq!(json!(failure.timeout), case["out"]["timeout"], "{case}");
        // A surrogate pair cut in half by the original's slice cannot be held here: the half is dropped.
        let theirs = text(&case["out"]["message"]).trim_end_matches('\u{fffd}');
        assert_eq!(failure.message, theirs, "{case}");
    }
}

#[test]
fn slot_limits_are_the_originals() {
    let data = recorded();
    for case in cases(&data, "slotLimitCases") {
        assert_eq!(
            json!(checkpoints_rs::slot_limit(case["raw"].as_str(), 4)),
            case["out"],
            "{case}"
        );
    }
}

#[test]
fn head_is_read_as_the_original_reads_it() {
    let data = recorded();
    for case in cases(&data, "headCases") {
        let ours = match pure::parse_head(text(&case["canned"])) {
            Ok(head) => {
                json!({ "head": { "hash": head.hash, "tree": head.tree, "base": head.base } })
            }
            Err(failure) => json!({ "error": failure.message }),
        };
        assert_eq!(ours, case["out"], "{}", case["canned"]);
    }
}

#[test]
fn folders_are_refused_as_the_original_refuses_them() {
    let data = recorded();
    let fixture = Fixture::make(&data);
    let home = fixture.real("{ROOT}/home");
    for case in cases(&data, "refusalCases") {
        let ours = checkpoints_rs::refusal_reason_at(&fixture.real(text(&case["cwd"])), &home);
        assert_eq!(json!(ours), case["out"], "{}", case["cwd"]);
    }
}

#[test]
fn real_paths_are_nodes() {
    let data = recorded();
    if data["platform"]
        != json!(if cfg!(target_os = "macos") {
            "darwin"
        } else {
            "linux"
        })
    {
        return;
    }
    let fixture = Fixture::make(&data);
    let insensitive = Path::new(&fixture.real("{ROOT}/WORK/PROJ")).exists();
    if json!(insensitive) != data["caseInsensitive"] {
        return;
    }
    for case in cases(&data, "realpathCases") {
        let arg = fixture.real(text(&case["arg"]));
        for (name, ours) in [
            ("js", path::realpath_js(&arg)),
            ("native", path::realpath_native(&arg)),
        ] {
            match (ours, &case[name]) {
                (Ok(ours), Value::String(theirs)) => {
                    assert_eq!(&fixture.told(&ours), theirs, "{name} {arg}")
                }
                (Err(_), Value::Object(_)) => {}
                (ours, theirs) => panic!("{name} {arg}: {ours:?} against {theirs}"),
            }
        }
    }
}

#[test]
fn cache_folders_are_found_as_the_original_finds_them() {
    let data = recorded();
    let fixture = Fixture::make(&data);
    for case in cases(&data, "cacheTaggedCases") {
        let ours = checkpoints_rs::cache_tagged(
            &fixture.real(text(&case["cwd"])),
            text(&case["directory"]),
        );
        assert_eq!(json!(ours), case["out"], "{}", case["directory"]);
    }
    for case in cases(&data, "cacheDirsCases") {
        let ours = checkpoints_rs::cache_dirs_in(
            &fixture.real(text(&case["cwd"])),
            text(&case["listing"]),
        );
        assert_eq!(json!(ours), case["out"], "{}", case["listing"]);
    }
}

#[test]
fn the_exclude_file_escapes_what_git_reads_as_a_pattern() {
    // Recorded through the shadow's exclude file by scripts/checkpoints-diff.sh; here, the rule itself.
    assert_eq!(
        pure::exclude_line("sp ace #x!/[c]*?/"),
        "/sp\\ ace\\ \\#x\\!/\\[c\\]\\*\\?/"
    );
    assert_eq!(pure::exclude_line("back\\slash/"), "/back\\\\slash/");
    assert_eq!(pure::exclude_file("A\n", &[]), "A\n\n");
    assert_eq!(
        pure::exclude_file("A\n", &["x/".to_owned(), "y z/".to_owned()]),
        "A\n/x/\n/y\\ z/\n"
    );
}

#[test]
fn case_renames_are_seen_as_the_original_sees_them() {
    let data = recorded();
    let fixture = Fixture::make(&data);
    for case in cases(&data, "caseRenamedCases") {
        let ours = checkpoints_rs::case_renamed(
            &fixture.real(text(&case["cwd"])),
            &strings(&case["paths"]),
        );
        assert_eq!(json!(ours), case["out"], "{}", case["paths"]);
    }
}

#[test]
fn the_index_is_rebuilt_when_the_original_rebuilds_it() {
    let data = recorded();
    let fixture = Fixture::make(&data);
    for case in cases(&data, "rebuildCases") {
        if case["platform"]
            != json!(if cfg!(target_os = "macos") {
                "darwin"
            } else {
                "linux"
            })
        {
            continue;
        }
        let ours = checkpoints_rs::index_needs_rebuild(
            &fixture.real(text(&case["cwd"])),
            case["staged"].as_str(),
            case["ignored"].as_str(),
        );
        assert_eq!(json!(ours), case["out"], "{case}");
    }
}

#[test]
fn index_checksums_and_names_are_the_originals() {
    let data = recorded();
    let fixture = Fixture::make(&data);
    for case in cases(&data, "checksumCases") {
        let ours = checkpoints_rs::index_checksum(&fixture.real(text(&case["file"])));
        assert_eq!(json!(ours), case["out"], "{}", case["file"]);
    }
    for case in cases(&data, "pointerCases") {
        let pointer = fixture.real(text(&case["shadow"])) + "/.git/omb-index";
        let content = std::fs::read(pointer)
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        assert_eq!(content.as_deref(), case["content"].as_str());
        assert_eq!(
            pure::index_name_from(content.as_deref()),
            text(&case["out"]),
            "{case}"
        );
    }
}
