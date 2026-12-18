//! Faithful Rust port of `server/cjk-search.ts` (`OpenMausBot v0.1.177`, `f02fb41`).
//!
//! Splits Han/Hiragana/Katakana (+ `ー`, `ｰ`, `ﾞ`, `ﾟ`) boundaries with `U+200B` so SQLite FTS5
//! `unicode61` indexes each CJK character individually while keeping pure Hangul (e.g. `서울역`)
//! unsplit.

use std::sync::OnceLock;

use regex::Regex;
use rusqlite::Connection;

/// `U+200B` ZERO WIDTH SPACE.
pub const SEARCH_MARK: char = '\u{200b}';
pub const SEARCH_MARK_STR: &str = "\u{200b}";

fn cjk_char_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid Unicode script regex matching server/cjk-search.ts:7.
    RE.get_or_init(|| {
        Regex::new(r"[\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}\u{30fc}\u{ff70}\u{ff9e}\u{ff9f}]")
            .expect("valid CJK char regex")
    })
}

fn han_char_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex.
    RE.get_or_init(|| Regex::new(r"\p{Script=Han}").expect("valid Han regex"))
}

fn letter_or_num_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex.
    RE.get_or_init(|| Regex::new(r"[\p{L}\p{N}]").expect("valid letter/num regex"))
}

fn filler_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: exact filler regex from server/cjk-search.ts:17-20.
    RE.get_or_init(|| {
        Regex::new(
            r"[ーｰ]{2,}|我们|你们|他们|她们|它们|这个|那个|一下|一个|可以|时候|现在|知道|告诉|记得|还是|就是|不是|没有|已经|因为|所以|但是|如果|然后|还有|请问|帮我|怎样|这样|那样|哪里|哪个|应该|一些|[的了是吗呢吧啊呀哦嗯么]",
        )
        .expect("valid filler regex")
    })
}

pub fn is_cjk_char(c: char) -> bool {
    let mut buf = [0u8; 4];
    cjk_char_re().is_match(c.encode_utf8(&mut buf))
}

fn is_han_char(c: char) -> bool {
    let mut buf = [0u8; 4];
    han_char_re().is_match(c.encode_utf8(&mut buf))
}

fn is_letter_or_num(c: char) -> bool {
    let mut buf = [0u8; 4];
    letter_or_num_re().is_match(c.encode_utf8(&mut buf))
}

pub fn has_cjk(text: &str) -> bool {
    cjk_char_re().is_match(text)
}

/// Inserts `sep` at every boundary where `(is_cjk(prev) && is_letter_or_num(curr))`
/// or `(is_letter_or_num(prev) && is_cjk(curr))`, matching `CJK_BOUNDARY` in `server/cjk-search.ts:11`.
fn insert_cjk_boundaries(text: &str, sep: char) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut prev: Option<char> = None;
    for ch in text.chars() {
        if let Some(p) = prev {
            let p_cjk = is_cjk_char(p);
            let c_cjk = is_cjk_char(ch);
            if (p_cjk && is_letter_or_num(ch)) || (is_letter_or_num(p) && c_cjk) {
                out.push(sep);
            }
        }
        out.push(ch);
        prev = Some(ch);
    }
    out
}

/// The indexed form of `text`, or `None` when it holds no CJK (so pure Hangul like `서울역` returns `None`).
pub fn cjk_search_text(text: Option<&str>) -> Option<String> {
    let t = text?;
    if t.is_empty() || !has_cjk(t) {
        return None;
    }
    Some(insert_cjk_boundaries(t, SEARCH_MARK))
}

pub fn without_search_marks(snippet: &str) -> String {
    snippet.replace(SEARCH_MARK_STR, "")
}

/// Quoted FTS5 phrase whose tokens align with the indexed `U+200B`-split form.
pub fn fts_phrase(term: &str) -> String {
    let cleaned = term.replace('"', "");
    format!("\"{}\"", insert_cjk_boundaries(&cleaned, ' '))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CjkTokenParts {
    pub other: Vec<String>,
    pub bigrams: Vec<String>,
}

/// Port of `cjkTokenParts` (`server/cjk-search.ts:36-50`).
pub fn cjk_token_parts(token: &str) -> CjkTokenParts {
    let mut other = Vec::new();
    let mut bigrams = Vec::new();

    // Split `token` into contiguous CJK vs non-CJK runs.
    let mut runs: Vec<(bool, String)> = Vec::new();
    for ch in token.chars() {
        let cjk = is_cjk_char(ch);
        if let Some((last_cjk, buf)) = runs.last_mut()
            && *last_cjk == cjk
        {
            buf.push(ch);
        } else {
            runs.push((cjk, ch.to_string()));
        }
    }

    for (cjk, run) in runs {
        if !cjk {
            other.push(run);
            continue;
        }
        let replaced = filler_re().replace_all(&run, " ");
        let segments: Vec<Vec<char>> = replaced
            .split(' ')
            .map(|seg| seg.chars().collect())
            .collect();
        for chars in &segments {
            for window in chars.windows(2) {
                let mut bg = String::with_capacity(8);
                bg.push(window[0]);
                bg.push(window[1]);
                bigrams.push(bg);
            }
        }
        if segments.iter().all(|chars| chars.len() < 2) {
            for chars in &segments {
                if chars.len() == 1 && is_han_char(chars[0]) {
                    bigrams.push(chars[0].to_string());
                }
            }
        }
    }

    CjkTokenParts { other, bigrams }
}

pub struct SearchIndexSpec<'a> {
    pub table: &'a str,
    pub fts: &'a str,
    pub view: &'a str,
    pub trigger_prefix: &'a str,
}

