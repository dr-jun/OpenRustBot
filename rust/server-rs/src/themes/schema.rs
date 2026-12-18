//! What the themes store and tool read of `shared/theme.ts`: a theme file as it is checked
//! (`themeFileSchema`, with the issues the original's zod 4.6.7 gives, in its words and order), an
//! exported theme (`themeExportSchema`), the early answer on a theme's CSS (`themeCssProblem`), and
//! the small rules beside them (ids, file names, the guide a bot reads).
//!
//! The checks are written out by hand for these schemas; they are not a port of zod. What zod does
//! that a reader would not guess, and that the recorded cases hold this to:
//!
//! - a string's length is counted in code points (`max(60)` takes sixty emoji), `trim()` is
//!   JavaScript's;
//! - the length checks also run on a value that is no string but has a `length` (a list, or an
//!   object with that key, compared as JavaScript compares anything with a number), so `name: []`
//!   has two issues;
//! - an object's parsed keys come out in the schema's order, a record's in the input's (a key that
//!   is a whole number first, as JavaScript lists them); `__proto__` is an unknown key in an object
//!   and silently dropped in a record;
//! - every check of a string runs even after an earlier one failed.

use crate::js::{is_ws, trim, utf16_len};
use crate::memory_upkeep::json::{Js, array_index};

/// `THEME_ASSET_PREFIX`.
pub const THEME_ASSET_PREFIX: &str = "/api/theme-assets/";
/// `THEME_LIMITS.cssChars` (code points).
pub const CSS_CHARS: usize = 100_000;
/// `THEME_LIMITS.assetBytes`.
pub const ASSET_BYTES: u64 = 10 * 1024 * 1024;
/// `THEME_LIMITS.themeBytes`.
pub const THEME_BYTES: u64 = 40 * 1024 * 1024;
/// `THEME_LIMITS.assetsPerTheme`.
pub const ASSETS_PER_THEME: usize = 40;
/// `THEME_LIMITS.themesPerPerson`.
pub const THEMES_PER_PERSON: usize = 50;
/// `LOOK_HISTORY_LIMIT`.
pub const LOOK_HISTORY_LIMIT: usize = 30;
/// `THEME_EXPORT_VERSION`.
pub const THEME_EXPORT_VERSION: u32 = 1;

/// `[...SKIN_IDS, "system"]` (`shared/app-settings.ts`).
pub const SKINS: [&str; 14] = [
    "midnight",
    "atelier",
    "foundry",
    "lagoon",
    "graphite",
    "linen",
    "dusk",
    "daylight",
    "meadow",
    "pop",
    "halloween",
    "diwali",
    "aurora",
    "system",
];

/// `LOOK_CHANGE_KINDS`.
pub const LOOK_CHANGE_KINDS: [&str; 7] = [
    "made", "edited", "deleted", "wore", "skin", "default", "undid",
];

/// `THEME_COLOR_ROLES` with `THEME_ROLE_HELP`.
pub const THEME_COLOR_ROLES: [(&str, &str); 31] = [
    ("app", "the window's ground behind the chat"),
    ("panel", "the sidebar"),
    ("frame", "the top bar and the rail around the app"),
    ("raised", "content surfaces"),
    ("raised-hover", "a hovered row or button"),
    ("card", "cards and the bot's bubble"),
    ("inset", "sunken fields"),
    ("control", "a control on a card"),
    ("composer", "the message box"),
    ("composer-ring", "the message box's outline"),
    ("menu", "menus and popovers"),
    ("menu-hover", "a hovered menu row"),
    ("menu-active", "a chosen menu row"),
    ("hairline", "borders"),
    ("edge", "the line where two panes meet"),
    ("scrollbar", "scrollbar thumbs"),
    ("ink", "main text"),
    ("ink-secondary", "quieter text"),
    ("ink-tertiary", "the quietest text: hints and times"),
    ("accent", "buttons and highlights"),
    ("accent-border", "the accent's edge"),
    ("accent-text", "links and accent text"),
    ("accent-ink", "text on the accent"),
    ("focus", "the keyboard focus ring"),
    ("bubble-user", "your own messages"),
    ("bubble-user-ink", "text in your own messages"),
    ("success", "done and OK"),
    ("success-ink", "text on success"),
    ("danger", "errors and delete"),
    ("danger-ink", "text on danger"),
    ("warning", "warnings"),
];

