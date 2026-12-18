//! Replays every answer the original gave (`tests/data/message-links-cases.json`, written by
//! `scripts/record-message-links.mjs`) and compares exactly, then the checks that need no recording.

use super::*;
use std::io::Read;
use uuid::Uuid;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "orb-msgfile-{label}-{}-{}",
        std::process::id(),
        Uuid::new_v4()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn recorded() -> &'static Value {
    static CASES: LazyLock<Value> = LazyLock::new(|| {
        serde_json::from_str(include_str!("../../tests/data/message-links-cases.json"))
            .expect("recorded cases")
    });
    &CASES
}

fn rows(section: &str) -> &'static [Value] {
    recorded()[section].as_array().expect("recorded section")
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("a list")
        .iter()
        .map(|item| item.as_str().expect("a string").to_owned())
        .collect()
}

/// How many questions a section asked and which of them the port answers differently.
struct Tally {
    name: &'static str,
    asked: usize,
    wrong: Vec<String>,
}

impl Tally {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            asked: 0,
            wrong: Vec::new(),
        }
    }

    fn check<T: PartialEq + std::fmt::Debug>(
        &mut self,
        got: &T,
        wanted: &T,
        what: impl Fn() -> String,
    ) {
        self.asked += 1;
        if got != wanted {
            self.wrong.push(format!(
                "{}\n  got:    {got:?}\n  wanted: {wanted:?}",
                what()
            ));
        }
    }

    fn finish(self, at_least: usize) {
        eprintln!(
            "{}: {} asked, {} match, {} differ",
            self.name,
            self.asked,
            self.asked - self.wrong.len(),
            self.wrong.len()
        );
        assert!(
            self.asked >= at_least,
            "{}: only {} recorded questions",
            self.name,
            self.asked
        );
        assert!(
            self.wrong.is_empty(),
            "{}: {} of {} differ from the original:\n{}",
            self.name,
            self.wrong.len(),
            self.asked,
            self.wrong
                .iter()
                .take(25)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
}

#[test]
fn file_targets_match_the_original_on_every_recorded_text() {
    let mut tally = Tally::new("messageFileTargets");
    for row in rows("texts") {
        let text = row[0].as_str().unwrap();
        tally.check(&message_file_targets(text), &strings(&row[1]), || {
            format!("text {text:?}")
        });
    }
    tally.finish(5_000);
}

#[test]
fn file_references_match_the_original_on_every_recorded_question() {
    let mut tally = Tally::new("messageReferencesFile");
    for row in rows("texts") {
        let text = row[0].as_str().unwrap();
        for (list, wanted) in [(&row[3], true), (&row[4], false)] {
            for requested in strings(list) {
                tally.check(&message_references_file(text, &requested), &wanted, || {
                    format!("text {text:?} requested {requested:?}")
                });
            }
        }
    }
    tally.finish(30_000);
}

#[test]
fn image_targets_match_the_original_at_every_offset() {
    let mut tally = Tally::new("messageImageTargetAt");
    for row in rows("texts") {
        let text = row[0].as_str().unwrap();
        let length = text.encode_utf16().count();
        let wanted: HashMap<usize, String> = row[2]
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| {
                (
                    pair[0].as_u64().unwrap() as usize,
                    pair[1].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        // One parse answers every offset: `message_image_target_at` looks its offset up in this same list.
        let images = image_targets(text);
        for offset in 0..=length + 1 {
            let got = images
                .iter()
                .rev()
                .find(|(at, _)| *at == offset)
                .map(|(_, target)| target.clone());
            tally.check(&got, &wanted.get(&offset).cloned(), || {
                format!("text {text:?} offset {offset}")
            });
        }
        // The public function, where it answers and right beside.
        let mut probes = vec![0, length, length + 1];
        for at in wanted.keys() {
            probes.extend([at.saturating_sub(1), *at, at + 1]);
        }
        for offset in probes {
            assert_eq!(
                message_image_target_at(text, offset),
                wanted.get(&offset).cloned(),
                "text {text:?} offset {offset}"
            );
        }
    }
    tally.finish(400_000);
}

#[test]
fn attachment_names_match_the_original_on_every_recorded_question() {
    let mut tally = Tally::new("messageAttachmentName");
    for row in rows("attachments") {
        let text = row[0].as_str().unwrap();
        for pair in row[1].as_array().unwrap() {
            let requested = pair[0].as_str().unwrap();
            let wanted = pair[1].as_str().map(str::to_owned);
            tally.check(&message_attachment_name(text, requested), &wanted, || {
                format!("text {text:?} requested {requested:?}")
            });
        }
    }
    tally.finish(1_950);
}

#[test]
fn path_identities_and_file_names_match_the_original() {
    let mut tally = Tally::new("referencedPathIdentity");
    for row in rows("identity") {
        let href = row[0].as_str().unwrap();
        let allow = row[1].as_bool().unwrap();
        let got = match referenced_path_identity(href, allow) {
            Ok(identity) => Value::String(identity),
            Err(error) => json!({ "status": error.status, "message": error.message }),
        };
        tally.check(&got, &row[2], || format!("href {href:?} allow {allow}"));
    }
    tally.finish(490);

    let mut tally = Tally::new("referencedFileName");
    for row in rows("fileName") {
        let href = row[0].as_str().unwrap();
        let got = referenced_file_name(href).map_or(Value::Null, Value::String);
        tally.check(&got, &row[1], || format!("href {href:?}"));
    }
    tally.finish(245);
}

#[test]
fn opening_a_missing_file_refuses_as_the_original_does() {
    let empty = temp_dir("open");
    let mut tally = Tally::new("openMessageFile (nothing to open)");
    for row in rows("open") {
        let href = row[0].as_str().unwrap();
        let got =
            match open_message_file(href, std::slice::from_ref(&empty), MESSAGE_FILE_MAX_BYTES) {
                Ok(file) => json!({ "opened": file.name }),
                Err(error) => {
                    json!({ "status": error.status, "message": error.message, "code": error.code })
                }
            };
        tally.check(&got, &row[1], || format!("href {href:?}"));
    }
    let _ = fs::remove_dir_all(&empty);
    tally.finish(228);
}

#[test]
fn names_and_headers_match_the_original() {
    let mut tally = Tally::new("messageFileDisposition");
    for row in rows("disposition") {
        let (name, kind) = (row[0].as_str().unwrap(), row[1].as_str().unwrap());
        let got = Value::String(message_file_disposition(name, kind));
        tally.check(&got, &row[2], || format!("name {name:?} type {kind}"));
    }
    tally.finish(110);

    let mut tally = Tally::new("messageFileDownloadName");
    for row in rows("downloadName") {
        let (display, canonical) = (row[0].as_str(), row[1].as_str().unwrap());
        let got = Value::String(message_file_download_name(display, canonical));
        tally.check(&got, &row[2], || {
            format!("display {display:?} canonical {canonical:?}")
        });
    }
    tally.finish(740);

    let mut tally = Tally::new("messageFolderEntryName");
    for row in rows("entryName") {
        let got = message_folder_entry_name(&row[0]).map_or(Value::Null, Value::String);
        tally.check(&got, &row[1], || format!("value {}", row[0]));
    }
    tally.finish(27);

    let mut tally = Tally::new("decodeAttachmentAttribute");
    for row in rows("decodeAttr") {
        let value = row[0].as_str().unwrap();
        let got = Value::String(decode_attachment_attribute(value));
        tally.check(&got, &row[1], || format!("value {value:?}"));
    }
    tally.finish(23);
}

#[test]
fn folder_names_sort_as_the_original_sorts_them() {
    let mut tally = Tally::new("listing order");
    for row in rows("order") {
        let mut names = strings(&row[0]);
        sort_folder_names(&mut names);
        tally.check(&names, &strings(&row[1]), || format!("names {}", row[0]));
    }
    tally.finish(730);
}

#[test]
fn folders_list_and_cut_as_the_original_does() {
    let root = temp_dir("folders");
    let mut tally = Tally::new("listMessageFolder");
    for (index, row) in rows("folders").iter().enumerate() {
        let folder = root.join(format!("set-{index}"));
        fs::create_dir_all(&folder).unwrap();
        for name in strings(&row[0]) {
            fs::write(folder.join(name), b"x").unwrap();
        }
        let listing = list_message_folder(folder.to_str().unwrap(), std::slice::from_ref(&root))
            .expect("folder lists");
        let got: Vec<String> = listing.entries.iter().map(|e| e.name.clone()).collect();
        tally.check(
            &(got, listing.truncated),
            &(strings(&row[1]), row[2].as_bool().unwrap()),
            || format!("folder set {index}"),
        );
    }
    let _ = fs::remove_dir_all(&root);
    tally.finish(5);
}

/// The texts the port is known to answer differently, each with why (`divergent` in the recording). Every
/// one must still differ, so that a parser that starts agreeing is noticed and the text moved to the others;
/// and none may grant what the original refuses.
#[test]
fn known_differences_from_the_original_are_exactly_these() {
    let mut granted_only_here = Vec::new();
    for row in rows("divergent") {
        let text = row[0].as_str().unwrap();
        let why = row[1].as_str().unwrap();
        let mut same = message_file_targets(text) == strings(&row[2]);
        for pair in row[3].as_array().unwrap() {
            let requested = pair[0].as_str().unwrap();
            let (here, original) = (message_references_file(text, requested), pair[1] == true);
            same &= here == original;
            if here && !original {
                granted_only_here.push(text);
            }
        }
        for pair in row[4].as_array().unwrap() {
            let requested = pair[0].as_str().unwrap();
            let here = message_attachment_name(text, requested);
            same &= here.as_deref() == pair[1].as_str();
            if here.is_some() && pair[1].is_null() {
                granted_only_here.push(text);
            }
        }
        assert!(
            !same,
            "{text:?} now answers as the original does ({why}): record it with the others"
        );
    }
    assert_eq!(rows("divergent").len(), 4);
    assert_eq!(
        granted_only_here,
        Vec::<&str>::new(),
        "granted here and refused by the original"
    );
}

#[test]
fn open_message_file_blocks_traversal_outside_root_symlinks_and_secret_folder() {
    let outer = temp_dir("outer");
    let root = outer.join("workspace");
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::create_dir_all(root.join(SECRET_FOLDER)).unwrap();
    let inside = root.join("sub/notes.txt");
    fs::write(&inside, b"hello").unwrap();
    let outside = outer.join("secret.txt");
    fs::write(&outside, b"top secret").unwrap();
    let in_secret = root.join(SECRET_FOLDER).join("token.txt");
    fs::write(&in_secret, b"secret-token").unwrap();

    // Legitimate relative file succeeds.
    let mut opened = open_message_file("sub/notes.txt", std::slice::from_ref(&root), 1024)
        .expect("inside file opens");
    let mut content = String::new();
    opened.file.read_to_string(&mut content).unwrap();
    assert_eq!(content, "hello");
    assert_eq!(opened.mime, "text/plain; charset=utf-8");

    // `..` escape outside root -> 403 outside_workspace.
    let err = open_message_file("../secret.txt", std::slice::from_ref(&root), 1024)
        .err()
        .expect("escape refused");
    assert_eq!(err.status, 403);
    assert_eq!(err.code, Some("outside_workspace"));

    // Absolute path outside root -> 403 outside_workspace.
    let err = open_message_file(outside.to_str().unwrap(), std::slice::from_ref(&root), 1024)
        .err()
        .expect("outside absolute path refused");
    assert_eq!(err.status, 403);
    assert_eq!(err.code, Some("outside_workspace"));

    // `.openmausbot-secrets` inside root -> 403 SECRET_FILE_REFUSAL without `code` in JSON.
    let err = open_message_file(
        ".openmausbot-secrets/token.txt",
        std::slice::from_ref(&root),
        1024,
    )
    .err()
    .expect("secret folder refused");
    assert_eq!(err.status, 403);
    assert_eq!(err.message, SECRET_FILE_REFUSAL);
    assert!(err.to_json().get("code").is_none());

    // Symlink inside root pointing outside -> 403 outside_workspace.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, root.join("escape-link.txt")).unwrap();
        let err = open_message_file("escape-link.txt", std::slice::from_ref(&root), 1024)
            .err()
            .expect("symlink escape refused");
        assert_eq!(err.status, 403);
        assert_eq!(err.code, Some("outside_workspace"));
    }

    // Oversized file -> 413 with serverError.file.tooLarge + code: file_too_large.
    let err = open_message_file("sub/notes.txt", std::slice::from_ref(&root), 3)
        .err()
        .expect("oversized file refused");
    assert_eq!(err.status, 413);
    assert_eq!(err.code, Some("file_too_large"));
    assert_eq!(err.error_key, Some("serverError.file.tooLarge"));

    // Directory -> 400 code: directory; list_message_folder succeeds and skips symlink escapes.
    let err = open_message_file("sub", std::slice::from_ref(&root), 1024)
        .err()
        .expect("folder refused as file");
    assert_eq!(err.status, 400);
    assert_eq!(err.code, Some("directory"));
    let listing = list_message_folder(".", std::slice::from_ref(&root)).unwrap();
    assert!(!listing.entries.iter().any(|e| e.name == "escape-link.txt"));

    let _ = fs::remove_dir_all(&outer);
}

#[test]
fn markdown_extractors_enforce_attachment_and_code_block_boundaries() {
    let msg = concat!(
        "```\n",
        "<attached-file path=\"/tmp/fake.txt\" name=\"fake.txt\" />\n",
        "[sneaky](/tmp/code-link.txt)\n",
        "![img](/tmp/code-img.png)\n",
        "```\n",
        "<attached-file path=\"/tmp/real.txt\" name=\"real.txt\" />\n",
        "\n",
        "See [report](/tmp/report.pdf) and `/tmp/work/out.csv` and /var/log/app.txt\n",
        "![pic](/tmp/photo.png)\n"
    );
    // Code-block attachment is rejected; standalone line tag is accepted.
    assert_eq!(message_attachment_name(msg, "/tmp/fake.txt"), None);
    assert_eq!(
        message_attachment_name(msg, "/tmp/real.txt"),
        Some("real.txt".to_owned())
    );

    // Code-block links are rejected; real links/code-paths/prose-paths are accepted.
    assert!(!message_references_file(msg, "/tmp/code-link.txt"));
    assert!(message_references_file(msg, "/tmp/report.pdf"));
    assert!(message_references_file(msg, "/tmp/work/out.csv"));
    assert!(message_references_file(msg, "/var/log/app.txt"));

    // Without the blank line the tag and the lines under it are one HTML block: no tag, no link, in the
    // original as here (the recording holds this text).
    let run_on = msg.replace("/>\n\nSee", "/>\nSee");
    assert_eq!(message_attachment_name(&run_on, "/tmp/real.txt"), None);
    assert!(!message_references_file(&run_on, "/tmp/report.pdf"));

    // Image target by exact source offset.
    let img_offset = msg.find("![pic]").unwrap();
    assert_eq!(
        message_image_target_at(msg, img_offset),
        Some("/tmp/photo.png".to_owned())
    );
    let code_img_offset = msg.find("![img]").unwrap();
    assert_eq!(message_image_target_at(msg, code_img_offset), None);
}

#[test]
fn media_links_scope_to_viewer_message_and_expire() {
    let mut links = MessageMediaLinks::default();
    let grant = MessageMediaGrant {
        thread_id: "t1".into(),
        message_id: "m1".into(),
        path: "/tmp/clip.mp4".into(),
        entry: None,
    };
    let id = links.issue_at(grant.clone(), "session:s1", 1_000);
    // Wrong viewer or wrong message is rejected.
    assert!(
        links
            .use_grant_at(&id, "t1", "m1", "session:s2", 2_000)
            .is_none()
    );
    assert!(
        links
            .use_grant_at(&id, "t1", "m2", "session:s1", 2_000)
            .is_none()
    );
    // Same viewer + message renews idle window.
    assert_eq!(
        links.use_grant_at(
            &id,
            "t1",
            "m1",
            "session:s1",
            1_000 + MESSAGE_MEDIA_IDLE_MS - 1
        ),
        Some(grant)
    );
    // Past hard max age expires even if renewed.
    assert!(
        links
            .use_grant_at(
                &id,
                "t1",
                "m1",
                "session:s1",
                1_000 + MESSAGE_MEDIA_MAX_AGE_MS
            )
            .is_none()
    );
    // Range capping at 8 MiB.
    assert_eq!(
        capped_media_range(AudioRange::Range {
            start: 0,
            end: 100_000_000,
        }),
        AudioRange::Range {
            start: 0,
            end: MESSAGE_MEDIA_RANGE_MAX_BYTES - 1,
        }
    );
}

#[test]
fn download_name_prevents_extension_spoofing_and_formats_disposition() {
    assert_eq!(
        message_file_download_name(Some("setup.exe"), "abc.pdf"),
        "setup.pdf"
    );
    assert_eq!(
        message_file_download_name(Some("Q1 Report.pdf"), "abc.pdf"),
        "Q1 Report.pdf"
    );
    assert_eq!(
        message_file_disposition("hello!.txt", "attachment"),
        "attachment; filename=\"hello!.txt\"; filename*=UTF-8''hello%21.txt"
    );
}

#[test]
fn media_link_is_not_issued_without_randomness() {
    let mut links = MessageMediaLinks::default();
    let grant = MessageMediaGrant {
        thread_id: "t1".into(),
        message_id: "m1".into(),
        path: "/tmp/clip.mp4".into(),
        entry: None,
    };
    let mut broken: auth_rs::Entropy = Box::new(|_| Err("no randomness".to_owned()));
    assert_eq!(
        links.issue_with(grant.clone(), "session:s1", 1_000, &mut broken),
        Err("no randomness".to_owned())
    );
    assert!(links.grants.is_empty() && links.order.is_empty());
    // The all-zero id the bytes would have made redeems nothing, and neither does the empty id.
    let zero = base64url_encode(&[0u8; 32]);
    for id in [zero.as_str(), ""] {
        assert!(
            links
                .use_grant_at(id, "t1", "m1", "session:s1", 1_001)
                .is_none()
        );
    }
    let mut working: auth_rs::Entropy = Box::new(|bytes| {
        bytes.fill(7);
        Ok(())
    });
    let id = links
        .issue_with(grant.clone(), "session:s1", 1_000, &mut working)
        .unwrap();
    assert_eq!(
        links.use_grant_at(&id, "t1", "m1", "session:s1", 1_001),
        Some(grant)
    );
}

#[test]
fn source_link_of_a_path_that_starts_with_hangul_does_not_panic() {
    assert_eq!(
        source_file_link("한글/보고서 100%.md"),
        "한글/보고서 100%25.md"
    );
    assert_eq!(source_file_link("FILE:///a%20b"), "FILE:///a%20b");
    assert_eq!(source_file_link("a?b#c"), "a%3Fb%23c");
}

#[test]
fn a_text_the_parser_cannot_read_links_to_nothing() {
    // markdown-rs 1.0.0 panics on a definition whose next line underlines a heading that follows.
    let text = "[r]: 9.md\n===\n[l](a.md)\n===";
    assert!(Parsed::of(text).is_none());
    assert_eq!(message_file_targets(text), Vec::<String>::new());
    assert!(!message_references_file(text, "a.md"));
}