/// Port of `ensureSearchIndex` (`server/cjk-search.ts:60-97`).
pub fn ensure_search_index(db: &Connection, spec: &SearchIndexSpec<'_>) -> rusqlite::Result<()> {
    let mut has_search_text = false;
    {
        let mut stmt = db.prepare(&format!("PRAGMA table_info({})", spec.table))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(1)?;
            if name == "search_text" {
                has_search_text = true;
                break;
            }
        }
    }
    if !has_search_text {
        db.execute(
            &format!("ALTER TABLE {} ADD COLUMN search_text TEXT", spec.table),
            [],
        )?;
    }

    let existing_sql: Option<String> = db
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [spec.fts],
            |row| row.get(0),
        )
        .ok();
    let current = existing_sql
        .as_deref()
        .is_some_and(|sql| sql.contains(&format!("'{}'", spec.view)));

    if !current {
        db.execute_batch(&format!(
            "DROP TRIGGER IF EXISTS {t}_ai;
             DROP TRIGGER IF EXISTS {t}_ad;
             DROP TRIGGER IF EXISTS {t}_au;
             DROP TABLE IF EXISTS {fts};",
            t = spec.trigger_prefix,
            fts = spec.fts
        ))?;

        let mut to_update: Vec<(i64, String)> = Vec::new();
        {
            let mut stmt = db.prepare(&format!(
                "SELECT rowid, text FROM {} WHERE text IS NOT NULL AND search_text IS NULL",
                spec.table
            ))?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let rowid: i64 = row.get(0)?;
                let text: String = row.get(1)?;
                if let Some(indexed) = cjk_search_text(Some(&text)) {
                    to_update.push((rowid, indexed));
                }
            }
        }
        if !to_update.is_empty() {
            db.execute_batch("BEGIN")?;
            let res: rusqlite::Result<()> = (|| {
                let mut upd = db.prepare(&format!(
                    "UPDATE {} SET search_text = ?1 WHERE rowid = ?2",
                    spec.table
                ))?;
                for (rowid, indexed) in to_update {
                    upd.execute(rusqlite::params![indexed, rowid])?;
                }
                Ok(())
            })();
            match res {
                Ok(()) => db.execute_batch("COMMIT")?,
                Err(e) => {
                    let _ = db.execute_batch("ROLLBACK");
                    return Err(e);
                }
            }
        }
    }

    // The original's statement text, indentation included: SQLite stores a `CREATE` as written.
    db.execute_batch(&format!(
        "
    CREATE VIEW IF NOT EXISTS {view} AS SELECT rowid AS rid, coalesce(search_text, text) AS text FROM {table};
    CREATE VIRTUAL TABLE IF NOT EXISTS {fts} USING fts5(
      text, content='{view}', content_rowid='rid', tokenize='unicode61'
    );
    CREATE TRIGGER IF NOT EXISTS {t}_ai AFTER INSERT ON {table} BEGIN
      INSERT INTO {fts}(rowid, text) VALUES (new.rowid, coalesce(new.search_text, new.text));
    END;
    CREATE TRIGGER IF NOT EXISTS {t}_ad AFTER DELETE ON {table} BEGIN
      INSERT INTO {fts}({fts}, rowid, text) VALUES ('delete', old.rowid, coalesce(old.search_text, old.text));
    END;
    CREATE TRIGGER IF NOT EXISTS {t}_au AFTER UPDATE ON {table} BEGIN
      INSERT INTO {fts}({fts}, rowid, text) VALUES ('delete', old.rowid, coalesce(old.search_text, old.text));
      INSERT INTO {fts}(rowid, text) VALUES (new.rowid, coalesce(new.search_text, new.text));
    END;
  ",
        view = spec.view,
        table = spec.table,
        fts = spec.fts,
        t = spec.trigger_prefix
    ))?;

    if !current {
        db.execute(
            &format!(
                "INSERT INTO {fts}({fts}) VALUES ('rebuild')",
                fts = spec.fts
            ),
            [],
        )?;
    }

    Ok(())
}