/// `THEME_HOOKS`: selectors a theme can rely on across releases.
const THEME_HOOKS: [(&str, &str); 30] = [
    ("[data-look=\"app\"]", "the whole window, behind everything"),
    (
        "[data-look=\"rail\"]",
        "the rail of places down the side (desktop app)",
    ),
    ("[data-look=\"sidebar\"]", "the sidebar"),
    ("[data-look=\"sidebar-bot\"]", "a bot's row in the sidebar"),
    (
        "[data-look=\"sidebar-thread\"]",
        "a conversation's row in the sidebar",
    ),
    (
        "[data-avatar]",
        "every face: a bot's or a person's; [data-avatar=\"picture\"|\"mascot\"|\"initials\"], [data-avatar-kind=\"bot\"|\"person\"]",
    ),
    (
        "[data-look=\"chat-header\"]",
        "the bar at the top of a chat",
    ),
    ("[data-look=\"chat\"]", "the chat area, behind the messages"),
    (
        "[data-look=\"message-user\"]",
        "a row with your own message",
    ),
    ("[data-look=\"message-bot\"]", "a row with a bot's message"),
    ("[data-look=\"user-bubble\"]", "your own message's bubble"),
    ("[data-look=\"bot-bubble\"]", "a bot's message bubble"),
    ("[data-look=\"bot-text\"]", "a bot's message text"),
    ("[data-look=\"code-block\"]", "a code block"),
    ("[data-look=\"composer\"]", "the message box"),
    ("[data-look=\"ask-card\"]", "a question card a bot asks you"),
    (
        "[data-look=\"approval-card\"]",
        "a card asking you to allow something",
    ),
    ("[data-look=\"inbox\"]", "the inbox panel"),
    ("[data-look=\"settings\"]", "the Settings page"),
    ("[data-look=\"dialog\"]", "a dialog box"),
    ("[data-look=\"menu\"]", "a menu"),
    ("[data-look=\"popover\"]", "a popover"),
    ("[data-look=\"tooltip\"]", "a tooltip"),
    ("[data-look=\"switch\"]", "an on/off switch"),
    ("[data-look=\"select\"]", "a drop-down list"),
    ("button", "every button"),
    ("input, textarea", "text fields"),
    (
        "[role=\"dialog\"]",
        "every dialog, including ones without a hook",
    ),
    ("[role=\"menu\"]", "every menu"),
    (
        "::-webkit-scrollbar, ::-webkit-scrollbar-thumb",
        "scrollbars and their thumbs",
    ),
];

/// `themeGuide()`: what a bot needs to restyle the app.
pub fn theme_guide() -> String {
    let roles = THEME_COLOR_ROLES
        .iter()
        .map(|(role, help)| format!("{role} ({help})"))
        .collect::<Vec<_>>()
        .join("; ");
    let mut lines: Vec<String> = vec![
        "A theme restyles MausBot's desktop app and web app for the person who asked, in every window they have open. Phones keep their own look.".into(),
        String::new(),
        "Colours first. `canvas` (hex) is the base background and `accent` (hex) the highlight; the app derives its surfaces, lines and text from them.".into(),
        "`skin` picks the built-in skin underneath, so anything the theme leaves out comes from it. `colors` sets single roles; `light` and `dark` hold canvas, accent and colors used only in that mode. With both `light` and `dark`, and `skin` left out or set to \"system\", \"daylight\" or \"midnight\", the person's Light or dark choice in Settings picks the mode; otherwise `skin` or a top-level `canvas` fixes it.".into(),
        format!("Roles: {roles}."),
        "`font` is a font-family list. Bundled: \"Geist Variable\", \"Inter Variable\", \"Geist Mono Variable\". A font installed on the computer works by name, and a font file can be a theme file loaded with @font-face.".into(),
        String::new(),
        // `THEME_LIMITS.cssChars.toLocaleString("en")`.
        "CSS: `css` (up to 100,000 characters) applies after the app's own styles. Anything goes: borders, roundness, spacing, bubble shapes, backgrounds, @keyframes animations, hover effects.".into(),
        "The app's own rules can be more specific; add !important when a rule has no effect. Respect @media (prefers-reduced-motion: reduce) for big animations.".into(),
        "Never the internet: @import, image-set(), image(), src() and url() to any other address are removed, and so is any value with a backslash escape outside a string.".into(),
        format!("url() may name a theme file ({THEME_ASSET_PREFIX}<theme id>/<file>), a data: address or an #id."),
        "Theme files: add_theme_asset copies an image (png, jpg, webp, gif, avif, svg; animated is fine) or a font (woff2, woff, ttf, otf) from your workspace or this conversation's attachments into a theme, up to 10 MB each. It answers with the url() to use.".into(),
        String::new(),
        "Stable selectors (other class names change between releases, so never rely on them):".into(),
    ];
    lines.extend(
        THEME_HOOKS
            .iter()
            .map(|(selector, what)| format!("- {selector}: {what}")),
    );
    lines.extend([
        String::new(),
        "Calls: theme (optional id: also return that saved theme). set_theme with id and theme (the theme as JSON) saves and wears it; with only id it wears a saved theme, a built-in skin, or none. add_theme_asset with id and path.".into(),
        format!("theme_history lists the person's last {LOOK_HISTORY_LIMIT} look changes, newest first, each with its index and the look right after it. undo_theme goes back: steps (default 1) undoes that many changes; index returns to the look right after that entry, theme file and all. An undo is itself a change, so undoing it again is a redo."),
        String::new(),
        "You cannot see the result. Make one small change at a time, then ask the person how it looks.".into(),
        "Going back: \"undo that\", \"go back\", \"go back two changes\", \"how it was before\" → undo_theme with steps. \"The purple one from earlier\", \"the one from this morning\" → theme_history, then undo_theme with that index.".into(),
        "\"Revert\" or \"reset\" to the original, default or normal look → set_theme with id \"none\". Wear a built-in skin only when the person names one.".into(),
        "If a theme hides what the person needs, tell them: Cmd+Option+Shift+R on a Mac, Ctrl+Alt+Shift+R elsewhere resets to the default look, and opening the app with ?safe-look in its address starts it without the theme. The card in the conversation has Undo too.".into(),
    ]);
    lines.join("\n")
}

// ---- names ------------------------------------------------------------------------------------

fn lower_or_digit(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit()
}

