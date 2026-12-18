//! The words and looks a new bot starts with, and the titles and clock line a turn uses.
//! Ports of `server/names.ts`, `server/bot-look.ts`, `server/initial-greeting.ts`, `server/default-bot.ts`
//! (`helperIntroMessage`), `server/thread-title.ts` (`titleFromMessage`), `server/task-record.ts`
//! (`threadTitleFrom`), `server/turn-clock.ts` and `server/language.ts` (`byLanguage`).

use serde_json::{Value, json};

use crate::js::{Obj, obj, random_index, slice_utf16, tool_result_prefix, trim, utf16_len};

pub const UNTITLED_THREAD: &str = "New thread";
pub const UNTITLED_TASK: &str = "New task";
pub const DEFAULT_BOT_NAME: &str = "MausBot";
pub const DEFAULT_BOT_COLOR: &str = "chrome";
pub const DEFAULT_MASCOT_BODY: &str = "cursor";

const NAMES: [&str; 64] = [
    "Scout", "Pixel", "Atlas", "Nova", "Juno", "Koda", "Miso", "Mochi", "Biscuit", "Pepper",
    "Clover", "Ember", "Willow", "Comet", "Orbit", "Echo", "Indigo", "Sage", "Zephyr", "Poppy",
    "Maple", "Cosmo", "Luna", "Otto", "Ivy", "Finch", "Wren", "Basil", "Hazel", "Nimbus", "Onyx",
    "Pearl", "Quill", "Rocket", "Sunny", "Tango", "Vega", "Waffle", "Ziggy", "Noodle", "Pickle",
    "Churro", "Panko", "Dumpling", "Pesto", "Olive", "Cocoa", "Taffy", "Bramble", "Fig", "Juniper",
    "Moss", "Pebble", "Rio", "Skye", "Tuli", "Ursa", "Yuki", "Zuko", "Momo", "Kiwi", "Plum",
    "Sprout", "Turnip",
];

/// `pickBotName`: a free name at random, else a numbered one.
pub fn pick_bot_name<'a>(taken: impl Iterator<Item = &'a str>) -> String {
    let used: std::collections::HashSet<String> =
        taken.map(|name| trim(name).to_lowercase()).collect();
    let free: Vec<&str> = NAMES
        .iter()
        .copied()
        .filter(|name| !used.contains(&name.to_lowercase()))
        .collect();
    if !free.is_empty() {
        return free[random_index(free.len())].to_owned();
    }
    let base = NAMES[random_index(NAMES.len())];
    (2..)
        .map(|n| format!("{base} {n}"))
        .find(|name| !used.contains(&name.to_lowercase()))
        .unwrap_or_else(|| base.to_owned())
}

const ROTATION: [&str; 10] = [
    "green", "blue", "red", "orange", "purple", "cyan", "pink", "yellow", "teal", "coral",
];
/// `STARTER_COLORS`: every colour but silver and chrome.
const STARTER_COLORS: [&str; 10] = ROTATION;

/// `rotationColor`.
pub fn rotation_color(index: usize) -> &'static str {
    ROTATION[index % ROTATION.len()]
}

/// `freshLook`: a random colour no bot here wears yet, when one is left.
pub fn fresh_color<'a>(worn: impl Iterator<Item = &'a str>) -> &'static str {
    let worn: Vec<&str> = worn.collect();
    let unworn: Vec<&str> = STARTER_COLORS
        .iter()
        .copied()
        .filter(|color| !worn.contains(color))
        .collect();
    let pool = if unworn.is_empty() {
        STARTER_COLORS.to_vec()
    } else {
        unworn
    };
    pool[random_index(pool.len()).min(pool.len() - 1)]
}

/// `byLanguage`: the entry for the language, else for its parent ("pt-br" → "pt"), else English (index 0).
fn by_language(keys: &[&str], language: &str) -> usize {
    let lowered = trim(language).to_lowercase();
    let mut candidate = if lowered.is_empty() {
        "en"
    } else {
        lowered.as_str()
    };
    loop {
        let alias = match candidate {
            "pt" => "pt-br",
            "zh-hant" | "zh-hk" | "zh-mo" => "zh-tw",
            other => other,
        };
        if let Some(index) = keys.iter().position(|key| *key == alias) {
            return index;
        }
        match candidate.rfind('-') {
            Some(separator) => candidate = &candidate[..separator],
            None => return 0,
        }
    }
}

