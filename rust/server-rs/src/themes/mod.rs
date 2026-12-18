//! A person's own themes (`server/themes/store.ts`, `history.ts`, `tool.ts`, feature F04): saved
//! looks for the app, the one their windows wear, and their last look changes. Nothing here is
//! wired into the routes or the turn: `server/themes/routes.ts` and `server/app-settings/host.ts`
//! are the callers, named on each function.
//!
//! - [`schema`][]: what these files read of `shared/theme.ts` (a theme file as it is checked, an
//!   exported theme, the answer on a theme's CSS, ids and file names, the bot's guide).
//! - [`history`][]: `history.json`.
//! - [`store`][]: the store ([`store::ThemeStore`]).
//! - [`tool`][]: the bot's theme actions of `app_settings` (reads workspace/attachment files via
//!   [`crate::message_file::open_message_file`]).
//!
//! # State: what is on the disk
//!
//! Everything is under `<data dir>/themes/<person>/`, where `<person>` is the person's key itself
//! when it is 1 to 64 of `A-Za-z0-9_-`, and otherwise `h_` and the first 32 hex digits of the
//! SHA-256 of the key, so that no key names a path. Folders are made with mode `0777` and files
//! written with `0666`, both less the process's umask (`0755` and `0644` as servers run); every
//! file is written whole through a temp file beside it (`<path>.<pid>.<uuid>.tmp`), synced and
//! renamed.
//!
//! - `<id>/theme.json`: a theme. `JSON.stringify(theme, null, 2)` and a line break; the keys in
//!   this order, each but `name` optional: `name` (1 to 60 characters, trimmed), `skin` (a built-in
//!   skin's id or `system`), `canvas`, `accent` (`#rgb` or `#rrggbb`), `colors` (role to colour, in
//!   the order given), `light`, `dark` (each `canvas`, `accent`, `colors`), `font` (up to 300
//!   characters of letters, digits, `_`, white space and `"',.-`), `css` (up to 100,000 characters).
//!   Written by `save`, `change`, `restore`, `duplicate` and `importTheme`; read by everything.
//!   `<id>` is `[a-z0-9][a-z0-9-]{0,47}` and not `active`, `history`, `import` or `none`. A file
//!   that is not JSON, or does not fit, is no theme: it is not listed and cannot be worn.
//! - `<id>/assets/<name>`: the theme's pictures and fonts, as given. `<name>` is
//!   `[a-z0-9][a-z0-9_-]{0,79}` and one of `.png .jpg .jpeg .webp .gif .avif .svg .woff .woff2 .ttf
//!   .otf`. Written by `addAsset` (and copied by `duplicate`); read by `asset`, `exportTheme`.
//! - `active.json`: `{"id":"<id>"}` or `{"id":null}`, no line break. Written by `setActive` (through
//!   `change`); read by `active`, which answers the id only while that theme can still be read.
//! - `history.json`: `{"entries":[..]}` and a line break, oldest first, at most thirty. An entry is
//!   `{"seq","at","change":{"kind","name"?,"count"?},"before":{"id","skin"?},"after":{..},"themes"?}`;
//!   `themes` maps an id to `{"file": <theme or null>, "assets": [names]}`, the theme as it was
//!   before the change. The entry just added is written with `seq` and `at` last; on the next write
//!   it is in the order above. Written by `appendHistory` (through `change`); read by `change`,
//!   `history`, `restore`, `missingAssets`. One entry that does not fit empties the whole history.
//!
//! # Limits
//!
//! 50 themes a person, 40 files a theme, 10 MB a file, 40 MB a theme's files in all, 100,000
//! characters of CSS, 30 kept look changes, a slug of 40 characters. Lengths that a theme file's
//! check counts are code points, not UTF-16 units.
//!
//! # Refusals (the original's words)
//!
//! The store ([`store::Refusal`]):
//! - `A theme id is lowercase letters, digits and dashes, up to 48 characters.` (also for the four
//!   reserved words)
//! - `You can keep up to 50 themes. Delete one first.` (a new theme, a copy)
//! - `No saved theme has the id <id>.` (wearing, copying)
//! - `Only the last 30 look changes are kept.` / `That is how it looks now.` (going back)
//! - `Save the theme <id> first, then add files to it.`
//! - `A theme file name is lowercase letters, digits, - and _, ending in .png, .jpg, .webp, .gif,
//!   .avif, .svg, .woff2, .woff, .ttf or .otf.`
//! - `The file is empty.` / `A theme file may be up to 10 MB.` / `<name> is not the kind of file its
//!   name says.` / `A theme holds up to 40 files.` / `A theme's files may total up to 40 MB.`
//! - the five sentences of [`schema::theme_css_problem`] (`@import is not allowed: ..`, `Backslash
//!   escapes are only allowed inside quoted strings.`, `image-set(), image() and src() are not
//!   allowed: ..`, `A url() could not be read. ..`, `url(<80 characters>) is not allowed: ..`).
//!
//! The tool ([`tool`]): `theme must be the theme as JSON: ..`, `The theme does not fit: <up to six
//! issues>.`, `<id> cannot be a saved theme's id. ..`, `Nothing changed. <CSS problem>`, `No saved
//! theme or built-in skin is called "<id>". ..`, `There are no look changes to go back on.`,
//! `<index|steps> must be a whole number from 1 to <n>. ..`, `That is how it looks now.`, `Name a
//! saved theme in id: save it with set_theme first.` (404), `path is the file in your workspace or
//! this conversation's attachments.` (400), `A theme file may be up to 10 MB.` (413), `That file is
//! not in your workspace or this conversation's attachments, or it cannot be read.` (the status
//! `openMessageFile` gave: 400, 403, 404 or 409).
//!
//! # Not the original's, said here
//!
//! - A string holding half a surrogate pair cannot be held in Rust: such a half read from a file
//!   or cut by `slice(0, 80)` is U+FFFD here (the crate's rule), where the original keeps it and
//!   writes it back as a `\udXXX` escape.
//! - JSON nested more than 1,000 levels deep is not read (`memory_upkeep::json`); the original
//!   reads any depth. A theme is three levels deep, so such a text is refused by both, with other
//!   words in the bot's `set_theme` (`theme must be the theme as JSON` here).
//! - What the file system says when a write fails is this platform's words; compared only as "it
//!   failed". `renameWithRetry`'s second tries (for Windows) and `timeBlocking` are not kept.
//! - The original's temp file is opened with `"w"`, this one with the same flags and mode; the
//!   crate's own `store::write_atomic` could not be used, because it fixes the mode at `0600` and
//!   takes text only.
//! - `LookWrite.change` and a theme file are typed here, so their keys are always written in the
//!   schema's order; the original writes an object's keys as its caller built it (every caller in
//!   the original builds them in that order).
//! - `entry(person).write(value)` takes a typed [`tool::Wear`], where the original takes whatever
//!   the card kept and writes a theme file in it unchecked.
//! - `duplicate` copies the files with this module's reading of Node 24's `cpSync` (folders and
//!   files with their modes, links made again, other kinds left out); a link inside the folder is
//!   pointed at the whole real path of its target, as Node does.
//! - Not ported: Windows (path rules, no `O_NOFOLLOW`), and `message_file`'s Windows drive and UNC
//!   spellings beyond being refused as on a POSIX host.

