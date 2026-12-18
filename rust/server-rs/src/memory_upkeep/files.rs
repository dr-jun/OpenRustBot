//! The memory files upkeep writes, as `server/workspace.ts` writes them: an entry added to or
//! changed in `MEMORY.md` (`updateMemory`, with the move to the archive when the file outgrows its
//! budget), a topic file, the archive; and the list of what the person asked to forget
//! (`isForgotten`, `server/profile-learned.ts`).
//!
//! Every write goes through [`crate::store::write_atomic`] (temp file, fsync, rename, mode `0600`)
//! after secrets are masked, and is then indexed for recall when a database is given.
//!
//! Not ported: `readMemoryOnlyFromRegularFiles` (a Cloud home refuses memory files that are links;
//! Profile A reads through them, as here).

use std::path::Path;
use std::sync::OnceLock;

use openmausbot_storage::db::MessageDb;
use regex::Regex;

use super::entries::{
    MemoryEntryLine, always_core, is_expired, is_memory_date, parse_memory_entries,
    passage_matcher, until_mark,
};
use super::json::{Js, parse};
use super::text::{WS, js_first_line_end};
use crate::js::{trim, utf16_len};
use crate::redact::redact_secrets_in_text;
use crate::store::{Res, write_atomic};
use crate::workspace::{
    MEMORY_MAX_BYTES, MEMORY_MAX_LINES, clean_source, ensure_workspace, index_written_memory_file,
    is_memory_seed, is_memory_topic_name, memory_date, memory_line_count, workspace_dir,
};

pub const MEMORY_ENTRY_MAX_CHARS: usize = 1_000;
pub const MEMORY_ENTRY_MAX_LINES: usize = 20;
pub const ARCHIVE_TOPIC: &str = "archive.md";
const SEP: &str = " · ";

/// Where a bot's memory lives and how its writes are dated: the data directory, the recall index
/// (when there is one) and the time zone local days are told in.
#[derive(Clone, Copy)]
pub struct MemoryFiles<'a> {
    pub data_dir: &'a Path,
    pub db: Option<&'a MessageDb>,
    pub tz: &'a jiff::tz::TimeZone,
}

/// `readFileSync(path, "utf8")`: bytes that are not UTF-8 read as U+FFFD, never as an error.
fn read_utf8(path: &Path) -> std::io::Result<String> {
    Ok(String::from_utf8_lossy(&std::fs::read(path)?).into_owned())
}

/// `memoryOverBudget` (`server/workspace.ts:157-159`).
pub fn memory_over_budget(text: &str) -> bool {
    memory_line_count(text) > MEMORY_MAX_LINES || text.len() > MEMORY_MAX_BYTES
}

/// `normaliseEntryText` (`server/workspace.ts:298-302`), with the original's bullet rule (ASCII
/// digits, JavaScript's `\s`).
fn normalise_entry_text(text: &str) -> String {
    static BULLET: OnceLock<Regex> = OnceLock::new();
    static AROUND_NEWLINE: OnceLock<Regex> = OnceLock::new();
    static BLANKS: OnceLock<Regex> = OnceLock::new();
    let bullet = BULLET.get_or_init(|| {
        Regex::new(&format!(r"^(?:[-*•]|[0-9]+[.)])[{WS}]+")).expect("bullet regex")
    });
    let around_newline = AROUND_NEWLINE
        .get_or_init(|| Regex::new(&format!(r"[{WS}]*\n[{WS}]*")).expect("newline regex"));
    let blanks = BLANKS.get_or_init(|| Regex::new(r"[ \t]+").expect("blanks regex"));
    let trimmed = bullet.replace(trim(text), "");
    if trimmed.contains("```") {
        return trimmed.replace('\n', "\n  ");
    }
    blanks
        .replace_all(&around_newline.replace_all(&trimmed, " "), " ")
        .into_owned()
}