const LANGUAGES: [&str; 7] = ["en", "es", "pt-br", "ko", "zh-tw", "zh", "it"];

/// `greetingName`: the first word of a Latin-script name of two or more words, otherwise the whole name.
fn greeting_name(name: Option<&str>) -> String {
    let full = trim(name.unwrap_or(""));
    let words: Vec<&str> = full.split_whitespace().collect();
    static LATIN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    // INFALLIBLE: constant pattern.
    let latin =
        LATIN.get_or_init(|| regex::Regex::new(r"^[\p{Script=Latin}'’.-]+$").expect("latin name"));
    if words.len() > 1 && latin.is_match(&words.concat()) {
        words[0].to_owned()
    } else {
        full.to_owned()
    }
}

fn greeting(language: &str, name: &str, person: Option<&str>) -> String {
    let who = greeting_name(person);
    let person = (!who.is_empty()).then_some(who);
    let spaced = person.as_ref().map(|p| format!(" {p}")).unwrap_or_default();
    match LANGUAGES[by_language(&LANGUAGES, language)] {
        "es" => format!("Hola{spaced}, soy {name}. ¿Qué te gustaría que hiciera?"),
        "pt-br" => format!("Oi{spaced}, eu sou {name}. O que você gostaria que eu fizesse?"),
        "ko" => format!(
            "안녕하세요{}. 저는 {name}입니다. 무엇을 도와드릴까요?",
            person
                .as_ref()
                .map(|p| format!(", {p}님"))
                .unwrap_or_default()
        ),
        "zh-tw" => format!("嗨{spaced}，我是 {name}。你想要我幫你做什麼？"),
        "zh" => format!("你好{spaced}，我是 {name}。你希望我帮你做什么？"),
        "it" => format!("Ciao{spaced}, sono {name}. Cosa vorresti che facessi?"),
        _ => format!("Hi{spaced}, I'm {name}. What would you like me to do?"),
    }
}

/// `setupRequestLine` (`server/initial-greeting.ts:18-26`).
pub fn setup_request_line(language: &str) -> &'static str {
    match LANGUAGES[by_language(&LANGUAGES, language)] {
        "es" => {
            "Genial. Cuéntame con tus propias palabras en qué te gustaría que te ayude y me prepararé para ello. Por ejemplo: \"ordena mi bandeja de entrada cada mañana\" o \"investiga a nuestros competidores cada semana\"."
        }
        "pt-br" => {
            "Ótimo. Me conte com suas palavras em que você gostaria de ajuda e eu me preparo para isso. Por exemplo: \"organize minha caixa de entrada toda manhã\" ou \"pesquise nossos concorrentes toda semana\"."
        }
        "ko" => {
            "좋아요. 도움이 필요한 일을 편하게 말씀해 주시면 거기에 맞게 제가 설정할게요. 예: \"매일 아침 받은편지함 정리해 줘\", \"매주 경쟁사 조사해 줘\"."
        }
        "zh-tw" => {
            "好的。用你自己的話告訴我想要幫忙的事，我會照著設定好自己。例如：「每天早上整理我的收件匣」或「每週研究我們的競爭對手」。"
        }
        "zh" => {
            "好的。用你自己的话告诉我需要帮忙的事，我会照此设置好自己。例如：“每天早上整理我的收件箱”或“每周调研我们的竞争对手”。"
        }
        "it" => {
            "Perfetto. Dimmi con parole tue in cosa vorresti aiuto e mi configurerò di conseguenza. Per esempio: «ordina la mia posta in arrivo ogni mattina» o «studia i nostri concorrenti ogni settimana»."
        }
        _ => {
            "Great. Tell me what you'd like help with, in your own words, and I'll set myself up for it. For example: \"sort my inbox every morning\" or \"research our competitors every week\"."
        }
    }
}

