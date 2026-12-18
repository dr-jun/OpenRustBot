//! Replays every answer `scripts/record-themes.mjs` recorded from the original
//! (`tests/data/themes-cases.json`) and compares exactly: a theme file's check with every issue,
//! an exported theme, the small rules, `lookAfter`, and scenarios of the store and the tool on a
//! folder that is compared afterwards (names, modes, bytes, links).

use std::path::Path;

use serde_json::{Value, json};
use sha2::Digest;

use super::history::*;
use super::props::Props;
use super::schema::*;
use super::store::*;
use super::tool::{Asked, Reply, ThemeEntry, ThemeTool, Wear as ToolWear};
use crate::memory_upkeep::json::{Js, parse};
use crate::message_file::open_message_file;
use crate::test_folder::{TempFolder, apply_setup_as, hex, snapshot, unhex, unrooted};

fn recorded() -> &'static Value {
    static CASES: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    CASES.get_or_init(|| {
        serde_json::from_str(include_str!("../../tests/data/themes-cases.json"))
            .expect("recorded theme cases")
    })
}

fn cases(group: &str) -> &'static [Value] {
    recorded()[group]
        .as_array()
        .unwrap_or_else(|| panic!("group {group} is recorded"))
}

/// The recorder's `brief`: a long answer is its size in UTF-8 bytes and its SHA-256.
fn brief(text: String) -> Value {
    if crate::js::utf16_len(&text) > 20_000 {
        json!({ "bytes": text.len(), "sha256": hex(&sha2::Sha256::digest(text.as_bytes())) })
    } else {
        Value::String(text)
    }
}

/// The recorder's `made`: a long input is `pre + unit × n + post`.
fn made(input: &Value) -> String {
    match input.as_str() {
        Some(text) => text.to_owned(),
        None => format!(
            "{}{}{}",
            input["pre"].as_str().unwrap(),
            input["unit"]
                .as_str()
                .unwrap()
                .repeat(input["n"].as_u64().unwrap() as usize),
            input["post"].as_str().unwrap()
        ),
    }
}

fn issues_json(issues: &[Issue]) -> Value {
    issues
        .iter()
        .map(|issue| json!({ "path": issue.path, "message": issue.message }))
        .collect()
}

#[test]
fn the_constants_and_the_guide_are_the_originals() {
    let constants = &recorded()["constants"];
    assert_eq!(constants["guide"], theme_guide());
    assert_eq!(
        constants["limits"],
        json!({ "cssChars": CSS_CHARS, "assetBytes": ASSET_BYTES, "themeBytes": THEME_BYTES, "assetsPerTheme": ASSETS_PER_THEME, "themesPerPerson": THEMES_PER_PERSON })
    );
    assert_eq!(constants["historyLimit"], LOOK_HISTORY_LIMIT);
    assert_eq!(constants["exportVersion"], THEME_EXPORT_VERSION);
    assert_eq!(constants["assetPrefix"], THEME_ASSET_PREFIX);
    assert_eq!(
        constants["roles"],
        json!(
            THEME_COLOR_ROLES
                .iter()
                .map(|(role, _)| *role)
                .collect::<Vec<_>>()
        )
    );
    assert_eq!(constants["changeKinds"], json!(LOOK_CHANGE_KINDS));
}

#[test]
fn a_theme_file_is_checked_as_the_original_checks_it() {
    let mut count = 0;
    for case in cases("themeFile") {
        let source = made(&case["input"]);
        let got = match parse(&source) {
            None => json!({ "json": false }),
            Some(value) => match parse_theme_file(&value) {
                Ok(file) => json!({ "ok": true, "text": brief(file.json()) }),
                Err(issues) => json!({ "ok": false, "issues": issues_json(&issues) }),
            },
        };
        let shown: String = source.chars().take(200).collect();
        assert_eq!(got, case["output"], "themeFile {shown}");
        count += 1;
    }
    assert_eq!(count, 340);
    // `saveBody` and `nameBody` of the routes, built again in the recorder from their source.
    for case in cases("saveBody") {
        let source = case["input"].as_str().unwrap();
        let got = match parse(source) {
            None => json!({ "json": false }),
            Some(value) => match parse_save_body(&value) {
                // zod answers the whole body: `{ theme }`
                Ok(file) => json!({ "ok": true, "text": format!("{{\"theme\":{}}}", file.json()) }),
                Err(issues) => json!({ "ok": false, "issues": issues_json(&issues) }),
            },
        };
        assert_eq!(got, case["output"], "saveBody {source}");
        count += 1;
    }
    for case in cases("nameBody") {
        let name = case["input"].as_str().unwrap();
        assert_eq!(json!(clean_name(name)), case["output"], "nameBody {name:?}");
        count += 1;
    }
    assert_eq!(count, 340 + 21 + 14);
}

