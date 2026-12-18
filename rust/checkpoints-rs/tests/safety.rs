//! What must hold whatever the folder holds: the work folder and the user's own `.git` are never
//! written, nothing is made or removed outside the checkpoints folder, and a folder moves through
//! the states the crate's table names. Real git, in temp folders only.

use std::collections::BTreeMap;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use checkpoints_rs::{Checkpoints, FAILURES_BEFORE_OFF, Options, StopSignal, refusal_reason};

struct Scene {
    _folder: tempfile::TempDir,
    root: String,
    checkpoints: Checkpoints,
    warnings: Arc<Mutex<Vec<String>>>,
}

impl Scene {
    fn new() -> Self {
        let folder = tempfile::tempdir().expect("temp folder");
        let root = std::fs::canonicalize(folder.path())
            .expect("real path")
            .to_string_lossy()
            .into_owned();
        for dir in ["data", "work/proj/src", "outside"] {
            std::fs::create_dir_all(format!("{root}/{dir}")).expect("dir");
        }
        std::fs::write(format!("{root}/work/proj/src/a.txt"), "a\n").expect("file");
        std::fs::write(format!("{root}/work/proj/key.pem"), "never\n").expect("file");
        std::fs::write(format!("{root}/outside/keep.txt"), "keep\n").expect("file");
        let warnings: Arc<Mutex<Vec<String>>> = Arc::default();
        let mut options = Options::new(&format!("{root}/data"));
        let sink = warnings.clone();
        options.warn = Arc::new(move |line| sink.lock().unwrap().push(line.to_owned()));
        Self {
            _folder: folder,
            checkpoints: Checkpoints::with_options(options),
            root,
            warnings,
        }
    }

    fn work(&self) -> String {
        format!("{}/work/proj", self.root)
    }