/// `THEME_ID = /^[a-z0-9][a-z0-9-]{0,47}$/`.
pub fn is_theme_id(id: &str) -> bool {
    let mut chars = id.chars();
    id.len() <= 48
        && chars.next().is_some_and(lower_or_digit)
        && chars.all(|c| lower_or_digit(c) || c == '-')
}

const ASSET_KINDS: [&str; 11] = [
    "png", "jpg", "jpeg", "webp", "gif", "avif", "svg", "woff", "woff2", "ttf", "otf",
];

/// `THEME_ASSET_NAME = /^[a-z0-9][a-z0-9_-]{0,79}\.(png|jpe?g|webp|gif|avif|svg|woff2?|ttf|otf)$/`.
pub fn is_asset_name(name: &str) -> bool {
    let Some((stem, kind)) = name.split_once('.') else {
        return false;
    };
    let mut chars = stem.chars();
    stem.len() <= 80
        && chars.next().is_some_and(lower_or_digit)
        && chars.all(|c| lower_or_digit(c) || c == '_' || c == '-')
        && ASSET_KINDS.contains(&kind)
}

/// `themeAssetUrl(themeId, name)`.
pub fn theme_asset_url(theme_id: &str, name: &str) -> String {
    format!("{THEME_ASSET_PREFIX}{theme_id}/{name}")
}

/// `themeAssetType(name)`: the media type its ending names, or none. (For an ending that is a
/// property of every JavaScript object, such as `constructor`, the original answers that property;
/// no caller reaches it, because every caller checks the name first.)
pub fn theme_asset_type(name: &str) -> Option<&'static str> {
    let ending = name.rfind('.').map_or(name, |dot| &name[dot + 1..]);
    Some(match ending.to_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        _ => return None,
    })
}

/// `slugFor(name)`: lower case, compatibility-decomposed, every run of anything but `a-z0-9` a
/// dash, no dash at either end, forty characters, and `theme` when nothing is left.
pub fn slug_for(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let mut slug = String::new();
    let mut gap = false;
    for c in name.to_lowercase().nfkd() {
        if lower_or_digit(c) {
            if gap && !slug.is_empty() {
                slug.push('-');
            }
            gap = false;
            slug.push(c);
        } else {
            gap = true;
        }
    }
    // The dashes at the ends are cut before the forty, so the cut may leave one at the end.
    slug.truncate(40);
    if slug.is_empty() {
        "theme".to_owned()
    } else {
        slug
    }
}

// ---- JavaScript's view of a JSON value -----------------------------------------------------------

/// The own keys of an object in the order JavaScript lists them: a whole number first, in number
/// order, then the rest as written.
pub(crate) fn js_keys(entries: &[(String, Js)]) -> Vec<&str> {
    let mut keys: Vec<&(String, Js)> = entries
        .iter()
        .filter(|(_, value)| !matches!(value, Js::Undefined))
        .collect();
    keys.sort_by_key(|(key, _)| array_index(key).map_or((1, 0), |index| (0, index)));
    keys.into_iter().map(|(key, _)| key.as_str()).collect()
}

fn own<'a>(entries: &'a [(String, Js)], key: &str) -> Option<&'a Js> {
    entries
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, value)| value)
        .filter(|value| !matches!(value, Js::Undefined))
}

/// zod's name for what it received.
pub(crate) fn received(value: Option<&Js>) -> String {
    match value {
        None | Some(Js::Undefined) => "undefined".to_owned(),
        Some(Js::Null) => "null".to_owned(),
        Some(Js::Bool(_)) => "boolean".to_owned(),
        Some(Js::Num(n)) if n.is_nan() => "NaN".to_owned(),
        Some(Js::Num(n)) if n.is_infinite() => crate::js_text::number_string(*n),
        Some(Js::Num(_)) => "number".to_owned(),
        Some(Js::Str(_)) => "string".to_owned(),
        Some(Js::Arr(_)) => "array".to_owned(),
        Some(Js::Obj(_)) => "object".to_owned(),
    }
}

/// `String(value)`.
pub(crate) fn js_string(value: &Js) -> String {
    match value {
        Js::Null => "null".to_owned(),
        Js::Undefined => "undefined".to_owned(),
        Js::Bool(flag) => flag.to_string(),
        Js::Num(n) => crate::js_text::number_string(*n),
        Js::Str(text) => text.clone(),
        Js::Arr(items) => items
            .iter()
            .map(|item| match item {
                Js::Null | Js::Undefined => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Js::Obj(_) => "[object Object]".to_owned(),
    }
}

/// `Number(text)`: JavaScript's reading of a string as a number.
pub(crate) fn string_to_number(text: &str) -> f64 {
    let text = trim(text);
    if text.is_empty() {
        return 0.0;
    }
    let radix = |digits: &str, radix: u32| -> f64 {
        if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
            return f64::NAN;
        }
        digits.chars().fold(0.0, |sum, c| {
            sum * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))
        })
    };
    match text.get(..2) {
        Some("0x" | "0X") => return radix(&text[2..], 16),
        Some("0o" | "0O") => return radix(&text[2..], 8),
        Some("0b" | "0B") => return radix(&text[2..], 2),
        _ => {}
    }
    let (sign, rest) = match text.as_bytes()[0] {
        b'+' => (1.0, &text[1..]),
        b'-' => (-1.0, &text[1..]),
        _ => (1.0, text),
    };
    if rest == "Infinity" {
        return sign * f64::INFINITY;
    }
    // digits [. digits] [e [+-] digits], with a digit on at least one side of the point
    let bytes = rest.as_bytes();
    let mut at = 0;
    let digits = |at: &mut usize| {
        let from = *at;
        while bytes.get(*at).is_some_and(u8::is_ascii_digit) {
            *at += 1;
        }
        *at - from
    };
    let whole = digits(&mut at);
    let mut fraction = 0;
    if bytes.get(at) == Some(&b'.') {
        at += 1;
        fraction = digits(&mut at);
    }
    if whole + fraction == 0 {
        return f64::NAN;
    }
    if matches!(bytes.get(at), Some(b'e' | b'E')) {
        at += 1;
        if matches!(bytes.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        if digits(&mut at) == 0 {
            return f64::NAN;
        }
    }
    if at != bytes.len() {
        return f64::NAN;
    }
    rest.parse::<f64>().map_or(f64::NAN, |n| sign * n)
}