#[test]
fn an_exported_theme_is_checked_as_the_original_checks_it() {
    let mut count = 0;
    for case in cases("themeExport") {
        let source = case["input"].as_str().unwrap();
        let got = match parse(source) {
            None => json!({ "json": false }),
            Some(value) => match parse_theme_export(&value) {
                Some(export) => json!({ "ok": true, "text": export.json() }),
                None => json!({ "ok": false }),
            },
        };
        // Only whether it fits is said to anyone: the issues are not compared.
        let mut want = case["output"].clone();
        if let Some(fields) = want.as_object_mut() {
            fields.remove("issues");
        }
        assert_eq!(got, want, "themeExport {source}");
        count += 1;
    }
    for case in cases("themeExportBig") {
        let length = case["input"]["length"].as_u64().unwrap() as usize;
        let head = "data:image/png;base64,";
        let address = format!("{head}{}", "A".repeat(length - head.len()));
        let value = Js::Obj(vec![
            ("mausbotTheme".to_owned(), Js::Num(1.0)),
            (
                "theme".to_owned(),
                Js::Obj(vec![("name".to_owned(), Js::string("A"))]),
            ),
            (
                "assets".to_owned(),
                Js::Obj(vec![("a.png".to_owned(), Js::Str(address))]),
            ),
        ]);
        assert_eq!(
            json!(parse_theme_export(&value).is_some()),
            case["output"],
            "themeExportBig {length}"
        );
        count += 1;
    }
    assert_eq!(count, 95 + 2);
}

/// `slugFor` for every recorded name, by the port's rule or by a changed one.
fn slugs_differ(rule: impl Fn(&str) -> String) -> usize {
    let mut count = 0;
    let differs = cases("slugFor")
        .iter()
        .filter(|case| {
            count += 1;
            json!(rule(case["input"].as_str().unwrap())) != case["output"]
        })
        .count();
    assert_eq!(count, 91);
    differs
}

#[test]
fn the_small_rules_answer_as_the_originals() {
    assert_eq!(slugs_differ(slug_for), 0);
    let mut count = 0;
    for case in cases("themeIds") {
        let id = case["input"].as_str().unwrap();
        assert_eq!(json!(is_theme_id(id)), case["output"], "THEME_ID {id:?}");
        count += 1;
    }
    for case in cases("themeCssProblem") {
        let css = case["input"].as_str().unwrap();
        assert_eq!(
            json!(theme_css_problem(css)),
            case["output"],
            "themeCssProblem {css:?}"
        );
        count += 1;
    }
    for case in cases("rehomeThemeCss") {
        let input = &case["input"];
        let text = |key: &str| input[key].as_str().unwrap();
        assert_eq!(
            json!(rehome_theme_css(text("css"), text("from"), text("to"))),
            case["output"],
            "rehomeThemeCss {input}"
        );
        count += 1;
    }
    for case in cases("themeAsset") {
        let name = case["input"].as_str().unwrap();
        let mut want = case["output"].clone();
        // An ending that names a property of every JavaScript object: the original answers that
        // property (no caller reaches it), this answers none.
        if want["type"]
            .as_str()
            .is_some_and(|kind| kind.starts_with('('))
        {
            want["type"] = Value::Null;
        }
        assert_eq!(
            json!({ "type": theme_asset_type(name), "url": theme_asset_url("neon", name), "fits": is_asset_name(name) }),
            want,
            "themeAsset {name:?}"
        );
        count += 1;
    }
    for case in cases("isRefusal") {
        let source = case["input"].as_str().unwrap();
        assert_eq!(
            json!(is_refusal(&parse(source).unwrap())),
            case["output"],
            "isRefusal {source}"
        );
        count += 1;
    }
    assert_eq!(count, 26 + 124 + 14 + 30 + 15);
}