/// `setupChoices`.
fn setup_choices(language: &str) -> [&'static str; 5] {
    match LANGUAGES[by_language(&LANGUAGES, language)] {
        "es" => [
            "Investigar y profundizar en temas",
            "Estar pendiente de cosas por mí",
            "Correo, calendario y mensajes",
            "Reservas, compras y recados",
            "Datos, hojas de cálculo e informes",
        ],
        "pt-br" => [
            "Pesquisar e aprofundar temas",
            "Ficar de olho nas coisas para mim",
            "E-mail, agenda e mensagens",
            "Reservas, compras e tarefas",
            "Dados, planilhas e relatórios",
        ],
        "ko" => [
            "리서치와 주제 깊이 파고들기",
            "이것저것 지켜보기",
            "이메일, 캘린더, 메시지",
            "예약, 쇼핑, 심부름",
            "데이터, 스프레드시트, 보고서",
        ],
        "zh-tw" => [
            "研究與深入探討主題",
            "幫我留意各種事情",
            "電子郵件、行事曆和訊息",
            "預約、購物和跑腿",
            "資料、試算表和報告",
        ],
        "zh" => [
            "研究和深入探讨主题",
            "帮我留意各种事情",
            "电子邮件、日历和消息",
            "预订、购物和跑腿",
            "数据、电子表格和报告",
        ],
        "it" => [
            "Ricerca e approfondimento di argomenti",
            "Tenere d'occhio le cose per me",
            "Email, calendario e messaggi",
            "Prenotazioni, acquisti e commissioni",
            "Dati, fogli di calcolo e report",
        ],
        _ => [
            "Research and digging into topics",
            "Keeping an eye on things for me",
            "Email, calendar and messages",
            "Bookings, shopping and errands",
            "Data, spreadsheets and reports",
        ],
    }
}

/// `initialGreetingMessage`: the seeded line; `offer_setup` when the bot has no role or instructions yet.
pub fn initial_greeting_message(
    name: &str,
    language: &str,
    offer_setup: bool,
    person: Option<&str>,
) -> Obj {
    let mut message =
        obj(json!({ "role": "bot", "kind": "text", "text": greeting(language, name, person) }));
    if offer_setup {
        message.insert("setupOffer".into(), Value::Bool(true));
        message.insert("setupChoices".into(), json!(setup_choices(language)));
    }
    message
}

const HELPER_ASKS: [&str; 4] = [
    "What are my bots up to?",
    "Set up a bot for my inbox",
    "Make me a morning routine",
    "How do I connect my email?",
];

/// `helperIntroMessage` for a place that is not a Team Cloud.
pub fn helper_intro_message(name: &str, chief_of_staff: bool) -> Obj {
    let title = if chief_of_staff {
        format!("Hey! I'm {name}. I'm new here.")
    } else {
        format!("Hi! I'm {name}, your helper for everything here.")
    };
    let subtitle = [
        if chief_of_staff {
            "I'm here to be your Chief of Staff. I can manage your other bots. Task me with anything. I'll make sure it gets to the right bot."
        } else {
            "Ask me how to do anything here. I can set up bots, apps and routines with you, and keep an eye on your day."
        },
        "I'm taking a look around to see if there's anything I can pick up for you. I'll follow up in a moment.",
    ]
    .join(" ");
    obj(json!({
        "role": "bot",
        "kind": "options",
        "text": format!("{title} {subtitle}"),
        "helperIntro": true,
        "card": { "title": title, "subtitle": subtitle, "options": HELPER_ASKS, "fixedOptions": true },
    }))
}

/// `GROUP_GOAL_CONTROL_OPEN`, `_CLOSE`, and the close tag a model sometimes escapes.
const GOAL_OPEN: &str = "<openmaus-goal>";
const GOAL_CLOSE: &str = "</openmaus-goal>";
const GOAL_CLOSE_ESCAPED: &str = "<\\/openmaus-goal>";