/// `Number(value)` as a comparison with a number takes it.
fn js_number(value: &Js) -> f64 {
    match value {
        Js::Null => 0.0,
        Js::Undefined => f64::NAN,
        Js::Bool(flag) => f64::from(u8::from(*flag)),
        Js::Num(n) => *n,
        Js::Str(text) => string_to_number(text),
        Js::Arr(_) | Js::Obj(_) => string_to_number(&js_string(value)),
    }
}

// ---- issues -----------------------------------------------------------------------------------

/// One thing zod says is wrong: where (`issue.path`, each part as text) and its message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub path: Vec<String>,
    pub message: String,
}

struct Issues {
    path: Vec<String>,
    list: Vec<Issue>,
}

impl Issues {
    fn new() -> Self {
        Self {
            path: Vec::new(),
            list: Vec::new(),
        }
    }

    fn say(&mut self, message: impl Into<String>) {
        self.list.push(Issue {
            path: self.path.clone(),
            message: message.into(),
        });
    }

    fn wrong_type(&mut self, expected: &str, value: Option<&Js>) {
        self.say(format!(
            "Invalid input: expected {expected}, received {}",
            received(value)
        ));
    }

    fn at<T>(&mut self, key: &str, run: impl FnOnce(&mut Self) -> T) -> T {
        self.path.push(key.to_owned());
        let out = run(self);
        self.path.pop();
        out
    }
}

/// A check of a string and the words said when it fails.
type Check = Option<(fn(&str) -> bool, &'static str)>;

/// The checks of one string schema, run in this order.
#[derive(Default)]
struct Text {
    trim: bool,
    min: Option<usize>,
    max: Option<usize>,
    pattern: Check,
    refine: Check,
}

impl Text {
    /// The parsed string, or none with the issues said.
    fn read(&self, value: Option<&Js>, issues: &mut Issues) -> Option<String> {
        let before = issues.list.len();
        let Some(Js::Str(text)) = value else {
            issues.wrong_type("string", value);
            // zod's length checks run on anything that has a `length`.
            let length = match value {
                Some(Js::Arr(items)) => Some((items.len() as f64, "array")),
                // a key set to null still is a length
                Some(Js::Obj(entries)) => {
                    own(entries, "length").map(|length| (js_number(length), "unknown"))
                }
                _ => None,
            };
            if let Some((length, origin)) = length {
                let (have, unit) = if origin == "array" {
                    ("to have", " items")
                } else {
                    ("to be", "")
                };
                // NaN is neither: both are said then.
                if let Some(min) = self.min
                    && (length.is_nan() || length < min as f64)
                {
                    issues.say(format!("Too small: expected {origin} {have} >={min}{unit}"));
                }
                if let Some(max) = self.max
                    && (length.is_nan() || length > max as f64)
                {
                    issues.say(format!("Too big: expected {origin} {have} <={max}{unit}"));
                }
            }
            return None;
        };
        let text = if self.trim { trim(text) } else { text.as_str() };
        // Counted in code points wherever the count of UTF-16 units leaves a doubt.
        let units = utf16_len(text);
        if let Some(min) = self.min {
            let length = if units >= min && units < min * 2 {
                text.chars().count()
            } else {
                units
            };
            if length < min {
                issues.say(format!(
                    "Too small: expected string to have >={min} characters"
                ));
            }
        }
        if let Some(max) = self.max
            && units > max
            && text.chars().count() > max
        {
            issues.say(format!(
                "Too big: expected string to have <={max} characters"
            ));
        }
        if let Some((fits, message)) = self.pattern
            && !fits(text)
        {
            issues.say(message);
        }
        if let Some((fits, message)) = self.refine
            && !fits(text)
        {
            issues.say(message);
        }
        (issues.list.len() == before).then(|| text.to_owned())
    }
}

/// `z.enum(values)`.
fn one_of(value: Option<&Js>, values: &[&str], issues: &mut Issues) -> Option<String> {
    match value {
        Some(Js::Str(text)) if values.contains(&text.as_str()) => Some(text.clone()),
        _ => {
            let listed = values
                .iter()
                .map(|value| format!("\"{value}\""))
                .collect::<Vec<_>>()
                .join("|");
            issues.say(if values.len() == 1 {
                format!("Invalid input: expected {listed}")
            } else {
                format!("Invalid option: expected one of {listed}")
            });
            None
        }
    }
}

/// A strict object: its entries, or none with `expected object` said.
fn object<'a>(value: Option<&'a Js>, issues: &mut Issues) -> Option<&'a [(String, Js)]> {
    match value {
        Some(Js::Obj(entries)) => Some(entries),
        _ => {
            issues.wrong_type("object", value);
            None
        }
    }
}