/// `parseEntry` (`server/workspace.ts:318-321`): a dated line as its prefix and the rest. A line
/// that still ends in `\r` is not one (JavaScript's `.` stops there), as in the original.
fn parse_entry(line: &str) -> Option<(&str, &str)> {
    static DATED: OnceLock<Regex> = OnceLock::new();
    let re = DATED.get_or_init(|| {
        Regex::new(
            r"^(- [0-9]{4}-[0-9]{2}-[0-9]{2} · (?:from [^·\n]* · )?)([^\n\r\u{2028}\u{2029}]*)$",
        )
        .expect("dated entry regex")
    });
    let caps = re.captures(line)?;
    Some((caps.get(1)?.as_str(), caps.get(2)?.as_str()))
}

/// What `updateMemory` is asked: `append` with text, `replace` or `supersede` with text and
/// oldText, or `remove` with oldText.
#[derive(Debug, Clone, Copy, Default)]
pub struct MemoryUpdate<'a> {
    pub action: &'a str,
    pub text: Option<&'a str>,
    pub old_text: Option<&'a str>,
    pub until: Option<&'a str>,
}

/// `MemoryUpdateResult` (`server/workspace.ts:278-280`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryUpdateResult {
    Ok {
        truncated: bool,
        entry: Option<String>,
        moved: Vec<String>,
    },
    Invalid(String),
    Conflict(String),
}

impl MemoryUpdateResult {
    pub fn ok(&self) -> bool {
        matches!(self, Self::Ok { .. })
    }
}

