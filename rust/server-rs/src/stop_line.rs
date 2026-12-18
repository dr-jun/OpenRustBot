//! Typed stop command classification (`maskQuotedAndCode`, `addressesEveryone`, `isStopCommand`
//! in `server/room-holds.ts`).

use std::sync::OnceLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use crate::js::WS;
use crate::roster::{is_mention_boundary_at_byte, is_mention_name_continuation};

/// `STOP_COMMANDS` (`server/room-holds.ts:14-15`): the words of the app's own Stop buttons across
/// all 21 language packs.
const STOP_COMMANDS: &[&str] = &[
    "stop",
    "halt",
    "cancel",
    "abort",
    "stopp",
    "stoppen",
    "detener",
    "arrêter",
    "रोकें",
    "interrompi",
    "ferma",
    "停止",
    "중지",
    "멈추기",
    "zatrzymaj",
    "parar",
    "стоп",
    "остановить",
    "durdur",
    "зупинити",
    "dừng",
];

/// `STOP_FILLERS` (`server/room-holds.ts:16-18`).
const STOP_FILLERS: &[&str] = &[
    "now",
    "please",
    "right",
    "immediately",
    "asap",
    "it",
    "that",
    "this",
    "everything",
    "all",
    "alles",
    "bitte",
    "sofort",
    "jetzt",
    "todo",
    "ahora",
    "tout",
    "maintenant",
    "tutto",
    "ora",
    "subito",
    "tudo",
    "agora",
    "wszystko",
    "teraz",
    "всё",
    "все",
    "сейчас",
    "пожалуйста",
    "зараз",
    "hepsini",
    "şimdi",
    "lütfen",
];

/// `server.stop.nothingRunning` (`src/locales/en.json`).
pub const STOP_NOTHING_RUNNING: &str = "Nothing was running here, so nothing needed stopping.";

fn mention_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex.
    RE.get_or_init(|| Regex::new(r"@[\p{L}\p{N}._-]+").expect("mention regex"))
}

fn fence_open_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex. `\s` is ECMAScript's set.
    RE.get_or_init(|| Regex::new(&format!("^[{WS}]*(`{{3,}}|~{{3,}})")).expect("fence regex"))
}

fn blockquote_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex. `\s` is ECMAScript's set.
    RE.get_or_init(|| Regex::new(&format!("^[{WS}]*>")).expect("blockquote regex"))
}

fn inline_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex.
    RE.get_or_init(|| Regex::new(r"`[^`\n]*`").expect("inline code regex"))
}

fn quoted_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex.
    RE.get_or_init(|| {
        Regex::new("[\"\u{201C}\u{201D}][^\"\u{201C}\u{201D}\\n]*[\"\u{201C}\u{201D}]")
            .expect("quoted regex")
    })
}

fn word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // INFALLIBLE: constant valid regex.
    RE.get_or_init(|| Regex::new(r"[\p{L}\p{M}\p{N}_-]+").expect("word regex"))
}

fn mentions_only(span: &str) -> String {
    let found: Vec<&str> = mention_re().find_iter(span).map(|m| m.as_str()).collect();
    if found.is_empty() {
        "quoted".to_owned()
    } else {
        found.join(" ")
    }
}