/// `Unrecognized key(s)`: said after the object's own keys, for every key outside `known`.
fn unrecognized(keys: Vec<&str>, issues: &mut Issues) {
    if keys.is_empty() {
        return;
    }
    let listed = keys
        .iter()
        .map(|key| format!("\"{key}\""))
        .collect::<Vec<_>>()
        .join(", ");
    issues.say(format!(
        "Unrecognized key{}: {listed}",
        if keys.len() > 1 { "s" } else { "" }
    ));
}

fn strict(entries: &[(String, Js)], known: &[&str], issues: &mut Issues) {
    unrecognized(
        js_keys(entries)
            .into_iter()
            .filter(|key| !known.contains(key))
            .collect(),
        issues,
    );
}

/// An optional key: absent is fine and none; present is read.
fn optional<T>(
    entries: &[(String, Js)],
    key: &str,
    issues: &mut Issues,
    read: impl FnOnce(Option<&Js>, &mut Issues) -> Option<T>,
) -> Option<T> {
    // JSON has no `undefined`: a key that is there is read, whatever it holds.
    let value = own(entries, key)?;
    issues.at(key, |issues| read(Some(value), issues))
}

// ---- a theme file -------------------------------------------------------------------------------

fn is_hex(text: &str) -> bool {
    text.strip_prefix('#').is_some_and(|digits| {
        matches!(digits.len(), 3 | 6) && digits.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// `/^[#a-z0-9(),.%\s/+-]+$/i`.
fn is_color(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "#(),.%/+-".contains(c) || is_ws(c))
}

/// `!/url|image|src|attr/i.test(value)`.
fn names_no_file(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    !["url", "image", "src", "attr"]
        .iter()
        .any(|word| lower.contains(word))
}

/// `/^[\w\s"',.-]*$/`.
fn is_font_list(text: &str) -> bool {
    text.chars()
        .all(|c| c.is_ascii_alphanumeric() || "_\"',.-".contains(c) || is_ws(c))
}

const NAME: Text = Text {
    trim: true,
    min: Some(1),
    max: Some(60),
    pattern: None,
    refine: None,
};
const HEX: Text = Text {
    trim: true,
    min: None,
    max: None,
    pattern: Some((is_hex, "a hex colour such as #1a2b3c")),
    refine: None,
};
const COLOR: Text = Text {
    trim: true,
    min: Some(1),
    max: Some(120),
    pattern: Some((
        is_color,
        "a CSS colour such as #1a2b3c, rgb(…) or color-mix(…)",
    )),
    refine: Some((names_no_file, "a colour, not a file")),
};
const FONT: Text = Text {
    trim: true,
    min: None,
    max: Some(300),
    pattern: Some((
        is_font_list,
        "a font-family list such as \"Inter Variable\", serif",
    )),
    refine: None,
};
const CSS: Text = Text {
    trim: false,
    min: None,
    max: Some(CSS_CHARS),
    pattern: None,
    refine: None,
};

/// Single colour roles, in the order they were written.
pub type Colors = Vec<(String, String)>;

/// `variant`: what `light` and `dark` hold.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Variant {
    pub canvas: Option<String>,
    pub accent: Option<String>,
    pub colors: Option<Colors>,
}

/// `ThemeFile`: a theme as it is saved, exported and sent by a bot.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ThemeFile {
    pub name: String,
    pub skin: Option<String>,
    pub canvas: Option<String>,
    pub accent: Option<String>,
    pub colors: Option<Colors>,
    pub light: Option<Variant>,
    pub dark: Option<Variant>,
    pub font: Option<String>,
    pub css: Option<String>,
}

fn colors_js(colors: &Colors) -> Js {
    Js::Obj(
        colors
            .iter()
            .map(|(role, color)| (role.clone(), Js::Str(color.clone())))
            .collect(),
    )
}

fn put(entries: &mut Vec<(String, Js)>, key: &str, value: Option<Js>) {
    if let Some(value) = value {
        entries.push((key.to_owned(), value));
    }
}

impl Variant {
    fn to_js(&self) -> Js {
        let mut entries = Vec::new();
        put(&mut entries, "canvas", self.canvas.clone().map(Js::Str));
        put(&mut entries, "accent", self.accent.clone().map(Js::Str));
        put(&mut entries, "colors", self.colors.as_ref().map(colors_js));
        Js::Obj(entries)
    }
}

impl ThemeFile {
    /// The file as JavaScript holds it: its keys in the schema's order.
    pub fn to_js(&self) -> Js {
        let mut entries = vec![("name".to_owned(), Js::Str(self.name.clone()))];
        put(&mut entries, "skin", self.skin.clone().map(Js::Str));
        put(&mut entries, "canvas", self.canvas.clone().map(Js::Str));
        put(&mut entries, "accent", self.accent.clone().map(Js::Str));
        put(&mut entries, "colors", self.colors.as_ref().map(colors_js));
        put(
            &mut entries,
            "light",
            self.light.as_ref().map(Variant::to_js),
        );
        put(&mut entries, "dark", self.dark.as_ref().map(Variant::to_js));
        put(&mut entries, "font", self.font.clone().map(Js::Str));
        put(&mut entries, "css", self.css.clone().map(Js::Str));
        Js::Obj(entries)
    }