impl MemoryFiles<'_> {
    /// `readRaw` (`server/memory-upkeep.ts:209-215`): a file of the bot's workspace, `None` when it
    /// cannot be read.
    pub fn read_raw(&self, bot_id: &str, relative: &str) -> Option<String> {
        read_utf8(&workspace_dir(self.data_dir, bot_id).join(relative)).ok()
    }

    /// `memoryDate(now)`: the local day.
    pub fn today(&self, now_ms: i64) -> String {
        memory_date(now_ms, self.tz)
    }

    /// `memoryEntry` (`server/workspace.ts:313-316`): the line an entry is written as.
    pub fn memory_entry(
        &self,
        text: &str,
        source: Option<&str>,
        now_ms: i64,
        until: Option<&str>,
    ) -> String {
        static UNTIL_TAIL: OnceLock<Regex> = OnceLock::new();
        let until_tail = UNTIL_TAIL.get_or_init(|| {
            Regex::new(r" · until [0-9]{4}-[0-9]{2}-[0-9]{2}$").expect("until tail regex")
        });
        let source = clean_source(source);
        let from = if source.is_empty() {
            String::new()
        } else {
            format!("from {source}{SEP}")
        };
        format!(
            "- {}{SEP}{from}{}{}",
            self.today(now_ms),
            until_tail.replace(&normalise_entry_text(text), ""),
            until_mark(until)
        )
    }

    /// `writeMemoryFile` (`server/workspace.ts:199-205`).
    pub fn write_memory_file(&self, bot_id: &str, text: &str, now_ms: i64) -> Res<()> {
        ensure_workspace(self.data_dir, bot_id, None)?;
        write_atomic(
            &workspace_dir(self.data_dir, bot_id).join("MEMORY.md"),
            &redact_secrets_in_text(text),
        )?;
        index_written_memory_file(
            self.db,
            self.data_dir,
            bot_id,
            "MEMORY.md",
            &self.today(now_ms),
        );
        Ok(())
    }

    /// `writeMemoryTopic` (`server/workspace.ts:527-532`). The name is checked first: no slashes,
    /// no leading dot.
    pub fn write_memory_topic(&self, bot_id: &str, name: &str, text: &str, now_ms: i64) -> Res<()> {
        if !is_memory_topic_name(name) {
            return Err("invalid topic name".to_owned());
        }
        ensure_workspace(self.data_dir, bot_id, None)?;
        write_atomic(
            &workspace_dir(self.data_dir, bot_id)
                .join("memory")
                .join(name),
            &redact_secrets_in_text(text),
        )?;
        index_written_memory_file(
            self.db,
            self.data_dir,
            bot_id,
            &format!("memory/{name}"),
            &self.today(now_ms),
        );
        Ok(())
    }

    /// `appendMemoryArchive` (`server/workspace.ts:431-439`). An archive that exists and cannot be
    /// read fails the write instead of being replaced.
    pub fn append_memory_archive(&self, bot_id: &str, lines: &[String], now_ms: i64) -> Res<()> {
        let path = workspace_dir(self.data_dir, bot_id)
            .join("memory")
            .join(ARCHIVE_TOPIC);
        let head = match read_utf8(&path) {
            Ok(head) => head,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let newline = if !head.is_empty() && !head.ends_with('\n') {
            "\n"
        } else {
            ""
        };
        self.write_memory_topic(
            bot_id,
            ARCHIVE_TOPIC,
            &format!("{head}{newline}{}\n", lines.join("\n")),
            now_ms,
        )
    }

    /// `updateMemory` (`server/workspace.ts:330-403`). `Err` is where the original throws (the
    /// file cannot be read or written); a refused request is `Invalid` or `Conflict`.
    pub fn update_memory(
        &self,
        bot_id: &str,
        update: MemoryUpdate<'_>,
        source: Option<&str>,
        now_ms: i64,
    ) -> Res<MemoryUpdateResult> {
        static ENTRY_MARKS: OnceLock<Regex> = OnceLock::new();
        static UPDATED_MARK: OnceLock<Regex> = OnceLock::new();
        static TYPED_PREFIX: OnceLock<Regex> = OnceLock::new();
        static BULLET: OnceLock<Regex> = OnceLock::new();
        let entry_marks = ENTRY_MARKS.get_or_init(|| {
            Regex::new(r" · (?:updated|confirmed|until|expired|superseded|moved) [0-9]{4}-[0-9]{2}-[0-9]{2}")
                .expect("entry marks regex")
        });
        let updated_mark = UPDATED_MARK.get_or_init(|| {
            Regex::new(r" · updated [0-9]{4}-[0-9]{2}-[0-9]{2}$").expect("updated mark regex")
        });
        let typed_prefix = TYPED_PREFIX.get_or_init(|| {
            Regex::new(&format!(
                r"^[{WS}]*- [0-9]{{4}}-[0-9]{{2}}-[0-9]{{2}} · (?:from [^·\n]* · )?"
            ))
            .expect("typed prefix regex")
        });
        let bullet = BULLET.get_or_init(|| {
            Regex::new(&format!(r"^(?:[-*•]|[0-9]+[.)])[{WS}]+")).expect("bullet regex")
        });

        let action = update.action;
        let needs_text = action != "remove";
        let needs_old = action != "append";
        let blank = |text: Option<&str>| text.is_none_or(|text| trim(text).is_empty());
        if !matches!(action, "append" | "replace" | "remove" | "supersede")
            || (needs_text && blank(update.text))
            || (!needs_text && update.text.is_some())
            || (needs_old && blank(update.old_text))
            || (!needs_old && update.old_text.is_some())
        {
            return Ok(MemoryUpdateResult::Invalid("Use append with text, replace or supersede with text and oldText, or remove with oldText.".to_owned()));
        }
        if let Some(text) = update.text {
            let chars = utf16_len(text);
            let lines = text.split('\n').count();
            if chars > MEMORY_ENTRY_MAX_CHARS || lines > MEMORY_ENTRY_MAX_LINES {
                return Ok(MemoryUpdateResult::Invalid(format!(
                    "text is {chars} characters over {lines} lines; keep it to one fact of at most {MEMORY_ENTRY_MAX_CHARS} characters and {MEMORY_ENTRY_MAX_LINES} lines."
                )));
            }
        }
        if let Some(until) = update.until
            && (!is_memory_date(until) || (action != "append" && action != "supersede"))
        {
            return Ok(MemoryUpdateResult::Invalid("until is a YYYY-MM-DD date, the last day the fact holds, and goes with append or supersede.".to_owned()));
        }
        let until = update.until.filter(|until| !until.is_empty());
        let text = update.text.map(redact_secrets_in_text);
        let dir = ensure_workspace(self.data_dir, bot_id, None)?;
        // Not a fallback to empty: a failed read must never become an overwrite of old notes.
        let memory_file = dir.join("MEMORY.md");
        let raw = read_utf8(&memory_file).map_err(|e| format!("{}: {e}", memory_file.display()))?;
        let current = if is_memory_seed(&raw) {
            ""
        } else {
            raw.as_str()
        };
        let today = self.today(now_ms);
        let append_entry = |base: &str, entry: &str| {
            let newline = if !base.is_empty() && !base.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            format!("{base}{newline}{entry}\n")
        };
        let mut entry: Option<String> = None;
        let next: String;
        if action == "append" {
            let line = self.memory_entry(text.as_deref().unwrap_or(""), source, now_ms, until);
            next = append_entry(current, &line);
            entry = Some(line);
        } else {
            let old_text = update.old_text.unwrap_or("");
            let conflict = || {
                Ok(MemoryUpdateResult::Conflict("oldText must match exactly once in the latest memory. Re-read MEMORY.md and retry with a current, unique passage.".to_owned()))
            };
            let Some(index) = current.find(old_text) else {
                return conflict();
            };
            let after_first = index + current[index..].chars().next().map_or(1, char::len_utf8);
            if current[after_first..].contains(old_text) {
                return conflict();
            }
            let old_end = index + old_text.len();
            let multiline = old_text.contains('\n');
            // `lineSpan`: only read when oldText is on one line.
            let start = current[..index].rfind('\n').map_or(0, |at| at + 1);
            let end = current[old_end..]
                .find('\n')
                .map_or(current.len(), |at| old_end + at);
            let (line, parsed) = if multiline {
                ("", None)
            } else {
                let line = &current[start..end];
                (line, parse_entry(line))
            };
            let replace_line = |replacement: &str| {
                format!("{}{replacement}{}", &current[..start], &current[end..])
            };
            let without_old = if parsed.is_some() {
                format!("{}{}", &line[..index - start], &line[old_end - start..])
            } else {
                String::new()
            };
            let nothing_left = parsed.is_some()
                && parse_entry(&without_old).is_some_and(|(_, body)| {
                    trim(&entry_marks.replace_all(body, "").replace("~~", "")).is_empty()
                });
            if action == "remove" && nothing_left {
                // Only a date and a source would be left: that entry is gone, not a blank note.
                let after = if current[end..].starts_with('\n') {
                    end + 1
                } else {
                    end
                };
                next = format!("{}{}", &current[..start], &current[after..]);
            } else if action == "remove" {
                let mut removed = format!("{}{}", &current[..index], &current[old_end..]);
                let at_line_start = index == 0 || removed[..index].ends_with('\n');
                if at_line_start && removed[index..].starts_with('\n') {
                    removed.remove(index);
                }
                next = removed;
            } else if action == "supersede" {
                if multiline {
                    return Ok(MemoryUpdateResult::Invalid("supersede works on one entry line at a time; give oldText from a single entry.".to_owned()));
                }
                let unbulleted = bullet.replace(line, "");
                let body = parsed.map_or(unbulleted.as_ref(), |(_, body)| body);
                if body.starts_with("~~") {
                    return Ok(MemoryUpdateResult::Conflict("That entry is already struck through. Replace or remove it, or append the new fact on its own.".to_owned()));
                }
                let prefix = match parsed {
                    Some((prefix, _)) => prefix,
                    None if line == body => "",
                    None => "- ",
                };
                let struck = format!("{prefix}~~{body}~~{SEP}superseded {today}");
                let added = self.memory_entry(text.as_deref().unwrap_or(""), source, now_ms, until);
                next = append_entry(&replace_line(&struck), &added);
                entry = Some(added);
            } else if let Some((prefix, _)) = parsed {
                let text = text.as_deref().unwrap_or("");
                let swapped = format!(
                    "{}{}{}",
                    &line[..index - start],
                    typed_prefix.replace(text, ""),
                    &line[old_end - start..]
                );
                let body = match parse_entry(&swapped) {
                    Some((_, body)) => body.to_owned(),
                    None => normalise_entry_text(&swapped),
                };
                let replaced = format!(
                    "{prefix}{}{SEP}updated {today}",
                    updated_mark.replace(&body, "")
                );
                next = replace_line(&replaced);
                entry = Some(replaced);
            } else {
                next = format!(
                    "{}{}{}",
                    &current[..index],
                    text.as_deref().unwrap_or(""),
                    &current[old_end..]
                );
            }
        }
        let (room, moved) = make_room(&next, &today, entry.as_deref());
        // Archive first: a line never leaves MEMORY.md before it is in the archive.
        if !moved.is_empty() {
            let dated: Vec<String> = moved
                .iter()
                .map(|block| {
                    let first = js_first_line_end(block);
                    format!("{}{SEP}moved {today}{}", &block[..first], &block[first..])
                })
                .collect();
            self.append_memory_archive(bot_id, &dated, now_ms)?;
        }
        self.write_memory_file(bot_id, &room, now_ms)?;
        Ok(MemoryUpdateResult::Ok {
            truncated: memory_over_budget(&room),
            entry,
            moved,
        })
    }
}

