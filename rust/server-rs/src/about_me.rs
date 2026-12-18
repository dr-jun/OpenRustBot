//! About me helper (`server/about-me.ts`): filters lines matching a forgotten passage without
//! judging the bot-name attribution prefix.

use std::sync::OnceLock;

use regex::Regex;

use crate::js::{WS, trim};
use crate::profile_learned::strip_learned_prefix;

fn strip_bullet(line: &str) -> &str {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(&format!(r"^[{WS}]*(?:[-*•]|[0-9]+[.)])[{WS}]+")).expect("bullet regex")
    });
    match re.find(line) {
        Some(m) => &line[m.end()..],
        None => line,
    }
}

/// `withoutMentionedLines` (`server/about-me.ts:8-17`).
pub fn without_mentioned_lines<F: Fn(&str) -> bool>(
    about_me: &str,
    mentions: F,
) -> (String, Vec<String>) {
    let mut removed = Vec::new();
    let mut kept = Vec::new();
    for line in about_me.split('\n') {
        let without_learned = strip_learned_prefix(line);
        let fact = trim(strip_bullet(without_learned));
        if fact.is_empty() || !mentions(fact) {
            kept.push(line);
        } else {
            removed.push(fact.to_owned());
        }
    }
    (kept.join("\n"), removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_upkeep::entries::passage_matcher;

    #[test]
    fn ignores_bot_name_prefix_when_matching_forgotten_passage() {
        let matcher = passage_matcher("Helper").unwrap();
        let text = "- 2026-11-28 · learned by Helper · Likes tea\n- Uses Helper CLI\n";
        let (next, removed) = without_mentioned_lines(text, |s| matcher.matches(s));
        assert_eq!(removed, vec!["Uses Helper CLI".to_owned()]);
        assert_eq!(next, "- 2026-11-28 · learned by Helper · Likes tea\n");
    }
}