/// The control: one changed rule makes the replay fail. The original's `slugFor` decomposes a
/// name first (`normalize("NFKD")`), so `Café` is `cafe`, `ｶﾞ` has its mark taken off and `①②③`
/// is `123`; a port that left that step out would give `caf`, `theme` and `theme`.
#[test]
fn control_a_slug_without_decomposition_is_caught() {
    let differs = slugs_differ(|name| {
        let mut slug = String::new();
        let mut gap = false;
        for c in name.to_lowercase().chars() {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                if gap && !slug.is_empty() {
                    slug.push('-');
                }
                gap = false;
                slug.push(c);
            } else {
                gap = true;
            }
        }
        slug.truncate(40);
        if slug.is_empty() {
            "theme".to_owned()
        } else {
            slug
        }
    });
    assert!(differs > 0, "the changed rule must not pass");
}

fn plan_js(plan: &LookPlan) -> Js {
    Js::Obj(vec![
        ("look".to_owned(), plan.look.to_js()),
        ("themes".to_owned(), super::history::themes_js(&plan.themes)),
        (
            "undone".to_owned(),
            Js::Arr(plan.undone.iter().map(|entry| entry.to_js(false)).collect()),
        ),
    ])
}

#[test]
fn look_after_answers_as_the_original() {
    let sets = &recorded()["lookAfterSets"];
    let mut count = 0;
    for case in cases("lookAfter") {
        let input = &case["input"];
        let set = input["set"].as_str().unwrap();
        let entries = super::history::parse_history(&Js::Obj(vec![(
            "entries".to_owned(),
            js_from_value(&sets[set]),
        )]))
        .expect("the set fits");
        let seq = match &input["seq"] {
            Value::String(named) => match named.as_str() {
                "NaN" => f64::NAN,
                "Infinity" => f64::INFINITY,
                "-Infinity" => f64::NEG_INFINITY,
                other => panic!("seq {other}"),
            },
            number => number.as_f64().unwrap(),
        };
        let got = look_after(&entries, seq)
            .map_or_else(|| "null".to_owned(), |plan| plan_js(&plan).stringify(false));
        assert_eq!(json!(got), case["output"], "lookAfter {input}");
        count += 1;
    }
    assert_eq!(count, 112);
}

// ---- scenarios ------------------------------------------------------------------------------------

/// The recorder's `halves`, on a folder as it is compared: a JSON file the original wrote from a
/// string with half a surrogate pair in it holds the escape (`\ud83d`), and the port, which
/// cannot hold the half, writes U+FFFD. Both sides are compared in the port's form: this is the
/// one known difference in bytes, and it is named at the top of the module.
fn folder(root: &Path) -> Value {
    let escape = regex::Regex::new(
        r"(?i)\\u(d[89ab][0-9a-f]{2})(\\ud[c-f][0-9a-f]{2})?|\\ud[c-f][0-9a-f]{2}",
    )
    .unwrap();
    let mut entries = snapshot(root);
    for entry in entries.as_array_mut().unwrap() {
        if entry["path"]
            .as_str()
            .is_some_and(|path| path.ends_with(".json"))
            && let Some(text) = entry["text"].as_str()
        {
            let halved = escape.replace_all(text, |found: &regex::Captures<'_>| {
                if found.get(1).is_some() && found.get(2).is_some() {
                    found[0].to_owned()
                } else {
                    "\u{fffd}".to_owned()
                }
            });
            entry["text"] = Value::String(halved.into_owned());
        }
    }
    entries
}

fn theme_of(source: &str) -> ThemeFile {
    parse_theme_file(&parse(source).expect("JSON")).expect("a theme that fits")
}

fn text_of(value: &Value) -> Js {
    js_from_value(value)
}

fn refusal_js(refusal: &Refusal) -> Js {
    Js::Obj(vec![("refusal".to_owned(), Js::string(&refusal.refusal))])
}

/// `{ skin }` or `{}`, or the refusal.
fn skin_js(done: Result<Option<String>, Refusal>) -> Js {
    match done {
        Err(refusal) => refusal_js(&refusal),
        Ok(skin) => Js::Obj(
            skin.into_iter()
                .map(|skin| ("skin".to_owned(), Js::Str(skin)))
                .collect(),
        ),
    }
}