/// `visibleCoordinatorText`: a reply without its private goal envelopes. An envelope ends at the
/// earliest plain or escaped close tag; a half-written one is cut off.
fn visible_coordinator_text(text: &str) -> String {
    let mut visible = text.to_owned();
    loop {
        let close = [GOAL_CLOSE, GOAL_CLOSE_ESCAPED]
            .iter()
            .filter_map(|close| visible.find(close).map(|at| (at, close.len())))
            .min_by_key(|(at, _)| *at);
        let Some((close_at, close_len)) = close else {
            break;
        };
        // `lastIndexOf(open, closeAt)`: the last opening that starts at or before the close.
        let reach = (close_at + GOAL_OPEN.len()).min(visible.len());
        let from = visible[..reach].rfind(GOAL_OPEN).unwrap_or(close_at);
        visible.replace_range(from..close_at + close_len, "");
    }
    if let Some(dangling) = visible.find(GOAL_OPEN) {
        visible.truncate(dangling);
    }
    trim(
        &visible
            .replace(GOAL_CLOSE, "")
            .replace(GOAL_CLOSE_ESCAPED, ""),
    )
    .to_owned()
}

/// A finished reply as it is kept and shown: without a goal envelope, when it holds one. Nothing left
/// means nothing was said.
pub fn shown_reply_text(text: &str) -> String {
    if text.contains("openmaus-goal>") {
        visible_coordinator_text(text)
    } else {
        text.to_owned()
    }
}

/// `savedReplyText` (`server/harness/public-reply.ts`): a finished reply as every client receives
/// it, the goal envelope out and credentials masked.
pub fn saved_reply_text(text: &str) -> String {
    crate::redact::redact_secrets_in_text(&shown_reply_text(text))
}

/// `isClientCancellation` (`shared/client-cancel.ts`): the whole text is a client's abort sentence,
/// with or without the harness wrapper around one. Such a reply is a stop, not words.
pub fn is_client_cancellation(text: &str) -> bool {
    static PATTERNS: std::sync::OnceLock<(regex::Regex, Vec<regex::Regex>)> =
        std::sync::OnceLock::new();
    // INFALLIBLE: constant patterns. `\s` is ECMAScript's white space and `i` is ASCII there.
    let (wrapper, sentences) = PATTERNS.get_or_init(|| {
        let s = format!("[{}]", crate::js::WS);
        let compile = |pattern: &str| {
            regex::RegexBuilder::new(&pattern.replace("\\s", &s))
                .case_insensitive(true)
                .unicode(true)
                .build()
                .expect("cancellation pattern")
        };
        (
            compile(r"^provider returned a(?: streaming)? completion error:\s*"),
            [
                r"^context\s+canceled\.?$",
                r"^(?:context\s+canceled)?\s*the\s+request\s+was\s+cancell?ed\s+by\s+the\s+client\.?$",
                r"^(?:(?:the|this)\s+)?operation\s+was\s+aborted\.?$",
                r"^(?:the\s+)?request\s+was\s+aborted\.?$",
                r"^the\s+user\s+aborted\s+a\s+request\.?$",
            ]
            .iter()
            .map(|pattern| compile(pattern))
            .collect(),
        )
    });
    // The original's `i` flag folds ASCII only: a letter outside it never matches these words.
    if !text.is_ascii() && text.chars().any(|c| !c.is_ascii() && c.is_alphabetic()) {
        return false;
    }
    let trimmed = trim(text);
    let body = trim(&wrapper.replace(trimmed, "")).to_owned();
    !body.is_empty() && sentences.iter().any(|sentence| sentence.is_match(&body))
}

/// `MAX_LENGTH` of a thread's link, in UTF-16 units.
const LINK_MAX: usize = 2_048;

/// What `threadLinkUrl` makes of a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadLink {
    /// An http(s) address, as `new URL(value.trim()).href` writes it.
    Url(String),
    /// Not an http(s) address, or longer than a link may be.
    Refused,
    /// Text this port does not read as the original's URL parser is known to (anything but printable
    /// ASCII): the answer is the original's to give.
    NotPorted,
}