    /// `JSON.stringify(file)`.
    pub fn json(&self) -> String {
        self.to_js().stringify(false)
    }

    /// The file as `serde_json` holds it, for a route's answer.
    pub fn to_value(&self) -> serde_json::Value {
        self.to_js().to_value()
    }
}

/// `z.partialRecord(z.enum(THEME_COLOR_ROLES), color)`.
fn colors(value: Option<&Js>, issues: &mut Issues) -> Option<Colors> {
    let Some(Js::Obj(entries)) = value else {
        issues.wrong_type("record", value);
        return None;
    };
    let before = issues.list.len();
    let mut out = Colors::new();
    let mut unknown = Vec::new();
    for key in js_keys(entries) {
        if key == "__proto__" {
            continue;
        }
        if !THEME_COLOR_ROLES.iter().any(|(role, _)| *role == key) {
            unknown.push(key);
            continue;
        }
        let read = issues.at(key, |issues| COLOR.read(own(entries, key), issues));
        if let Some(color) = read {
            out.push((key.to_owned(), color));
        }
    }
    unrecognized(unknown, issues);
    (issues.list.len() == before).then_some(out)
}

fn variant(value: Option<&Js>, issues: &mut Issues) -> Option<Variant> {
    let entries = object(value, issues)?;
    let before = issues.list.len();
    let out = Variant {
        canvas: optional(entries, "canvas", issues, |v, i| HEX.read(v, i)),
        accent: optional(entries, "accent", issues, |v, i| HEX.read(v, i)),
        colors: optional(entries, "colors", issues, colors),
    };
    strict(entries, &["canvas", "accent", "colors"], issues);
    (issues.list.len() == before).then_some(out)
}

fn theme_file(value: Option<&Js>, issues: &mut Issues) -> Option<ThemeFile> {
    let entries = object(value, issues)?;
    let before = issues.list.len();
    let name = issues.at("name", |issues| NAME.read(own(entries, "name"), issues));
    let out = ThemeFile {
        name: name.unwrap_or_default(),
        skin: optional(entries, "skin", issues, |v, i| one_of(v, &SKINS, i)),
        canvas: optional(entries, "canvas", issues, |v, i| HEX.read(v, i)),
        accent: optional(entries, "accent", issues, |v, i| HEX.read(v, i)),
        colors: optional(entries, "colors", issues, colors),
        light: optional(entries, "light", issues, variant),
        dark: optional(entries, "dark", issues, variant),
        font: optional(entries, "font", issues, |v, i| FONT.read(v, i)),
        css: optional(entries, "css", issues, |v, i| CSS.read(v, i)),
    };
    strict(
        entries,
        &[
            "name", "skin", "canvas", "accent", "colors", "light", "dark", "font", "css",
        ],
        issues,
    );
    (issues.list.len() == before).then_some(out)
}

/// `themeFileSchema.safeParse(value)`: the theme with its strings trimmed and its keys in the
/// schema's order, or every issue in zod's order.
/// Called at `server/themes/store.ts:72`, `server/themes/tool.ts:98`, `server/themes/routes.ts:15`
/// (`saveBody`, where the path of each issue begins with `theme`).
pub fn parse_theme_file(value: &Js) -> Result<ThemeFile, Vec<Issue>> {
    let mut issues = Issues::new();
    match theme_file(Some(value), &mut issues) {
        Some(file) if issues.list.is_empty() => Ok(file),
        _ => Err(issues.list),
    }
}

/// `saveBody.safeParse(body)` (`server/themes/routes.ts:15, 107`): `{ theme }` and nothing else.
/// Each issue's path begins with `theme`; an unknown key of the body is said last, with no path.
pub fn parse_save_body(body: &Js) -> Result<ThemeFile, Vec<Issue>> {
    let mut issues = Issues::new();
    let file = object(Some(body), &mut issues).and_then(|entries| {
        let file = issues.at("theme", |issues| theme_file(own(entries, "theme"), issues));
        strict(entries, &["theme"], &mut issues);
        file
    });
    match file {
        Some(file) if issues.list.is_empty() => Ok(file),
        _ => Err(issues.list),
    }
}

/// `nameBody`'s rule (`server/themes/routes.ts:16`), which is the theme file's own for `name`:
/// trimmed, one to sixty characters. None when it does not fit.
pub fn clean_name(name: &str) -> Option<String> {
    NAME.read(Some(&Js::Str(name.to_owned())), &mut Issues::new())
}

/// Whether `skin` is a built-in skin's id or `system` (`activeBody`, `server/themes/routes.ts:14`).
pub fn is_skin(skin: &str) -> bool {
    SKINS.contains(&skin)
}

// ---- an exported theme --------------------------------------------------------------------------

/// `ThemeExport`: one file, the theme with its files inlined as `data:` addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeExport {
    pub id: Option<String>,
    pub theme: ThemeFile,
    /// Each file's name and its `data:<type>;base64,<bytes>` address, in the order written.
    pub assets: Option<Vec<(String, String)>>,
}

