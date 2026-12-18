//! Recall queries, `latestSaidByBot`, and `memory_files` FTS5 indexing (`server/message-db.ts:703-982`).

use std::sync::OnceLock;

use regex::Regex;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter};

use crate::cjk::{cjk_search_text, cjk_token_parts, fts_phrase, has_cjk, without_search_marks};
use crate::db::MessageDb;
use crate::error::StorageError;
use crate::js::js_trim;

const PEER_NOTE_HEAD_CHARS: usize = 160;
const SNIPPET_TOKENS: i64 = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    All,
    Any,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecallHit {
    pub thread_id: String,
    pub message_id: String,
    pub at: i64,
    pub role: String,
    pub kind: Option<String>,
    pub snippet: String,
    pub from: Option<String>,
    pub peer: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadLatest {
    pub thread_id: String,
    pub message_id: String,
    pub at: i64,
    pub head: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryFileStat {
    pub path: String,
    pub mtime_ms: i64,
    pub bytes: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryHit {
    pub file: String,
    pub snippet: String,
    pub at: i64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RecallRange {
    pub since: Option<i64>,
    pub until: Option<i64>,
}

const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "did", "do", "for", "from", "had", "has",
    "have", "how", "i", "in", "is", "it", "its", "of", "on", "or", "that", "the", "this", "to",
    "was", "we", "were", "what", "when", "where", "which", "who", "why", "with", "you", "your",
];

const RECALL_FILLER: &[&str] = &[
    "about", "again", "also", "any", "anything", "can", "could", "does", "don't", "know", "me",
    "my", "please", "remember", "remind", "should", "tell", "there", "they", "us", "would", "hi",
    "hello", "hey", "thanks", "thank", "ok", "okay", "yes", "yeah", "no", "i'm", "im", "i've",
    "i'll", "i'd", "you're", "quick", "just",
];

fn is_stop_word(token: &str) -> bool {
    STOP_WORDS.contains(&token)
}

fn is_recall_filler(token: &str) -> bool {
    RECALL_FILLER.contains(&token)
}

fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\x0B' | '\x0C' | '\r' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

fn is_cjk_split_punct(c: char) -> bool {
    matches!(
        c,
        '、' | '。'
            | '！'
            | '？'
            | '；'
            | '：'
            | '，'
            | '（'
            | '）'
            | '【'
            | '】'
            | '《'
            | '》'
            | '〈'
            | '〉'
            | '「'
            | '」'
            | '『'
            | '』'
    )
}

fn is_inline_sep(c: char) -> bool {
    matches!(c, '/' | ',' | ';' | ':' | '.' | '—' | '–' | '-')
}

fn is_trim_punct(c: char) -> bool {
    is_js_space(c)
        || matches!(
            c,
            '.' | ','
                | ';'
                | ':'
                | '!'
                | '?'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '\''
                | '`'
                | '“'
                | '”'
                | '‘'
                | '’'
        )
}

fn unicode_letter_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex.
    RE.get_or_init(|| Regex::new(r"^\p{L}$").expect("letter regex"))
}

fn has_letter_or_num_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex.
    RE.get_or_init(|| Regex::new(r"[\p{L}\p{N}]").expect("letter/num regex"))
}

fn only_letter_or_num_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex.
    RE.get_or_init(|| Regex::new(r"^[\p{L}\p{N}]+$").expect("only letter/num regex"))
}

fn four_plus_letters_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex.
    RE.get_or_init(|| Regex::new(r"^\p{L}{4,}$").expect("four+ letters regex"))
}

fn is_unicode_letter(c: char) -> bool {
    let mut buf = [0u8; 4];
    unicode_letter_re().is_match(c.encode_utf8(&mut buf))
}

fn collapse_js_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for c in s.chars() {
        if is_js_space(c) {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(c);
            in_ws = false;
        }
    }
    js_trim(&out).to_owned()
}