/// `threadLinkUrl`.
pub fn thread_link_url(value: &str) -> ThreadLink {
    if utf16_len(value) > LINK_MAX {
        return ThreadLink::Refused;
    }
    let text = trim(value);
    if !text.bytes().all(|byte| (0x20..0x7f).contains(&byte)) {
        return ThreadLink::NotPorted;
    }
    match url::Url::parse(text) {
        Ok(parsed)
            if matches!(parsed.scheme(), "http" | "https")
                && utf16_len(parsed.as_str()) <= LINK_MAX =>
        {
            ThreadLink::Url(parsed.as_str().to_owned())
        }
        _ => ThreadLink::Refused,
    }
}

/// `lastChangeRequestUrl`: the last GitHub pull request or GitLab merge request a text names.
pub fn last_change_request_url(text: &str) -> Option<String> {
    static CHANGE_REQUEST: std::sync::OnceLock<fancy_regex::Regex> = std::sync::OnceLock::new();
    // INFALLIBLE: constant pattern. `\w` and the `i` flag are ASCII in the original's pattern (no `u` flag): each
    // letter is written in both cases, since this engine's own `i` also folds U+017F onto `s` and U+212A onto `k`.
    let pattern = CHANGE_REQUEST.get_or_init(|| {
        fancy_regex::Regex::new(
            r"[Hh][Tt][Tt][Pp][Ss]?://(?:(?:[Ww][Ww][Ww]\.)?[Gg][Ii][Tt][Hh][Uu][Bb]\.[Cc][Oo][Mm]/[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+/[Pp][Uu][Ll][Ll]/[0-9]+|[A-Za-z0-9_.-]+(?::[0-9]+)?/[A-Za-z0-9_./-]+?/-/[Mm][Ee][Rr][Gg][Ee]_[Rr][Ee][Qq][Uu][Ee][Ss][Tt][Ss]/[0-9]+)(?![A-Za-z0-9_-])",
        )
        .expect("change request pattern")
    });
    let last = pattern.find_iter(text).filter_map(Result::ok).last()?;
    match thread_link_url(last.as_str()) {
        ThreadLink::Url(href) => Some(href),
        ThreadLink::Refused | ThreadLink::NotPorted => None,
    }
}

/// `threadTitleFrom`: trimmed, at most 80 UTF-16 units, never empty.
pub fn thread_title_from(title: Option<&str>) -> String {
    let cut = slice_utf16(trim(title.unwrap_or("")), 0, 80);
    if cut.is_empty() {
        UNTITLED_THREAD.to_owned()
    } else {
        cut
    }
}

fn is_paste_wrapper(line: &str) -> bool {
    static WRAPPER: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    // INFALLIBLE: constant pattern. `\s` is ECMAScript's; `\d` and the `i` flag are ASCII there.
    WRAPPER
        .get_or_init(|| {
            let s = format!("[{}]", crate::js::WS);
            regex::Regex::new(&format!(
                r#"^{s}*</?(?i-u:pasted-text)(?:{s}+(?i-u:index)="[0-9]+")?{s}*>{s}*$"#
            ))
            .expect("paste wrapper")
        })
        .is_match(line)
}

/// `titleFromMessage`: the first line (of the pasted text, when it opens with a paste), cut to 48.
pub fn title_from_message(text: &str) -> String {
    let lines: Vec<&str> = trim(text).split('\n').collect();
    let opens_with_paste =
        is_paste_wrapper(lines[0]) && text.to_lowercase().contains("</pasted-text>");
    let line = if opens_with_paste {
        let mut in_paste = false;
        let mut found = "";
        for raw in &lines {
            let line = trim(raw);
            if is_paste_wrapper(line) {
                in_paste = !line.starts_with("</");
            } else if in_paste && !line.is_empty() {
                found = line;
                break;
            }
        }
        found
    } else {
        trim(lines[0])
    };
    if utf16_len(line) > 48 {
        format!("{}…", tool_result_prefix(line, 47))
    } else if line.is_empty() {
        UNTITLED_TASK.to_owned()
    } else {
        line.to_owned()
    }
}

