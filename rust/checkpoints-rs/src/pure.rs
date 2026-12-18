//! What `server/checkpoints.ts` computes without running git: its constants, the names it derives
//! from a bot and a folder, the environment and arguments of its git calls, and how it reads git's
//! output. Each is checked against cases recorded from the original (`scripts/record-checkpoints.mjs`).

use std::ffi::OsString;

use sha2::{Digest, Sha256};

use crate::exec::{Failure, GitEnv};
use crate::js;
use crate::path::{join, resolve};

/// `EXCLUDES`: what a checkpoint never carries.
pub const EXCLUDES: &str = include_str!("excludes.txt");

/// `GITCONFIG`: the shadow's global git configuration.
pub const GITCONFIG: &str =
    "[commit]\n\tgpgsign = false\n[core]\n\tautocrlf = false\n[gc]\n\tauto = 0\n";

/// `GIT_TIMEOUT_MS`.
pub const GIT_TIMEOUT_MS: u64 = 120_000;
/// `GC_EVERY_COMMITS`: changed snapshots after which a collection is due.
pub const GC_EVERY_COMMITS: u32 = 25;
/// `GC_LOOSE_OBJECTS`.
pub const GC_LOOSE_OBJECTS: f64 = 6_700.0;
/// `GC_NEW_DATA_KIB`.
pub const GC_NEW_DATA_KIB: f64 = 262_144.0;
/// `FAILURES_BEFORE_OFF`: failed snapshots in a row that turn a folder off for the session.
pub const FAILURES_BEFORE_OFF: u32 = 3;
/// `STALE_LOCK_MS`.
pub const STALE_LOCK_MS: f64 = 5_000.0;
/// `SHORT_LOCKS`: the locks git holds for one ref or config write.
pub const SHORT_LOCKS: [&str; 5] = [
    "HEAD.lock",
    "packed-refs.lock",
    "config.lock",
    "gc.pid.lock",
    "refs/heads/main.lock",
];
/// `LIVE_REFS`: where the pins of running turns live.
pub const LIVE_REFS: &str = "refs/omb-live/";
/// `INDEX_POINTER`: names the index file a shadow's git calls use.
pub const INDEX_POINTER: &str = "omb-index";
/// `COLLECTING`: holds the second a running collection prunes up to.
pub const COLLECTING: &str = "omb-collecting";
/// `CACHE_TAG`.
pub const CACHE_TAG: &str = "CACHEDIR.TAG";
/// What a `CACHEDIR.TAG` file starts with.
pub const CACHE_TAG_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";

pub const TAG_LISTING: [&str; 7] = [
    "ls-files",
    "--cached",
    "--others",
    "--exclude-standard",
    "-z",
    "--",
    "**/CACHEDIR.TAG",
];
pub const STAGED_LISTING: [&str; 3] = ["ls-files", "--stage", "-z"];
pub const IGNORED_LISTING: [&str; 5] = [
    "ls-files",
    "--cached",
    "--ignored",
    "--exclude-standard",
    "-z",
];
/// `WHOLE_PROJECT`: a folder no snapshot has been made of goes into one pack as it is read.
pub const WHOLE_PROJECT: [(&str, &str); 3] = [
    ("GIT_CONFIG_COUNT", "1"),
    ("GIT_CONFIG_KEY_0", "core.bigFileThreshold"),
    ("GIT_CONFIG_VALUE_0", "1"),
];

pub const INIT_ARGS: [&str; 3] = ["init", "--initial-branch=main", "--template="];
pub const BASE_COMMIT_ARGS: [&str; 5] = [
    "commit",
    "--no-verify",
    "--allow-empty",
    "-m",
    "checkpoint base",
];
pub const ADD_ARGS: [&str; 4] = ["add", "-A", "--ignore-errors", "."];