impl ThemeExport {
    /// The export as JavaScript holds it: `{ mausbotTheme, id?, theme, assets? }`.
    pub fn to_js(&self) -> Js {
        let mut entries = vec![(
            "mausbotTheme".to_owned(),
            Js::Num(f64::from(THEME_EXPORT_VERSION)),
        )];
        put(&mut entries, "id", self.id.clone().map(Js::Str));
        entries.push(("theme".to_owned(), self.theme.to_js()));
        put(
            &mut entries,
            "assets",
            self.assets.as_ref().map(|assets| {
                Js::Obj(
                    assets
                        .iter()
                        .map(|(name, address)| (name.clone(), Js::Str(address.clone())))
                        .collect(),
                )
            }),
        );
        Js::Obj(entries)
    }

    /// `JSON.stringify(export)`.
    pub fn json(&self) -> String {
        self.to_js().stringify(false)
    }
}

/// `/^data:[\w/+.-]+;base64,[A-Za-z0-9+/=]+$/`.
fn is_data_address(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("data:") else {
        return false;
    };
    let Some((kind, bytes)) = rest.split_once(";base64,") else {
        return false;
    };
    !kind.is_empty()
        && kind
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_/+.-".contains(&b))
        && !bytes.is_empty()
        && bytes
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
}

/// `themeExportSchema.safeParse(value)`: the export, or none when it does not fit (the route says
/// one sentence whatever is wrong). Called at `server/themes/routes.ts:82`.
pub fn parse_theme_export(value: &Js) -> Option<ThemeExport> {
    let mut issues = Issues::new();
    let entries = object(Some(value), &mut issues)?;
    if !matches!(own(entries, "mausbotTheme"), Some(Js::Num(n)) if *n == f64::from(THEME_EXPORT_VERSION))
    {
        return None;
    }
    let id = match own(entries, "id") {
        None => None,
        Some(Js::Str(id)) if is_theme_id(id) => Some(id.clone()),
        Some(_) => return None,
    };
    let theme = theme_file(own(entries, "theme"), &mut issues)?;
    let assets = match own(entries, "assets") {
        None => None,
        Some(Js::Obj(files)) => {
            let mut out = Vec::new();
            for name in js_keys(files) {
                if name == "__proto__" {
                    continue;
                }
                let Some(Js::Str(address)) = own(files, name) else {
                    return None;
                };
                // `max(Math.ceil(assetBytes * 1.4))`, in code points; an address that fits is ASCII.
                if !is_asset_name(name) || address.len() > 14_680_064 || !is_data_address(address) {
                    return None;
                }
                out.push((name.to_owned(), address.clone()));
            }
            Some(out)
        }
        Some(_) => return None,
    };
    strict(
        entries,
        &["mausbotTheme", "id", "theme", "assets"],
        &mut issues,
    );
    issues
        .list
        .is_empty()
        .then_some(ThemeExport { id, theme, assets })
}

// ---- CSS ----------------------------------------------------------------------------------------

crate::js_text::pattern!(loads_by_name, r"image-set\(|\bimage\(|\bsrc\(", true);

fn ws_unit(unit: Option<&u16>) -> bool {
    unit.and_then(|unit| char::from_u32(u32::from(*unit)))
        .is_some_and(is_ws)
}

fn find_units(text: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if from > text.len() {
        return None;
    }
    text[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|at| at + from)
}

fn trim_units(mut units: &[u16]) -> &[u16] {
    while ws_unit(units.first()) {
        units = &units[1..];
    }
    while ws_unit(units.last()) {
        units = &units[..units.len() - 1];
    }
    units
}

/// `/^\/api\/theme-assets\/[a-z0-9][a-z0-9-]{0,47}\/[a-z0-9][a-z0-9_-]{0,79}\.[a-z0-9]{2,5}$/`.
fn is_asset_url(target: &str) -> bool {
    let Some(rest) = target.strip_prefix(THEME_ASSET_PREFIX) else {
        return false;
    };
    let Some((id, file)) = rest.split_once('/') else {
        return false;
    };
    let Some((stem, kind)) = file.split_once('.') else {
        return false;
    };
    let mut chars = stem.chars();
    is_theme_id(id)
        && stem.len() <= 80
        && chars.next().is_some_and(lower_or_digit)
        && chars.all(|c| lower_or_digit(c) || c == '_' || c == '-')
        && (2..=5).contains(&kind.len())
        && kind.chars().all(lower_or_digit)
}

/// `themeUrlAllowed(target)`: an inline `data:` address, a fragment, or a theme file on this server.
pub fn theme_url_allowed(target: &str) -> bool {
    target
        .get(..5)
        .is_some_and(|start| start.eq_ignore_ascii_case("data:"))
        || target.starts_with('#')
        || (is_asset_url(target) && !target.contains(".."))
}