/// `plainTimeZone` without ICU's generic zone names: "UTC", the four zones the original names itself, else the
/// original's own last resort, the zone's city. (ICU would say "Korea time" where this says "Seoul time".)
fn plain_time_zone(zone: &str) -> String {
    static UNIVERSAL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    // INFALLIBLE: constant pattern.
    let universal = UNIVERSAL.get_or_init(|| {
        regex::Regex::new(r"(?i)^(?:Etc/)?(?:UTC|UCT|GMT|Universal|Zulu|Greenwich)(?:[+-]0)?$")
            .expect("universal zone")
    });
    if universal.is_match(trim(zone)) {
        return "UTC".to_owned();
    }
    match zone {
        "Europe/London" | "Europe/Belfast" => return "UK time".to_owned(),
        "America/Phoenix" => return "Arizona time".to_owned(),
        "Asia/Dubai" => return "UAE time".to_owned(),
        _ => {}
    }
    let city = trim(&zone.rsplit('/').next().unwrap_or("").replace('_', " ")).to_owned();
    if city.is_empty() {
        zone.to_owned()
    } else {
        format!("{city} time")
    }
}

/// `turnClockLine`: the time a message was sent, as its turn's text carries it.
pub fn turn_clock_line(at_ms: i64, time_zone: &jiff::tz::TimeZone) -> String {
    let zoned = jiff::Timestamp::from_millisecond(at_ms)
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        .to_zoned(time_zone.clone());
    let name = time_zone.iana_name().unwrap_or("UTC");
    let seconds = zoned.offset().seconds();
    let offset = format!(
        "{}{:02}:{:02}",
        if seconds < 0 { '-' } else { '+' },
        seconds.abs() / 3600,
        seconds.abs() / 60 % 60
    );
    let weekday = match zoned.weekday() {
        jiff::civil::Weekday::Monday => "Monday",
        jiff::civil::Weekday::Tuesday => "Tuesday",
        jiff::civil::Weekday::Wednesday => "Wednesday",
        jiff::civil::Weekday::Thursday => "Thursday",
        jiff::civil::Weekday::Friday => "Friday",
        jiff::civil::Weekday::Saturday => "Saturday",
        jiff::civil::Weekday::Sunday => "Sunday",
    };
    let plain = plain_time_zone(name);
    let said = if plain == name {
        String::new()
    } else {
        format!("{plain}, ")
    };
    format!(
        "Current time when this message was sent: {weekday}, {:04}-{:02}-{:02} {:02}:{:02} {name} ({said}UTC{offset}).",
        zoned.year(),
        zoned.month(),
        zoned.day(),
        zoned.hour(),
        zoned.minute()
    )
}