/// Splits `query` identically to:
/// `query.split(/[\s、。！？；：，（）【】《》〈〉「」『』]+|(?<=\p{L})[/,;:.—–-]+(?=\p{L})/u)`.
fn split_recall_raw(query: &str) -> Vec<&str> {
    let chars: Vec<(usize, char)> = query.char_indices().collect();
    let n = chars.len();
    let mut parts = Vec::new();
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i < n {
        let (byte_pos, ch) = chars[i];
        if is_js_space(ch) || is_cjk_split_punct(ch) {
            parts.push(&query[seg_start..byte_pos]);
            while i < n && (is_js_space(chars[i].1) || is_cjk_split_punct(chars[i].1)) {
                i += 1;
            }
            seg_start = if i < n { chars[i].0 } else { query.len() };
            continue;
        }
        if is_inline_sep(ch) && i > 0 && is_unicode_letter(chars[i - 1].1) {
            let mut j = i;
            while j < n && is_inline_sep(chars[j].1) {
                j += 1;
            }
            if j < n && is_unicode_letter(chars[j].1) {
                parts.push(&query[seg_start..byte_pos]);
                seg_start = chars[j].0;
                i = j;
                continue;
            }
        }
        i += 1;
    }
    parts.push(&query[seg_start..]);
    parts
}

fn trim_token(raw: &str) -> String {
    let no_quotes = raw.replace('"', "");
    no_quotes.trim_matches(is_trim_punct).to_lowercase()
}

/// Port of `recallTerms` (`server/message-db.ts:757-771`).
pub fn recall_terms(query: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut bigrams: Vec<String> = Vec::new();
    for raw in split_recall_raw(query) {
        let (other, bgs) = if has_cjk(raw) {
            let parts = cjk_token_parts(&raw.to_lowercase());
            (parts.other, parts.bigrams)
        } else {
            (vec![raw.to_owned()], Vec::new())
        };
        for pair in bgs {
            if !bigrams.contains(&pair) {
                bigrams.push(pair);
            }
        }
        for raw_other in other {
            let token = trim_token(&raw_other);
            if token.encode_utf16().count() < 2 && !token.bytes().any(|b| b.is_ascii_digit()) {
                continue;
            }
            if !has_letter_or_num_re().is_match(&token) {
                continue;
            }
            if is_stop_word(&token) || is_recall_filler(&token) {
                continue;
            }
            if !out.contains(&token) {
                out.push(token);
            }
        }
    }
    out.truncate(16);
    bigrams.truncate(24);
    out.extend(bigrams);
    out
}

/// Port of `recallMatchTerm` (`server/message-db.ts:740-746`).
pub fn recall_match_term(term: &str) -> Option<String> {
    if !only_letter_or_num_re().is_match(term) {
        return None;
    }
    if has_cjk(term) {
        return Some(fts_phrase(term));
    }
    if !four_plus_letters_re().is_match(term) {
        return Some(format!("\"{term}\""));
    }
    let stem = if term.encode_utf16().count() > 4 && term.ends_with('s') && !term.ends_with("ss") {
        &term[..term.len() - 1]
    } else {
        term
    };
    Some(format!("\"{stem}\"*"))
}