/// `makeRoom` (`server/workspace.ts:405-428`): when the text is over its budget, the entries that
/// leave it, oldest first within struck, then expired, then the rest (never the entry just written,
/// never a health fact that still holds), and only if moving them all would bring it under.
fn make_room(text: &str, today: &str, keep: Option<&str>) -> (String, Vec<String>) {
    if !memory_over_budget(text) {
        return (text.to_owned(), Vec::new());
    }
    let all: Vec<&str> = text.split('\n').collect();
    let kept = keep.map(|keep| {
        let first = keep.split('\n').next().unwrap_or("");
        first.strip_suffix('\r').unwrap_or(first)
    });
    let group = |e: &MemoryEntryLine| {
        if e.struck {
            0
        } else if is_expired(e, today) {
            1
        } else {
            2
        }
    };
    let mut order: Vec<MemoryEntryLine> = parse_memory_entries(text)
        .into_iter()
        .filter(|e| Some(e.raw.as_str()) != kept && (group(e) < 2 || !always_core(&e.body)))
        .collect();
    order.sort_by(|a, b| {
        group(a)
            .cmp(&group(b))
            .then_with(|| a.date.cmp(&b.date))
            .then(a.line.cmp(&b.line))
    });
    let block = |e: &MemoryEntryLine| all[e.line..e.end].join("\n");
    let size = |e: &MemoryEntryLine| block(e).len() + 1;
    let mut lines = memory_line_count(text) as i64;
    let mut bytes = text.len() as i64;
    let movable_lines: i64 = order.iter().map(|e| (e.end - e.line) as i64).sum();
    let movable_bytes: i64 = order.iter().map(|e| size(e) as i64).sum();
    if lines - movable_lines > MEMORY_MAX_LINES as i64
        || bytes - movable_bytes > MEMORY_MAX_BYTES as i64
    {
        return (text.to_owned(), Vec::new());
    }
    let mut out: Vec<&MemoryEntryLine> = Vec::new();
    for e in &order {
        if lines <= MEMORY_MAX_LINES as i64 && bytes <= MEMORY_MAX_BYTES as i64 {
            break;
        }
        out.push(e);
        lines -= (e.end - e.line) as i64;
        bytes -= size(e) as i64;
    }
    let gone: std::collections::HashSet<usize> = out.iter().flat_map(|e| e.line..e.end).collect();
    out.sort_by_key(|e| e.line);
    let kept_lines: Vec<&str> = all
        .iter()
        .enumerate()
        .filter(|(index, _)| !gone.contains(index))
        .map(|(_, line)| *line)
        .collect();
    (kept_lines.join("\n"), out.into_iter().map(block).collect())
}

/// `isForgotten` (`server/profile-learned.ts:105-107`): whether a fact mentions something the
/// person asked a bot to forget, read from `profile-learned.json` each time.
pub fn is_forgotten(data_dir: &Path, text: &str) -> bool {
    let Ok(raw) = read_utf8(&data_dir.join("profile-learned.json")) else {
        return false;
    };
    let Some(parsed) = parse(&raw) else {
        return false;
    };
    let Some(forgotten) = parsed.get("forgotten").and_then(Js::as_array) else {
        return false;
    };
    forgotten
        .iter()
        .filter_map(Js::as_str)
        .filter_map(passage_matcher)
        .any(|matcher| matcher.matches(text))
}