    /// The user's own repository in the work folder, with a hook that would leave a mark.
    fn user_repo(&self) {
        let work = self.work();
        let git = |args: &[&str]| {
            let done = Command::new("git")
                .args(args)
                .current_dir(&work)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_AUTHOR_NAME", "User")
                .env("GIT_AUTHOR_EMAIL", "user@example.com")
                .env("GIT_COMMITTER_NAME", "User")
                .env("GIT_COMMITTER_EMAIL", "user@example.com")
                .output()
                .expect("git");
            assert!(
                done.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
        };
        git(&["init", "--quiet", "--initial-branch=main"]);
        git(&["add", "src/a.txt"]);
        git(&["commit", "--quiet", "-m", "user commit"]);
        let hook = format!("{work}/.git/hooks/pre-commit");
        std::fs::create_dir_all(format!("{work}/.git/hooks")).expect("hooks");
        std::fs::write(
            &hook,
            format!("#!/bin/sh\necho ran > '{}/outside/hook-ran'\n", self.root),
        )
        .expect("hook");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("mode");
    }

    fn shadow_git(&self, shadow: &str, args: &[&str]) -> String {
        let done = Command::new("git")
            .args(args)
            .current_dir(&self.root)
            .env("GIT_DIR", format!("{shadow}/.git"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .expect("git");
        String::from_utf8_lossy(&done.stdout).into_owned()
    }
}

/// Every entry under `root`: kind, mode, size, modification time and content.
fn state(root: &str) -> BTreeMap<String, String> {
    fn walk(dir: &Path, root: &Path, found: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).expect("read_dir") {
            let at = entry.expect("entry").path();
            let stat = std::fs::symlink_metadata(&at).expect("lstat");
            let content = if stat.is_file() {
                format!("{:?}", std::fs::read(&at).expect("read"))
            } else if stat.file_type().is_symlink() {
                format!("{:?}", std::fs::read_link(&at).expect("readlink"))
            } else {
                String::new()
            };
            found.insert(
                at.strip_prefix(root)
                    .expect("under root")
                    .to_string_lossy()
                    .into_owned(),
                format!(
                    "{:o} {} {}.{} {content}",
                    stat.mode(),
                    stat.len(),
                    stat.mtime(),
                    stat.mtime_nsec()
                ),
            );
            if stat.is_dir() {
                walk(&at, root, found);
            }
        }
    }
    let mut found = BTreeMap::new();
    walk(Path::new(root), Path::new(root), &mut found);
    found
}

fn mode(path: &str) -> u32 {
    std::fs::symlink_metadata(path).expect("lstat").mode() & 0o7777
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_work_folder_and_the_users_git_stay_byte_identical() {
    let scene = Scene::new();
    scene.user_repo();
    let work = scene.work();
    let before = state(&work);
    assert!(before.keys().any(|path| path.starts_with(".git/objects/")));
    let c = &scene.checkpoints;
    let first = c
        .snapshot("bot", &work, "turn 1", None, Some("p1"))
        .await
        .expect("snapshot");
    assert!(c.prime("bot", &work, None).await);
    let diff = c
        .diff_working_tree("bot", &work, &first, None)
        .await
        .expect("diff");
    assert!(diff.changed.is_empty() && diff.added.is_empty() && diff.deleted.is_empty());
    c.release("bot", &work, "p1").await;
    c.quiet("bot").await;
    assert_eq!(state(&work), before, "a call wrote in the work folder");
    assert!(
        !Path::new(&format!("{}/outside/hook-ran", scene.root)).exists(),
        "a user hook ran"
    );
    // The shadow holds the folder without the user's .git and without what is excluded.
    let status = c.folder_status("bot", &work).expect("status");
    let tree = scene.shadow_git(&status.shadow, &["ls-tree", "-r", "--name-only", "HEAD"]);
    assert_eq!(tree, "src/a.txt\n");
    assert!(scene.warnings.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_moves_through_the_states_and_what_is_written_is_private() {
    let scene = Scene::new();
    let work = scene.work();
    let c = &scene.checkpoints;
    let status = c.folder_status("bot", &work).expect("status");
    assert!(!status.initialised && !status.taken_over && !status.disabled);
    assert!(
        !Path::new(&format!("{}/data/checkpoints", scene.root)).exists(),
        "no shadow yet"
    );

    let first = c
        .snapshot("bot", &work, "turn 1", None, Some("p1"))
        .await
        .expect("first snapshot");
    let status = c.folder_status("bot", &work).expect("status");
    assert!(status.initialised && status.taken_over);
    assert_eq!((status.held_pins, status.failures_in_a_row), (1, 0));
    for (path, expected) in [
        (format!("{}/data/checkpoints", scene.root), 0o700),
        (format!("{}/data/checkpoints/bot", scene.root), 0o700),
        (status.shadow.clone(), 0o700),
        (format!("{}/gitconfig", status.shadow), 0o600),
        (format!("{}/gitconfig_empty", status.shadow), 0o600),
    ] {
        assert_eq!(mode(&path), expected, "{path}");
    }
    assert_eq!(
        status.shadow.len(),
        format!("{}/data/checkpoints/bot/", scene.root).len() + 16
    );

    // Unchanged: the same commit. Changed: a new one on the same base, and what changed is told.
    assert_eq!(
        c.snapshot("bot", &work, "turn 2", None, None)
            .await
            .as_deref(),
        Some(first.as_str())
    );
    std::fs::write(format!("{work}/src/a.txt"), "changed\n").expect("change");
    std::fs::write(format!("{work}/src/b.txt"), "new\n").expect("add");
    let diff = c
        .diff_working_tree("bot", &work, &first, None)
        .await
        .expect("diff");
    assert_eq!(
        (diff.changed, diff.added, diff.deleted),
        (
            vec!["src/a.txt".to_owned()],
            vec!["src/b.txt".to_owned()],
            vec![]
        )
    );
    let second = c
        .snapshot("bot", &work, "turn 3", None, Some("p2"))
        .await
        .expect("second snapshot");
    assert_ne!(second, first);
    let parents =
        |hash: &str| scene.shadow_git(&status.shadow, &["log", "-1", "--format=%P", hash]);
    assert_eq!(
        parents(&first),
        parents(&second),
        "both sit on the empty base"
    );
    // The pinned first commit is still there for its diff; released, only the pin goes.
    assert!(
        c.diff_working_tree("bot", &work, &first, None)
            .await
            .is_some()
    );
    c.release("bot", &work, "p1").await;
    c.release("bot", &work, "p2").await;
    assert_eq!(c.folder_status("bot", &work).expect("status").held_pins, 0);
    assert_eq!(
        scene.shadow_git(&status.shadow, &["for-each-ref", "--format=%(refname)"]),
        "refs/heads/main\n"
    );

    // A stop changes nothing.
    let stopped = StopSignal::new();
    stopped.abort();
    assert_eq!(
        c.snapshot("bot", &work, "turn 4", Some(&stopped), None)
            .await,
        None
    );
    assert!(!c.prime("bot", &work, Some(&stopped)).await);
    assert_eq!(
        c.diff_working_tree("bot", &work, &second, Some(&stopped))
            .await,
        None
    );
    let status = c.folder_status("bot", &work).expect("status");
    assert!(!status.disabled && status.failures_in_a_row == 0);

    // Not a commit id: nothing reaches git.
    for from in [
        "HEAD",
        "HEAD~1",
        "main",
        "",
        &second[..39],
        &format!("{second}\n"),
        &second.to_uppercase(),
    ] {
        assert_eq!(
            c.diff_working_tree("bot", &work, from, None).await,
            None,
            "{from:?}"
        );
    }
    assert!(scene.warnings.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_that_keeps_failing_is_turned_off_for_the_session() {
    let scene = Scene::new();
    let work = scene.work();
    let c = &scene.checkpoints;
    c.snapshot("bot", &work, "turn 1", None, None)
        .await
        .expect("snapshot");
    let status = c.folder_status("bot", &work).expect("status");
    // A shadow git cannot read: every capture fails, twice each.
    let config = format!("{}/.git/config", status.shadow);
    let good = std::fs::read(&config).expect("config");
    std::fs::write(&config, "[core\n").expect("break");
    for failed in 1..=FAILURES_BEFORE_OFF {
        assert_eq!(c.snapshot("bot", &work, "turn", None, None).await, None);
        let status = c.folder_status("bot", &work).expect("status");
        assert_eq!(
            (status.failures_in_a_row, status.disabled),
            (failed, failed == FAILURES_BEFORE_OFF)
        );
    }
    std::fs::write(&config, good).expect("mend");
    assert_eq!(
        c.snapshot("bot", &work, "turn", None, None).await,
        None,
        "off stays off"
    );
    assert!(!c.prime("bot", &work, None).await);
    let warnings = scene.warnings.lock().unwrap().clone();
    assert_eq!(warnings.len(), FAILURES_BEFORE_OFF as usize, "{warnings:?}");
    assert!(warnings[0].starts_with(&format!(
        "workspace checkpoint not taken for bot bot in {work}: git "
    )));
    assert!(warnings[2].starts_with(&format!(
        "workspace checkpoints disabled for bot bot in {work} this session: git "
    )));
    // A new process starts over.
    let again = Checkpoints::new(&format!("{}/data", scene.root));
    assert!(
        again
            .snapshot("bot", &work, "turn", None, None)
            .await
            .is_some()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bot_id_cannot_point_outside_the_checkpoints_folder() {
    let scene = Scene::new();
    let work = scene.work();
    let c = &scene.checkpoints;
    // Where the original's shadowDir() would land for "../../outside": <root>/outside/<16 hex>.
    let before = state(&scene.root);
    for bot in ["", ".", "..", "../../outside", "../x", "a/b", "/abs"] {
        assert_eq!(
            c.snapshot(bot, &work, "turn", None, Some("p")).await,
            None,
            "{bot:?}"
        );
        assert!(!c.prime(bot, &work, None).await, "{bot:?}");
        assert_eq!(
            c.diff_working_tree(bot, &work, &"a".repeat(40), None).await,
            None,
            "{bot:?}"
        );
        c.release(bot, &work, "p").await;
        assert_eq!(c.folder_status(bot, &work), None);
    }
    assert_eq!(state(&scene.root), before, "something was made or removed");
    assert!(scene.warnings.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_is_named_by_its_real_path_and_refused_folders_get_nothing() {
    let scene = Scene::new();
    let work = scene.work();
    let c = &scene.checkpoints;
    std::os::unix::fs::symlink("proj", format!("{}/work/link", scene.root)).expect("link");
    let real = c
        .snapshot("bot", &work, "turn", None, None)
        .await
        .expect("snapshot");
    for spelling in [
        format!("{}/work/link", scene.root),
        format!("{}/work/../work/proj/", scene.root),
        format!("{}/work//proj/.", scene.root),
    ] {
        assert_eq!(
            c.snapshot("bot", &spelling, "turn", None, None)
                .await
                .as_deref(),
            Some(real.as_str()),
            "{spelling}"
        );
        assert_eq!(
            c.folder_status("bot", &spelling),
            c.folder_status("bot", &work)
        );
    }
    let shadows = std::fs::read_dir(format!("{}/data/checkpoints/bot", scene.root))
        .expect("shadows")
        .count();
    assert_eq!(shadows, 1);

    let home = checkpoints_rs::homedir();
    std::os::unix::fs::symlink(&home, format!("{}/work/home-link", scene.root)).expect("link");
    let before = state(&format!("{}/data", scene.root));
    for refused in [
        "work/proj".to_owned(),
        "../proj".to_owned(),
        String::new(),
        "/".to_owned(),
        format!("{}/..", "/tmp"),
        home.clone(),
        format!("{home}/"),
        format!("{}/work/home-link", scene.root),
        format!("{}/work/nope", scene.root),
        format!("{work}/src/a.txt"),
    ] {
        assert!(refusal_reason(&refused).is_some(), "{refused:?}");
        assert_eq!(
            c.snapshot("bot", &refused, "turn", None, Some("p")).await,
            None,
            "{refused:?}"
        );
        assert!(!c.prime("bot", &refused, None).await);
        assert_eq!(
            c.diff_working_tree("bot", &refused, &real, None).await,
            None
        );
        assert_eq!(c.folder_status("bot", &refused), None);
    }
    assert_eq!(
        state(&format!("{}/data", scene.root)),
        before,
        "a refused folder got a shadow"
    );
}