fn strings_js(list: &[String]) -> Js {
    Js::Arr(list.iter().map(|item| Js::string(item)).collect())
}

fn list_js(list: &ThemeList) -> Js {
    Js::Obj(vec![
        (
            "active".to_owned(),
            list.active.as_deref().map_or(Js::Null, Js::string),
        ),
        (
            "themes".to_owned(),
            Js::Arr(
                list.themes
                    .iter()
                    .map(|theme| {
                        Js::Obj(vec![
                            ("id".to_owned(), Js::string(&theme.id)),
                            ("name".to_owned(), Js::string(&theme.name)),
                            ("hasCss".to_owned(), Js::Bool(theme.has_css)),
                            ("assets".to_owned(), strings_js(&theme.assets)),
                        ])
                    })
                    .collect(),
            ),
        ),
    ])
}

fn history_js(items: &[LookHistoryItem]) -> Js {
    Js::Arr(
        items
            .iter()
            .map(|item| {
                let mut entries = vec![
                    ("index".to_owned(), Js::number(item.index)),
                    ("at".to_owned(), Js::string(&item.at)),
                ];
                if let Js::Obj(change) = item.change.to_js() {
                    entries.extend(change);
                }
                entries.push(("seq".to_owned(), Js::Num(item.seq as f64)));
                entries.push(("look".to_owned(), item.look.to_js()));
                if !item.file_undefined {
                    entries.push((
                        "file".to_owned(),
                        item.file.as_ref().map_or(Js::Null, ThemeFile::to_js),
                    ));
                }
                Js::Obj(entries)
            })
            .collect(),
    )
}

fn look_of(value: &Value) -> Look {
    Look {
        id: value["id"].as_str().map(str::to_owned),
        skin: value["skin"].as_str().map(str::to_owned),
    }
}

fn change_of(value: &Value) -> LookChange {
    let kind = value["kind"].as_str().unwrap();
    let entries = super::history::parse_history(
        &parse(&format!(
            "{{\"entries\":[{{\"seq\":1,\"at\":\"\",\"change\":{{\"kind\":\"{kind}\"}},\"before\":{{\"id\":null}},\"after\":{{\"id\":null}}}}]}}"
        ))
        .unwrap(),
    )
    .expect("a kind of change");
    LookChange {
        kind: entries[0].change.kind,
        name: value["name"].as_str().map(str::to_owned),
        count: value["count"].as_u64(),
    }
}

fn write_of(write: &Value) -> LookWrite {
    LookWrite {
        saves: write["saves"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|save| {
                (
                    save["id"].as_str().unwrap().to_owned(),
                    theme_of(save["file"].as_str().unwrap()),
                )
            })
            .collect(),
        wear: match write.get("wear") {
            None => Wear::Keep,
            Some(Value::Null) => Wear::Off,
            Some(id) => Wear::Id(id.as_str().unwrap().to_owned()),
        },
        skin: write["skin"].as_str().map(str::to_owned),
        change: write.get("change").map(change_of),
        keep: write["keep"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|id| id.as_str().unwrap().to_owned())
            .collect(),
    }
}

fn reply_js(reply: &Reply) -> Js {
    Js::Obj(vec![
        ("status".to_owned(), Js::Num(f64::from(reply.status))),
        ("body".to_owned(), js_from_value(&reply.body)),
    ])
}

fn asked_js(asked: Result<Asked, String>) -> Js {
    match asked {
        Err(error) => Js::Obj(vec![("error".to_owned(), Js::Str(error))]),
        Ok(asked) => Js::Obj(vec![
            ("wear".to_owned(), asked.wear.to_js()),
            ("change".to_owned(), Js::Str(asked.change)),
        ]),
    }
}

fn bytes_of(op: &Value) -> Vec<u8> {
    if let Some(fill) = op.get("fill") {
        let mut bytes = unhex(fill["head"].as_str().unwrap());
        bytes.resize(fill["size"].as_u64().unwrap() as usize, 0);
        bytes
    } else if let Some(hex) = op["hex"].as_str() {
        unhex(hex)
    } else {
        op["text"].as_str().unwrap_or("").as_bytes().to_vec()
    }
}