/// `withTurnClock`: not for an empty text or a slash command.
pub fn with_turn_clock(clock: &str, text: &str) -> String {
    if clock.is_empty() || trim(text).is_empty() || text.trim_start().starts_with('/') {
        text.to_owned()
    } else {
        format!("{clock}\n\n{text}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greeting_matches_the_recorded_first_message() {
        let message = initial_greeting_message("Slice2 Probe A", "en", true, None);
        assert_eq!(
            crate::js::stringify(&Value::Object(message)),
            r#"{"role":"bot","kind":"text","text":"Hi, I'm Slice2 Probe A. What would you like me to do?","setupOffer":true,"setupChoices":["Research and digging into topics","Keeping an eye on things for me","Email, calendar and messages","Bookings, shopping and errands","Data, spreadsheets and reports"]}"#
        );
        assert_eq!(
            greeting("ko-KR", "봇", Some("Ada Lovelace")),
            "안녕하세요, Ada님. 저는 봇입니다. 무엇을 도와드릴까요?"
        );
        assert_eq!(
            greeting("zh-Hant", "B", None),
            "嗨，我是 B。你想要我幫你做什麼？"
        );
        assert_eq!(
            greeting("pt", "B", None),
            "Oi, eu sou B. O que você gostaria que eu fizesse?"
        );
        assert_eq!(
            greeting("fr", "B", Some("毛泽东")),
            "Hi 毛泽东, I'm B. What would you like me to do?"
        );
    }

    #[test]
    fn titles_match_the_recorded_ones() {
        assert_eq!(
            title_from_message("OmbStorageProbe 🚇 서울역 東京都 ÉCOLE 10%_\\ fee"),
            "OmbStorageProbe 🚇 서울역 東京都 ÉCOLE 10%_\\ fee"
        );
        assert_eq!(title_from_message("  first line\nsecond"), "first line");
        assert_eq!(
            title_from_message(&"x".repeat(60)),
            format!("{}…", "x".repeat(47))
        );
        assert_eq!(title_from_message("   "), "New task");
        assert_eq!(
            title_from_message("<pasted-text index=\"1\">\n\n pasted words \n</pasted-text>\nmine"),
            "pasted words"
        );
        assert_eq!(
            thread_title_from(Some("  Slice2 Sibling ")),
            "Slice2 Sibling"
        );
        assert_eq!(thread_title_from(None), "New thread");
        assert_eq!(utf16_len(&thread_title_from(Some(&"y".repeat(200)))), 80);
    }

    #[test]
    fn clock_line_matches_the_recorded_prompt() {
        assert_eq!(
            turn_clock_line(1_795_575_735_324, &jiff::tz::TimeZone::UTC),
            "Current time when this message was sent: Wednesday, 2026-11-25 03:02 UTC (UTC+00:00)."
        );
        let seoul = jiff::tz::TimeZone::get("Asia/Seoul").expect("zone");
        assert_eq!(
            turn_clock_line(1_795_575_735_324, &seoul),
            "Current time when this message was sent: Wednesday, 2026-11-25 12:02 Asia/Seoul (Seoul time, UTC+09:00)."
        );
        assert_eq!(with_turn_clock("C", "/compact"), "/compact");
        assert_eq!(with_turn_clock("C", "hi"), "C\n\nhi");
    }

    #[test]
    fn names_and_colours_avoid_what_is_taken() {
        let name = pick_bot_name(["Scout", "pixel"].into_iter());
        assert!(NAMES.contains(&name.as_str()) && name != "Scout" && name != "Pixel");
        let numbered = pick_bot_name(NAMES.iter().copied());
        assert!(numbered.ends_with(" 2"));
        assert_eq!(rotation_color(11), "blue");
        let colour = fresh_color(
            [
                "green", "blue", "red", "orange", "purple", "cyan", "pink", "yellow", "teal",
            ]
            .into_iter(),
        );
        assert_eq!(colour, "coral");
    }
    #[test]
    fn a_thread_link_is_written_as_the_url_parser_writes_it() {
        assert_eq!(
            thread_link_url("  HTTP://Example.COM:80/a b?q=1#f  "),
            ThreadLink::Url("http://example.com/a%20b?q=1#f".to_owned())
        );
        assert_eq!(
            thread_link_url("https://example.com"),
            ThreadLink::Url("https://example.com/".to_owned())
        );
        assert_eq!(thread_link_url("ftp://example.com/x"), ThreadLink::Refused);
        assert_eq!(thread_link_url("not a url"), ThreadLink::Refused);
        assert_eq!(
            thread_link_url(&format!("https://example.com/{}", "x".repeat(3000))),
            ThreadLink::Refused
        );
        // Not plain ASCII: how it is written is the original's parser's to say.
        assert_eq!(thread_link_url("https://é.example/"), ThreadLink::NotPorted);
        assert_eq!(
            last_change_request_url(
                "see https://github.com/a/b/pull/12 and https://GitHub.com/c/d/pull/34."
            ),
            Some("https://github.com/c/d/pull/34".to_owned())
        );
        assert_eq!(
            last_change_request_url(
                "mr: http://git.example.com:8080/group/sub/proj/-/merge_requests/7?x"
            ),
            Some("http://git.example.com:8080/group/sub/proj/-/merge_requests/7".to_owned())
        );
        // A longer number is another change request, and an issue is none.
        assert_eq!(
            last_change_request_url("https://github.com/a/b/pull/12-draft"),
            None
        );
        assert_eq!(
            last_change_request_url("https://github.com/a/b/issues/12"),
            None
        );
    }
    #[test]
    fn a_finished_reply_goes_out_without_envelopes_or_secrets() {
        assert_eq!(saved_reply_text("hello"), "hello");
        assert_eq!(
            saved_reply_text("key sk-ant-abcdefghijklmnop1234 ok"),
            "key «redacted 27 chars» ok"
        );
        assert_eq!(
            saved_reply_text("seen <openmaus-goal>{\"status\":\"completed\"}</openmaus-goal> tail"),
            "seen  tail"
        );
        assert_eq!(
            saved_reply_text("a <openmaus-goal>x<\\/openmaus-goal> b </openmaus-goal> c"),
            "a  b  c"
        );
        // A half-written envelope is cut off, and a stray close tag is dropped.
        assert_eq!(saved_reply_text("kept <openmaus-goal>{\"sta"), "kept");
        assert_eq!(
            saved_reply_text("  stray </openmaus-goal> close  "),
            "stray  close"
        );
    }

    #[test]
    fn a_reply_that_is_only_an_abort_sentence_is_a_stop() {
        for stop in [
            "The request was cancelled by the client.",
            "  the request was canceled by the client  ",
            "Context canceled",
            "context canceled the request was cancelled by the client.",
            "The operation was aborted.",
            "This operation was aborted",
            "Request was aborted.",
            "The user aborted a request.",
            "Provider returned a streaming completion error:  the request was aborted",
        ] {
            assert!(is_client_cancellation(stop), "{stop}");
        }
        for words in [
            "",
            "The request was cancelled by the client. Sorry!",
            "I saw: the request was aborted",
            "provider returned a completion error:",
            "operation aborted",
        ] {
            assert!(!is_client_cancellation(words), "{words}");
        }
    }

    /// What the original returns for each (`lastChangeRequestUrl`, `titleFromMessage`, run on v0.1.177): its `i`
    /// flag folds ASCII only, its `\d` is `[0-9]` and its `\s` is its own set of white space.
    #[test]
    fn links_and_paste_wrappers_fold_and_space_as_the_original_does() {
        for (text, expected) in [
            (
                "http://www.github.com/a/b/pull/1\u{17f}",
                Some("http://www.github.com/a/b/pull/1"),
            ),
            (
                "https://github.com/a/b/pull/1\u{212a}",
                Some("https://github.com/a/b/pull/1"),
            ),
            ("http\u{17f}://github.com/a/b/pull/1", None),
            (
                "https://github.com/a/b/pull/12 then https://gitlab.com/g/p/-/merge_reque\u{17f}ts/3",
                Some("https://github.com/a/b/pull/12"),
            ),
            (
                "https://GitHub.com/a/b/PULL/7",
                Some("https://github.com/a/b/PULL/7"),
            ),
            (
                "HTTPS://gitlab.example.com:8443/g/s/-/Merge_Requests/7.",
                Some("https://gitlab.example.com:8443/g/s/-/Merge_Requests/7"),
            ),
        ] {
            assert_eq!(
                last_change_request_url(text).as_deref(),
                expected,
                "text: {text:?}"
            );
        }
        for (text, expected) in [
            (
                "<pa\u{17f}ted-text>\nbody line\n</pasted-text>\nask",
                "<pa\u{17f}ted-text>",
            ),
            (
                "\u{feff}<pasted-text>\nbody line\n</pasted-text>\nask",
                "body line",
            ),
            (
                "<pasted-text\u{feff}index=\"1\">\nbody line\n</pasted-text>",
                "body line",
            ),
            (
                "<pasted-text index=\"\u{661}\">\nbody line\n</pasted-text>",
                "<pasted-text index=\"\u{661}\">",
            ),
            (
                "<pasted-text>\u{85}\nbody line\n</pasted-text>",
                "<pasted-text>\u{85}",
            ),
            (
                "<PASTED-TEXT INDEX=\"3\">\nbody line\n</pasted-text>",
                "body line",
            ),
        ] {
            assert_eq!(title_from_message(text), expected, "text: {text:?}");
        }
    }
}