/// Port of `ftsQuery` (`server/message-db.ts:725-737`).
pub fn fts_query(query: &str, mode: SearchMode) -> Option<String> {
    let tokens: Vec<String> = query
        .split(is_js_space)
        .map(|token| js_trim(&token.replace('"', "")).to_owned())
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.is_empty() {
        return None;
    }
    if mode == SearchMode::Any {
        let terms: Vec<String> = recall_terms(query)
            .into_iter()
            .filter_map(|t| recall_match_term(&t))
            .collect();
        return if terms.is_empty() {
            None
        } else {
            Some(terms.join(" OR "))
        };
    }
    let content: Vec<&String> = tokens
        .iter()
        .filter(|token| !is_stop_word(&token.to_lowercase()))
        .collect();
    let chosen: Vec<&String> = if content.is_empty() {
        tokens.iter().collect()
    } else {
        content
    };
    Some(
        chosen
            .into_iter()
            .map(|t| fts_phrase(t))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Port of `peerProvenanceAuthor` (`server/peer-provenance.ts:194-197`).
pub fn peer_provenance_author(text: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex. The original's `.` stops at `\r`, U+2028 and U+2029 as well as `\n`.
    let re = RE.get_or_init(|| {
        Regex::new(r"^\[(?:Message from @([^\n\r\x{2028}\x{2029}]+?), another bot in this OpenMausBot workspace|From @([^\n\r\x{2028}\x{2029}]+?) \(bot\) · message · )")
            .expect("peer provenance author regex")
    });
    let caps = re.captures(text)?;
    caps.get(1)
        .or_else(|| caps.get(2))
        .map(|m| m.as_str().to_owned())
}

/// `LATEST_SAID_BY_BOT_SQL` (`server/message-db.ts:905-913`).
const LATEST_SAID_BY_BOT_SQL: &str = "\
WITH latest(thread_id, id) AS MATERIALIZED (\
SELECT j.value, (SELECT m2.id FROM messages m2 \
WHERE m2.thread_id = j.value AND m2.kind = 'text' AND m2.role = 'bot' AND m2.text IS NOT NULL AND m2.at >= ? \
AND (json_extract(m2.json, '$.from.botId') IS NULL OR json_extract(m2.json, '$.from.botId') = ?) \
ORDER BY m2.at DESC LIMIT 1) FROM json_each(?) j) \
SELECT m.thread_id, m.id, m.at, substr(m.text, 1, 400) AS head \
FROM latest CROSS JOIN messages m ON m.thread_id = latest.thread_id AND m.id = latest.id \
WHERE latest.id IS NOT NULL ORDER BY m.at DESC LIMIT ?";

impl MessageDb {
    /// Port of `latestSaidByBot` (`server/message-db.ts:915-926`).
    pub fn latest_said_by_bot(
        &self,
        thread_ids: &[String],
        bot_id: &str,
        since: i64,
        limit: usize,
    ) -> Result<Vec<ThreadLatest>, StorageError> {
        if thread_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut unique: Vec<&str> = Vec::with_capacity(thread_ids.len());
        for id in thread_ids {
            if !unique.contains(&id.as_str()) {
                unique.push(id.as_str());
            }
        }
        let ids_json =
            serde_json::to_string(&unique).map_err(|e| StorageError::unsupported(e.to_string()))?;
        let mut stmt = self.connection().prepare_cached(LATEST_SAID_BY_BOT_SQL)?;
        let rows = stmt.query_map(params![since, bot_id, ids_json, limit as i64], |row| {
            let head: String = row.get(3)?;
            Ok(ThreadLatest {
                thread_id: row.get(0)?,
                message_id: row.get(1)?,
                at: row.get(2)?,
                head: collapse_js_ws(&head),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Port of `recallMessages` (`server/message-db.ts:820-858`).
    pub fn recall_messages(
        &self,
        query: &str,
        thread_ids: &[String],
        limit: usize,
        range: Option<RecallRange>,
        mode: SearchMode,
    ) -> Result<Vec<RecallHit>, StorageError> {
        let Some(matched) = fts_query(query, mode) else {
            return Ok(Vec::new());
        };
        if thread_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; thread_ids.len()].join(", ");
        let mut window_sql = String::new();
        let mut args: Vec<SqlValue> = Vec::with_capacity(thread_ids.len() + 4);
        args.push(SqlValue::Text(matched));
        for id in thread_ids {
            args.push(SqlValue::Text(id.clone()));
        }
        if let Some(range) = range {
            if let Some(since) = range.since {
                window_sql.push_str(" AND m.at >= ?");
                args.push(SqlValue::Integer(since));
            }
            if let Some(until) = range.until {
                window_sql.push_str(" AND m.at <= ?");
                args.push(SqlValue::Integer(until));
            }
        }
        args.push(SqlValue::Integer(limit as i64));
        let sql = format!(
            "SELECT m.thread_id, m.id, m.at, m.role, m.kind, json_extract(m.json, '$.from.name') AS from_name, \
             json_extract(m.json, '$.peerAsk.name') AS peer_name, substr(m.text, 1, {PEER_NOTE_HEAD_CHARS}) AS head, \
             snippet(messages_fts, 0, '[', ']', '…', {SNIPPET_TOKENS}) AS snippet \
             FROM messages_fts JOIN messages m ON m.rowid = messages_fts.rowid \
             WHERE messages_fts MATCH ? AND m.kind IN ('text', 'digest') AND m.thread_id IN ({placeholders}){window_sql} \
             ORDER BY (m.kind = 'digest'), bm25(messages_fts), m.at DESC LIMIT ?"
        );
        let mut stmt = self.connection().prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args.iter()), |row| {
            let kind_raw: String = row.get(4)?;
            let from_name: Option<String> = row.get(5)?;
            let peer_name: Option<String> = row.get(6)?;
            let head: String = row.get::<_, Option<String>>(7)?.unwrap_or_default();
            let snippet_raw: String = row.get::<_, Option<String>>(8)?.unwrap_or_default();
            let peer = peer_name
                .filter(|s| !s.is_empty())
                .or_else(|| peer_provenance_author(&head));
            Ok(RecallHit {
                thread_id: row.get(0)?,
                message_id: row.get(1)?,
                at: row.get(2)?,
                role: row.get(3)?,
                kind: (kind_raw == "digest").then_some(kind_raw),
                snippet: collapse_js_ws(&without_search_marks(&snippet_raw)),
                from: from_name.filter(|s| !s.is_empty()),
                peer,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Port of `indexMemoryFile` (`server/message-db.ts:934-942`).
    pub fn index_memory_file(
        &self,
        bot_id: &str,
        path: &str,
        text: &str,
        mtime_ms: i64,
        bytes: i64,
    ) -> Result<(), StorageError> {
        let search = cjk_search_text(Some(text));
        self.connection()
            .prepare_cached(
                "INSERT INTO memory_files (bot_id, path, text, mtime_ms, bytes, search_text) VALUES (?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(bot_id, path) DO UPDATE SET text = excluded.text, mtime_ms = excluded.mtime_ms, \
                 bytes = excluded.bytes, search_text = excluded.search_text",
            )?
            .execute(params![bot_id, path, text, mtime_ms, bytes, search])?;
        Ok(())
    }

    /// Port of `removeMemoryFile` (`server/message-db.ts:944-946`).
    pub fn remove_memory_file(&self, bot_id: &str, path: &str) -> Result<(), StorageError> {
        self.connection()
            .prepare_cached("DELETE FROM memory_files WHERE bot_id = ? AND path = ?")?
            .execute(params![bot_id, path])?;
        Ok(())
    }

    /// Port of `indexedMemoryFiles` (`server/message-db.ts:952-958`).
    pub fn indexed_memory_files(&self, bot_id: &str) -> Result<Vec<MemoryFileStat>, StorageError> {
        let mut stmt = self
            .connection()
            .prepare_cached("SELECT path, mtime_ms, bytes FROM memory_files WHERE bot_id = ?")?;
        let rows = stmt.query_map([bot_id], |row| {
            Ok(MemoryFileStat {
                path: row.get(0)?,
                mtime_ms: row.get(1)?,
                bytes: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Port of `recallMemory` (`server/message-db.ts:966-981`).
    pub fn recall_memory(
        &self,
        query: &str,
        bot_id: &str,
        limit: usize,
        mode: SearchMode,
    ) -> Result<Vec<MemoryHit>, StorageError> {
        let Some(matched) = fts_query(query, mode) else {
            return Ok(Vec::new());
        };
        let extra = if mode == SearchMode::Any {
            "AND f.path NOT IN ('MEMORY.md', 'memory/archive.md') AND f.path NOT LIKE 'memory/log/%' "
        } else {
            ""
        };
        let sql = format!(
            "SELECT f.path, f.mtime_ms, snippet(memory_fts, 0, '[', ']', '…', {SNIPPET_TOKENS}) AS snippet \
             FROM memory_fts JOIN memory_files f ON f.rowid = memory_fts.rowid \
             WHERE memory_fts MATCH ? AND f.bot_id = ? {extra}\
             ORDER BY bm25(memory_fts), f.mtime_ms DESC LIMIT ?"
        );
        let mut stmt = self.connection().prepare(&sql)?;
        let rows = stmt.query_map(params![matched, bot_id, limit as i64], |row| {
            let snippet_raw: String = row.get::<_, Option<String>>(2)?.unwrap_or_default();
            Ok(MemoryHit {
                file: row.get(0)?,
                at: row.get(1)?,
                snippet: collapse_js_ws(&without_search_marks(&snippet_raw)),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::peer_provenance_author;

    /// What the original's `peerProvenanceAuthor` returns for each (`server/peer-provenance.ts`, run on v0.1.177):
    /// its `.` stops at `\r`, U+2028 and U+2029 as well as at `\n`.
    #[test]
    fn a_note_author_never_spans_a_line_end_of_the_original() {
        for (text, expected) in [
            ("[From @a\rb (bot) · message · x]", None),
            ("[From @a\u{2028}b (bot) · message · x]", None),
            (
                "[Message from @a\u{2029}b, another bot in this OpenMausBot workspace]",
                None,
            ),
            ("[From @a b (bot) · message · x]", Some("a b")),
        ] {
            assert_eq!(
                peer_provenance_author(text).as_deref(),
                expected,
                "text: {text:?}"
            );
        }
    }
}