/// One step of a scenario: `Ok` the answer as JSON text, `Err` where the original threw.
#[allow(clippy::too_many_lines)]
fn step(
    root: &Path,
    store: &ThemeStore,
    op: &Value,
    now: &mut i64,
    sources: &Value,
    calls: &mut Vec<String>,
) -> std::io::Result<String> {
    let person = op["person"].as_str().unwrap_or("owner");
    let text = |key: &str| op[key].as_str().unwrap();
    let rooted = |value: &str| value.replace("<root>", &root.to_string_lossy());
    let tool = ThemeTool::new(store);
    let tried = |done: Result<Js, Refusal>| match done {
        Ok(value) => value.stringify(false),
        Err(refusal) => refusal_js(&refusal).stringify(false),
    };
    let seq = |value: &Value| match value.as_str() {
        Some("NaN") => f64::NAN,
        _ => value.as_f64().unwrap(),
    };
    Ok(match text("op") {
        "read" => store
            .read(person, text("id"))
            .map_or_else(|| "null".to_owned(), |file| file.json()),
        "save" => tried(
            store
                .save(person, text("id"), &theme_of(text("file")))?
                .map(|()| Js::Null),
        ),
        "active" => store
            .active(person)
            .map_or(Js::Null, Js::Str)
            .stringify(false),
        "setActive" => tried(
            store
                .set_active(person, op["id"].as_str())?
                .map(|()| Js::Null),
        ),
        "change" => skin_js(store.change(person, &write_of(&op["write"]), *now)?).stringify(false),
        "history" => history_js(&store.history(person)).stringify(false),
        "restore" => skin_js(store.restore(person, seq(&op["seq"]), *now)?).stringify(false),
        "missingAssets" => {
            strings_js(&store.missing_assets(person, seq(&op["seq"]))).stringify(false)
        }
        "addAsset" => tried(
            store
                .add_asset(person, text("id"), text("name"), &bytes_of(op))?
                .map(|url| Js::Obj(vec![("url".to_owned(), Js::Str(url))])),
        ),
        "asset" => store.asset(person, text("id"), text("name")).map_or_else(
            || "null".to_owned(),
            |file| {
                assert!(file.mtime_ms > 0.0);
                Js::Obj(vec![
                    (
                        "path".to_owned(),
                        Js::Str(file.path.to_string_lossy().into_owned()),
                    ),
                    ("type".to_owned(), Js::string(file.kind)),
                    ("bytes".to_owned(), Js::Num(file.bytes as f64)),
                    ("mtimeMs".to_owned(), Js::string("number")),
                ])
                .stringify(false)
            },
        ),
        "duplicate" => tried(
            store
                .duplicate(person, text("id"), text("name"))?
                .map(|id| Js::Obj(vec![("id".to_owned(), Js::Str(id))])),
        ),
        "remove" => {
            store.remove(person, text("id"), *now)?;
            "undefined".to_owned()
        }
        "exportTheme" => store
            .export_theme(person, text("id"))?
            .map_or_else(|| "null".to_owned(), |export| export.json()),
        "importTheme" => {
            let data =
                parse_theme_export(&parse(text("data")).unwrap()).expect("an export that fits");
            tried(
                store
                    .import_theme(person, &data, *now)?
                    .map(|id| Js::Obj(vec![("id".to_owned(), Js::Str(id))])),
            )
        }
        "freeId" => Js::Str(store.free_id(person, text("wanted"))).stringify(false),
        "list" => list_js(&store.list(person)).stringify(false),
        "readHistory" => Js::Arr(
            read_history(&root.join(text("folder")))
                .iter()
                .map(|entry| entry.to_js(false))
                .collect(),
        )
        .stringify(false),
        "appendHistory" => {
            let entry = &op["entry"];
            let themes = entry.get("themes").map(|themes| {
                let mut props = Props::new();
                // as JavaScript lists the keys of the object the recorder passed
                let listed = text_of(themes);
                let Js::Obj(by_id) = &listed else {
                    panic!("themes")
                };
                for id in js_keys(by_id) {
                    let snapshot = &themes[id];
                    props.set(
                        id,
                        Snapshot {
                            file: (!snapshot["file"].is_null()).then(|| {
                                parse_theme_file(&text_of(&snapshot["file"])).expect("a theme")
                            }),
                            assets: snapshot["assets"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .map(|name| name.as_str().unwrap().to_owned())
                                .collect(),
                        },
                    );
                }
                props
            });
            append_history(
                &root.join(text("folder")),
                NewLook {
                    change: change_of(&entry["change"]),
                    before: look_of(&entry["before"]),
                    after: look_of(&entry["after"]),
                    themes,
                },
                op["at"].as_i64().unwrap_or(*now),
            )?;
            "undefined".to_owned()
        }
        // the tool
        "entry" => {
            let entry = tool.entry(person);
            Js::Obj(vec![
                ("id".to_owned(), Js::string(ThemeEntry::ID)),
                ("label".to_owned(), Js::string(ThemeEntry::LABEL)),
                ("help".to_owned(), Js::string(ThemeEntry::HELP)),
                ("where".to_owned(), Js::string(ThemeEntry::WHERE)),
                (
                    "synonyms".to_owned(),
                    Js::Arr(
                        ThemeEntry::SYNONYMS
                            .iter()
                            .map(|word| Js::string(word))
                            .collect(),
                    ),
                ),
                ("tier".to_owned(), Js::string(ThemeEntry::TIER)),
                ("allowed".to_owned(), Js::string(ThemeEntry::ALLOWED)),
                ("read".to_owned(), Js::Str(entry.read())),
                ("current".to_owned(), entry.current().to_js()),
            ])
            .stringify(false)
        }
        "entryWrite" => {
            let wear = ToolWear::from_js(&text_of(&op["value"])).expect("a wear");
            let said = tool.entry(person).write(&wear, *now, &mut |person, skin| {
                calls.push(match skin {
                    Some(skin) => format!("changed {person} {skin}"),
                    None => format!("changed {person}"),
                });
            })?;
            said.map_or(Js::Null, Js::Str).stringify(false)
        }
        "overview" => {
            reply_js(&tool.overview(person, op.get("id").map(text_of).as_ref())).stringify(false)
        }
        "wanted" => asked_js(tool.wanted(person, &text_of(&op["body"]))).stringify(false),
        "undo" => asked_js(tool.undo(person, &text_of(&op["body"]))).stringify(false),
        "toolHistory" => reply_js(&tool.history(person, *now)).stringify(false),
        "toolAddAsset" => {
            let listed = |key: &str| -> Vec<String> {
                sources[key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|path| rooted(path.as_str().unwrap()))
                    .collect()
            };
            let Js::Obj(given) = text_of(&op["body"]) else {
                panic!("body")
            };
            let body = Js::Obj(
                given
                    .into_iter()
                    .map(|(key, value)| match value {
                        Js::Str(text) => (key, Js::Str(rooted(&text))),
                        other => (key, other),
                    })
                    .collect(),
            );
            reply_js(&tool.add_asset(
                person,
                &body,
                &listed("roots"),
                &listed("attachments"),
                &open_message_file,
            )?)
            .stringify(false)
        }
        // the folder, from outside
        "setNow" => {
            *now = op["now"].as_i64().unwrap();
            "null".to_owned()
        }
        "write" => {
            let path = root.join(text("path"));
            std::fs::create_dir_all(path.parent().unwrap()).expect("parents");
            std::fs::write(&path, bytes_of(op)).expect("write");
            "null".to_owned()
        }
        "delete" => {
            let path = root.join(text("path"));
            assert!(path.starts_with(root));
            crate::move_freeze::remove_whole(&path).expect("delete");
            "null".to_owned()
        }
        "chmod" => {
            use std::os::unix::fs::PermissionsExt;
            let mode = op["mode"].as_u64().unwrap() as u32;
            std::fs::set_permissions(
                root.join(text("path")),
                std::fs::Permissions::from_mode(mode),
            )
            .expect("chmod");
            "null".to_owned()
        }
        "snapshot" => crate::js::stringify_raw(&folder(root)),
        other => panic!("unknown op {other}"),
    })
}

fn replay(only: impl Fn(&str) -> bool) -> usize {
    let mut count = 0;
    for case in cases("scenarios") {
        let name = case["name"].as_str().unwrap();
        if !only(name) {
            continue;
        }
        let input = &case["input"];
        let root = TempFolder::new("themes");
        apply_setup_as(root.path(), &input["setup"], 0o755);
        let store = ThemeStore::new(&root.path().join("data"));
        let mut now = recorded()["now"].as_i64().unwrap();
        let mut calls = Vec::new();
        let ops = input["ops"].as_array().unwrap();
        let steps = case["output"]["steps"].as_array().unwrap();
        assert_eq!(ops.len(), steps.len());
        for (op, want) in ops.iter().zip(steps) {
            let got = match step(
                root.path(),
                &store,
                op,
                &mut now,
                &input["sources"],
                &mut calls,
            ) {
                Ok(text) => json!({ "text": brief(unrooted(root.path(), &text)) }),
                Err(_) => json!({ "throws": true }),
            };
            let mut got = got;
            if !calls.is_empty() {
                got["calls"] = json!(std::mem::take(&mut calls));
            }
            // The original's error code is kept for the reader, not compared.
            let mut want = want.clone();
            if let Some(fields) = want.as_object_mut() {
                fields.remove("code");
            }
            assert_eq!(got, want, "{name}: {op}");
            count += 1;
        }
        assert_eq!(folder(root.path()), case["output"]["after"], "{name}");
    }
    count
}

#[test]
fn the_store_leaves_the_folder_as_the_original_leaves_it() {
    assert_eq!(replay(|name| !name.starts_with("tool:")), 1166 - TOOL_STEPS);
}

#[test]
fn the_tool_answers_a_bot_as_the_original_answers() {
    assert_eq!(replay(|name| name.starts_with("tool:")), TOOL_STEPS);
}

/// How many of the recorded steps are in scenarios of the tool.
const TOOL_STEPS: usize = 275;

/// The paths the store deletes or overwrites are named only by a person's folder (never the key
/// itself unless it is plain) and a checked id: nothing a caller sends reaches outside
/// `<data dir>/themes`.
#[test]
fn nothing_outside_the_themes_folder_is_deleted_or_written() {
    let root = TempFolder::new("themes");
    apply_setup_as(
        root.path(),
        &json!([
            { "path": "outside/keep.txt", "text": "kept" },
            { "path": "outside/theme.json", "text": "{\"name\":\"Outside\"}" },
            { "path": "outside/assets/a.png", "hex": "89504e47" },
            { "path": "data/bots.json", "text": "[]" },
            { "path": "data/themes/owner/neon/theme.json", "text": "{\"name\":\"Neon\"}" },
            { "path": "data/themes/owner/out", "link": "../../../outside" },
        ]),
        0o755,
    );
    let store = ThemeStore::new(&root.path().join("data"));
    let before = snapshot(&root.path().join("outside"));
    let absolute = root.path().join("outside").to_string_lossy().into_owned();
    let neon = theme_of("{\"name\":\"Neon\"}");
    let hostile = [
        "..",
        "../..",
        "../../..",
        "../../../outside",
        ".",
        "",
        "/",
        "neon/..",
        "neon/../../..",
        "out/..",
        absolute.as_str(),
    ];
    for person in [
        "owner",
        "..",
        "../..",
        "/",
        absolute.as_str(),
        "owner/../..",
    ] {
        for id in hostile {
            store.remove(person, id, 0).expect("remove");
            assert!(store.save(person, id, &neon).expect("save").is_err());
            assert!(
                store
                    .add_asset(person, id, "a.png", &[0x89, 0x50, 0x4e, 0x47])
                    .expect("add")
                    .is_err()
            );
            assert!(store.asset(person, id, "a.png").is_none());
            assert!(store.read(person, id).is_none());
        }
        for name in [
            "../a.png",
            "/a.png",
            "a/../b.png",
            "..",
            "a.png/..",
            &absolute,
        ] {
            assert!(
                store
                    .add_asset("owner", "neon", name, &[0x89, 0x50, 0x4e, 0x47])
                    .expect("add")
                    .is_err()
            );
            assert!(store.asset(person, "neon", name).is_none());
        }
    }
    // A theme folder that is a link: removing it unlinks it and leaves what it pointed at.
    store.remove("owner", "out", 0).expect("remove a link");
    assert_eq!(snapshot(&root.path().join("outside")), before);
    assert!(root.path().join("data/bots.json").exists());
    assert!(
        root.path()
            .join("data/themes/owner/neon/theme.json")
            .exists()
    );
    assert!(!root.path().join("data/themes/owner/out").exists());
}