/// `maskQuotedAndCode` (`server/room-holds.ts:28-52`).
pub fn mask_quoted_and_code(value: &str) -> String {
    let mut kept = Vec::new();
    let mut fence = String::new();
    for line in value.split('\n') {
        if !fence.is_empty() {
            let closing = crate::js::trim(line).starts_with(&fence);
            kept.push(if closing {
                String::new()
            } else {
                mentions_only(line)
            });
            if closing {
                fence.clear();
            }
            continue;
        }
        if let Some(cap) = fence_open_re().captures(line)
            && let Some(m) = cap.get(1)
        {
            fence = m.as_str().to_owned();
            continue;
        }
        if blockquote_re().is_match(line) {
            kept.push(mentions_only(line));
            continue;
        }
        let step1 = inline_code_re()
            .replace_all(line, |caps: &regex::Captures<'_>| mentions_only(&caps[0]));
        let step2 =
            quoted_re().replace_all(&step1, |caps: &regex::Captures<'_>| mentions_only(&caps[0]));
        kept.push(step2.into_owned());
    }
    kept.join("\n")
}

/// `addressesEveryone` (`server/room-holds.ts:71-84`): true when `text` contains `@everyone` or
/// `@all` outside code/quotes on a mention boundary without a trailing name continuation.
pub fn addresses_everyone(text: &str) -> bool {
    let surface = mask_quoted_and_code(text);
    for word in ["everyone", "all"] {
        let mut search_from = 0;
        while let Some(rel) = surface[search_from..].find('@') {
            let at = search_from + rel;
            let after_at = at + 1;
            let end = after_at + word.len();
            if is_mention_boundary_at_byte(&surface, at)
                && let Some(candidate) = surface.get(after_at..end)
                && candidate.eq_ignore_ascii_case(word)
                && !is_mention_name_continuation(&surface[end..])
            {
                return true;
            }
            search_from = after_at;
        }
    }
    false
}

/// `isStopCommand` (`server/room-holds.ts:95-100`): `own_name` is the bot it was sent to, which
/// may be tagged; a tag of anyone else is a message about them, not a stop.
pub fn is_stop_command(text: &str, own_name: Option<&str>) -> bool {
    let line: String = mask_quoted_and_code(text)
        .nfc()
        .collect::<String>()
        .to_lowercase();
    let mut untagged = line.replace("@everyone", " ");
    if let Some(name) = own_name
        && !name.is_empty()
    {
        let tag = format!("@{}", name.nfc().collect::<String>().to_lowercase());
        untagged = untagged.replace(&tag, " ");
    }
    let words: Vec<&str> = word_re().find_iter(&untagged).map(|m| m.as_str()).collect();
    words.iter().any(|w| STOP_COMMANDS.contains(w))
        && words
            .iter()
            .all(|w| STOP_COMMANDS.contains(w) || STOP_FILLERS.contains(w))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_commands_match_oracle_room_holds_suite() {
        for text in [
            "stop",
            "STOP now!",
            "@everyone stop",
            "@everyone alles stoppen",
            "@all stop",
            "@all stop please",
            "중지",
            "멈추기",
            "停止",
            "arrêter maintenant",
        ] {
            assert!(is_stop_command(text, Some("Ada")), "expected stop: {text}");
        }
        assert!(is_stop_command(
            "@Chris Assistent stop",
            Some("Chris Assistent")
        ));
        assert!(is_stop_command("@Ada stop", Some("Ada")));

        for text in [
            "",
            "all right",
            "stop using tabs",
            "don't stop",
            "pause",
            "stop the build and run tests",
            "`stop`",
            "\"stop\"",
            "> stop",
            "why did it stop?",
            "it stopped",
            "never stop",
            "non-stop",
            "stop-loss at 5%",
            "cancel my 3pm",
            "please stop the server and restart it",
            "stop\nthen deploy",
            "@everyone hello",
            "@all please check the build",
            "@Ben stop",
            "@Adam stop",
            "@everyone-else stop",
            "stoppen wir das Projekt?",
            "bitte nicht stoppen",
        ] {
            assert!(
                !is_stop_command(text, Some("Ada")),
                "expected non-stop: {text}"
            );
        }
    }

    #[test]
    fn addresses_everyone_checks_boundaries_and_continuations() {
        assert!(addresses_everyone("@everyone stop"));
        assert!(addresses_everyone("@ALL stop"));
        assert!(addresses_everyone("(@everyone) stop"));
        assert!(addresses_everyone("【@everyone】 hello"));
        // `-` is not a mention continuation char (`mention-boundary.ts`), so `addressesEveryone`
        // matches `@everyone` here while `isStopCommand` still rejects `@everyone-else stop`.
        assert!(addresses_everyone("@everyone-else stop"));
        assert!(!is_stop_command("@everyone-else stop", None));
        assert!(!addresses_everyone("@everyoneelse stop"));
        assert!(!addresses_everyone("@everyone_x stop"));
        assert!(!addresses_everyone("@everyone調査 stop"));
        assert!(!addresses_everyone("user@everyone stop"));
        assert!(!addresses_everyone("/@everyone stop"));
        assert!(!addresses_everyone("@all_bots stop"));
        assert!(!addresses_everyone("stop"));
    }
}