pub mod history;
pub mod props;
pub mod schema;
pub mod store;
pub mod tool;

#[cfg(test)]
mod tests;

use std::io::Write;
use std::path::{Path, PathBuf};

/// `writeFileAtomic(path, data)` with no mode given (`server/atomic.ts`): a temp file beside the
/// path, synced, renamed over it; removed when anything fails.
pub(crate) fn write_file_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = PathBuf::from(format!(
        "{}.{}.{}.tmp",
        path.display(),
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o666);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// `buffer.toString("base64")`.
pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for (place, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if place <= chunk.len() {
                out.push(BASE64[(group >> shift & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// `Buffer.from(text, "base64")`: Node reads as far as the first `=`, skips anything that is no
/// base64 letter, and keeps what the last letters still spell (two give a byte, three give two).
pub(crate) fn base64_decode(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut group, mut letters) = (0u32, 0u32);
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        group = group << 6 | u32::from(value);
        letters += 1;
        if letters == 4 {
            out.extend([(group >> 16) as u8, (group >> 8) as u8, group as u8]);
            (group, letters) = (0, 0);
        }
    }
    match letters {
        2 => out.push((group >> 4) as u8),
        3 => out.extend([(group >> 10) as u8, (group >> 2) as u8]),
        _ => {}
    }
    out
}