/// `COMMIT_HASH`: a full sha1 in hex and nothing else, so no revspec reaches git.
pub fn is_commit_hash(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `INDEX_NAME`: `index`, or `index-` and up to sixteen lower-case letters and digits.
pub fn is_index_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("index") else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    rest.strip_prefix('-').is_some_and(|tail| {
        (1..=16).contains(&tail.len())
            && tail
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

fn sha256_16(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `shadowDir(botId, cwd)`: `<checkpoints>/<bot>/<16 hex of sha256(resolve(cwd))>`.
pub fn shadow_dir(checkpoints_dir: &str, bot_id: &str, cwd: &str) -> String {
    join(&[checkpoints_dir, bot_id, &sha256_16(&resolve(&[cwd]))])
}

/// A bot id that names one folder under the checkpoints folder. The original has no such check: it
/// takes its ids from its own store. Without it a `..` in the id would point the shadow, and what
/// `makeShadow` removes before it creates one, outside the checkpoints folder.
pub fn plain_bot_id(bot_id: &str) -> bool {
    !bot_id.is_empty()
        && bot_id != "."
        && bot_id != ".."
        && !bot_id.contains('/')
        && !bot_id.contains('\0')
}

/// `liveRef(pin)`.
pub fn live_ref(pin: &str) -> String {
    format!("{LIVE_REFS}{}", sha256_16(pin))
}

/// `indexName(shadow)` from what the pointer file holds (`None`: it could not be read).
pub fn index_name_from(pointer: Option<&str>) -> String {
    let name = pointer
        .and_then(|content| content.split('\n').next())
        .unwrap_or("");
    if is_index_name(name) { name } else { "index" }.to_owned()
}

/// The second line of the pointer file: the index the shadow moved away from, `""` when none.
pub fn index_before_from(pointer: &str) -> &str {
    pointer.split('\n').nth(1).unwrap_or("")
}

/// `gitEnv(shadow, cwd)` over the environment `base`: the whole `GIT_` namespace is cleared, then
/// the shadow's nine variables are set.
pub fn git_env(
    base: impl IntoIterator<Item = (OsString, OsString)>,
    shadow: &str,
    cwd: &str,
    index_name: &str,
) -> GitEnv {
    let mut env: GitEnv = base
        .into_iter()
        .filter(|(name, _)| !name.as_encoded_bytes().starts_with(b"GIT_"))
        .collect();
    let mut set = |name: &str, value: String| {
        env.insert(name.into(), value.into());
    };
    set("GIT_DIR", join(&[shadow, ".git"]));
    set("GIT_WORK_TREE", resolve(&[cwd]));
    set("GIT_INDEX_FILE", join(&[shadow, ".git", index_name]));
    set("GIT_CONFIG_GLOBAL", join(&[shadow, "gitconfig"]));
    set("GIT_CONFIG_SYSTEM", join(&[shadow, "gitconfig_empty"]));
    set("GIT_AUTHOR_NAME", "OpenMausBot Checkpoint".to_owned());
    set(
        "GIT_AUTHOR_EMAIL",
        "checkpoint@openmausbot.local".to_owned(),
    );
    set("GIT_COMMITTER_NAME", "OpenMausBot Checkpoint".to_owned());
    set(
        "GIT_COMMITTER_EMAIL",
        "checkpoint@openmausbot.local".to_owned(),
    );
    env
}

/// The folders `cacheDirsIn` looks at for a tag, in listing order: each `ls-files -z` entry in a
/// folder, without the tag's name.
pub fn cache_dir_candidates(listing: &str) -> Vec<String> {
    listing
        .split('\0')
        .filter(|tag| tag.contains('/') && !tag.contains(['\r', '\n']))
        .map(|tag| js::drop_last_utf16(tag, CACHE_TAG.len()))
        .collect()
}

/// The exclude file's line for a cache folder: anchored, with git's pattern characters escaped.
pub fn exclude_line(directory: &str) -> String {
    let mut line = String::from("/");
    for c in directory.chars() {
        if matches!(c, '\\' | '*' | '?' | '[' | ']' | '#' | '!' | ' ') {
            line.push('\\');
        }
        line.push(c);
    }
    line
}

/// The exclude file `scanCacheDirs` writes once it knows the cache folders.
pub fn exclude_file(excludes: &str, dirs: &[String]) -> String {
    let lines: Vec<String> = dirs.iter().map(|dir| exclude_line(dir)).collect();
    format!("{excludes}{}\n", lines.join("\n"))
}

/// `Head`: HEAD's commit and tree, and the empty marker it was made on (`None` for legacy history
/// of more than one commit, which the next snapshot compacts).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    pub hash: String,
    pub tree: String,
    pub base: Option<String>,
}

/// `readHead` over the output of `git log -2 --format=%H %T %P HEAD`.
pub fn parse_head(out: &str) -> Result<Head, Failure> {
    let lines: Vec<Vec<&str>> = out
        .split('\n')
        .filter(|line| !line.is_empty())
        .map(|line| js::trim(line).split(' ').collect())
        .collect();
    let head = lines.first().map_or(&[][..], Vec::as_slice);
    let hash = head.first().copied().unwrap_or("");
    let tree = head.get(1).copied().unwrap_or("");
    if hash.is_empty() || tree.is_empty() {
        let shown = serde_json::to_string(js::prefix_utf16(out, 200)).unwrap_or_default();
        return Err(Failure::error(format!(
            "git log: unexpected output {shown}"
        )));
    }
    let parents = &head[2..];
    let base = if parents.is_empty() {
        Some(hash.to_owned())
    } else if parents.len() == 1 && lines.get(1).is_some_and(|parent| parent.len() == 2) {
        Some(parents[0].to_owned())
    } else {
        None
    };
    Ok(Head {
        hash: hash.to_owned(),
        tree: tree.to_owned(),
        base,
    })
}

/// `CheckpointDiff`: what changed in a folder since a checkpoint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckpointDiff {
    pub changed: Vec<String>,
    pub added: Vec<String>,
    pub deleted: Vec<String>,
}

/// `diffWorkingTree` over the output of `git diff --cached --name-status --no-renames -z <hash>`.
pub fn parse_diff(out: &str) -> CheckpointDiff {
    let mut diff = CheckpointDiff::default();
    let fields: Vec<&str> = out.split('\0').filter(|field| !field.is_empty()).collect();
    for pair in fields.as_chunks::<2>().0 {
        let (status, path) = (pair[0], pair[1].to_owned());
        if status.starts_with('A') {
            diff.added.push(path);
        } else if status.starts_with('D') {
            diff.deleted.push(path);
        } else {
            diff.changed.push(path);
        }
    }
    diff
}

/// `field(name)` of `collectionDue` over `git count-objects -v`: the number on the line
/// `<name>: <digits>`, 0 when there is none.
pub fn count_field(counted: &str, name: &str) -> f64 {
    counted
        .split(['\n', '\r', '\u{2028}', '\u{2029}'])
        .find_map(|line| {
            let digits = line.strip_prefix(name)?.strip_prefix(": ")?;
            (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
                .then(|| js::number(digits))
        })
        .unwrap_or(0.0)
}

/// The staged paths of `git ls-files --stage -z`, and whether `indexNeedsRebuild` can already tell
/// from the folder that the index must be rebuilt: a nested repository that came or went.
pub struct StagedPaths {
    pub paths: Vec<String>,
    /// The paths of the entries git holds as nested repositories (mode 160000).
    pub gitlinks: Vec<String>,
    /// Every folder above a staged file.
    pub parents: Vec<String>,
}

/// Every folder above `path`, outermost first, as the original's loop over `indexOf("/")` finds
/// them: it ends at a slash in first place.
pub fn parent_prefixes(path: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(slash) = path[from..].find('/').map(|at| at + from) {
        if slash == 0 {
            break;
        }
        found.push(&path[..slash]);
        from = slash + 1;
    }
    found
}

pub fn staged_paths(staged: &str) -> StagedPaths {
    let mut found = StagedPaths {
        paths: Vec::new(),
        gitlinks: Vec::new(),
        parents: Vec::new(),
    };
    let mut seen = std::collections::HashSet::new();
    for entry in staged.split('\0') {
        let Some(tab) = entry.find('\t') else {
            continue;
        };
        let path = &entry[tab + 1..];
        found.paths.push(path.to_owned());
        if entry.starts_with("160000 ") {
            found.gitlinks.push(path.to_owned());
            continue;
        }
        for parent in parent_prefixes(path) {
            if seen.insert(parent) {
                found.parents.push(parent.to_owned());
            }
        }
    }
    found
}