/// `urlTargets(text)`: every `url()` argument, or none when one cannot be read cleanly.
///
/// The original looks for `url(` in the lower-cased text and then reads the text itself at those
/// places. Lower-casing can make a text longer (`İ` becomes two characters), and then the places no
/// longer line up: this reads the same places, counted in UTF-16 units as the original counts.
fn url_targets(text: &str) -> Option<Vec<String>> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let lower: Vec<u16> = text.to_lowercase().encode_utf16().collect();
    let needle: Vec<u16> = "url(".encode_utf16().collect();
    let (quote, apostrophe, close_paren, open_paren) = (
        u16::from(b'"'),
        u16::from(b'\''),
        u16::from(b')'),
        u16::from(b'('),
    );
    let mut found = Vec::new();
    let mut at = find_units(&lower, &needle, 0);
    while let Some(start) = at {
        let mut index = start + 4;
        while ws_unit(units.get(index)) {
            index += 1;
        }
        let target: &[u16] = match units.get(index) {
            Some(&mark) if mark == quote || mark == apostrophe => {
                let close = find_units(&units, &[mark], index + 1)?;
                let target = &units[index + 1..close];
                index = close + 1;
                while ws_unit(units.get(index)) {
                    index += 1;
                }
                if units.get(index) != Some(&close_paren) {
                    return None;
                }
                target
            }
            _ => {
                let close = find_units(&units, &[close_paren], index)?;
                let target = trim_units(&units[index..close]);
                if target.iter().any(|unit| {
                    *unit == quote
                        || *unit == apostrophe
                        || *unit == open_paren
                        || ws_unit(Some(unit))
                }) {
                    return None;
                }
                target
            }
        };
        found.push(String::from_utf16_lossy(trim_units(target)));
        at = find_units(&lower, &needle, start + 4);
    }
    Some(found)
}

/// `codeOnly(css)`: the text with comments and quoted strings blanked.
fn code_only(css: &str) -> String {
    let chars: Vec<char> = css.chars().collect();
    let mut out = String::with_capacity(css.len());
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if c == '/' && chars.get(index + 1) == Some(&'*') {
            let end = (index + 2..chars.len().saturating_sub(1))
                .find(|at| chars[*at] == '*' && chars[*at + 1] == '/');
            index = end.map_or(chars.len(), |end| end + 1);
            out.push(' ');
        } else if c == '"' || c == '\'' {
            let mut end = index + 1;
            while end < chars.len() && chars[end] != c && chars[end] != '\n' {
                end += if chars[end] == '\\' { 2 } else { 1 };
            }
            out.push(c);
            out.push(' ');
            out.push(c);
            index = end;
        } else {
            out.push(c);
        }
        index += 1;
    }
    out
}

/// `css.replace(/\/\*[\s\S]*?\*\//g, " ")`.
fn without_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(open) = rest.find("/*") {
        let Some(close) = rest[open + 2..].find("*/") else {
            break;
        };
        out.push_str(&rest[..open]);
        out.push(' ');
        rest = &rest[open + 2 + close + 2..];
    }
    out.push_str(rest);
    out
}

/// `themeCssProblem(css)`: the server's early answer on a theme's CSS, in words a bot or person can
/// act on; none when nothing in the text loads a file.
/// Called at `server/themes/store.ts:113` and `server/themes/tool.ts:102`.
pub fn theme_css_problem(css: &str) -> Option<String> {
    let code = code_only(css);
    if code.to_ascii_lowercase().contains("@import") {
        return Some("@import is not allowed: themes cannot load other stylesheets.".to_owned());
    }
    if code.contains('\\') {
        return Some("Backslash escapes are only allowed inside quoted strings.".to_owned());
    }
    if loads_by_name().test(&code) {
        return Some("image-set(), image() and src() are not allowed: use url() with a theme file or a data: address.".to_owned());
    }
    let Some(targets) = url_targets(&without_comments(css)) else {
        return Some(
            "A url() could not be read. Write url(\"/api/theme-assets/<theme>/<file>\")."
                .to_owned(),
        );
    };
    let remote = targets.iter().find(|target| !theme_url_allowed(target))?;
    Some(format!(
        "url({}) is not allowed: themes load only their own files ({THEME_ASSET_PREFIX}<theme>/<file>), data: addresses or #ids, never the internet.",
        crate::js::slice_utf16(remote, 0, 80)
    ))
}

/// `rehomeThemeCss(css, fromId, toId)`: the theme's `url()` targets under this server's theme files,
/// pointed at another theme.
pub fn rehome_theme_css(css: &str, from_id: &str, to_id: &str) -> String {
    css.replace(
        &format!("{THEME_ASSET_PREFIX}{from_id}/"),
        &format!("{THEME_ASSET_PREFIX}{to_id}/"),
    )
}

/// A value as this module's checks take it, from one `serde_json` parsed (a route's body). A number
/// keeps its value as a double, as it has in JavaScript.
pub fn js_from_value(value: &serde_json::Value) -> Js {
    match value {
        serde_json::Value::Null => Js::Null,
        serde_json::Value::Bool(flag) => Js::Bool(*flag),
        serde_json::Value::Number(n) => Js::Num(n.as_f64().unwrap_or(f64::NAN)),
        serde_json::Value::String(text) => Js::Str(text.clone()),
        serde_json::Value::Array(items) => Js::Arr(items.iter().map(js_from_value).collect()),
        serde_json::Value::Object(map) => Js::Obj(
            map.iter()
                .map(|(key, value)| (key.clone(), js_from_value(value)))
                .collect(),
        ),
    }
}

/// A theme file inside another file (a look history, an export): the theme, or none.
pub(crate) fn read_theme_file(value: Option<&Js>) -> Option<ThemeFile> {
    let mut issues = Issues::new();
    theme_file(value, &mut issues).filter(|_| issues.list.is_empty())
}

/// An object's own value for a key, as JavaScript reads `object[key]` of parsed JSON.
pub(crate) fn own_value<'a>(entries: &'a [(String, Js)], key: &str) -> Option<&'a Js> {
    own(entries, key)
}
