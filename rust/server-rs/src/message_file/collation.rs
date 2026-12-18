//! The order of `names.sort((a, b) => a.localeCompare(b))` (`server/message-file.ts:556`).
//!
//! `localeCompare` with no arguments is ICU's collator for the process's locale at its default strength.
//! For English, and for every locale without rules of its own, that is the CLDR root collation: the
//! Unicode Collation Algorithm over CLDR's root table, three levels, punctuation not ignored. This file is
//! that algorithm (UTS #10: normalise to NFD, map to collation elements with contractions, compare the
//! primary weights, then the secondary, then the tertiary), written out because the workspace carries no
//! ICU collator and its data would be the largest thing in it.
//!
//! What it covers: the table in `collation_table.rs`, cut from CLDR 48's `allkeys_CLDR.txt` (the CLDR that
//! the original's Node 24 carries) to the ranges `scripts/record-message-links.mjs` lists: Latin with all
//! its extensions, marks and ligatures, Greek, Cyrillic (U+0000–U+052F, U+1D00–U+1FFF, U+2C60–U+2C7F,
//! U+A720–U+A7FF, U+AB30–U+AB6F, U+FB00–U+FB06), Hangul jamo of every block (so every Hangul syllable,
//! composed or not), U+2000–U+2BFF and U+2E00–U+2E7F (punctuation, currency, letterlike, numbers, arrows,
//! mathematics, enclosed letters, shapes, dingbats), U+3000–U+30FF and U+31F0–U+33FF (CJK punctuation,
//! kana, enclosed and compatibility forms), half- and fullwidth forms, variation selectors, mathematical
//! letters (U+1D400–U+1D7FF), emoji (U+1F000–U+1FAFF) and tag characters. Han ideographs get the
//! algorithm's implicit weights, as in the root collation itself.
//!
//! What it does not cover: every other script (Arabic, Hebrew, Thai, the Indic scripts, …). Their letters
//! get the weight of an unassigned code point, so they sort after everything else, in code point order,
//! where ICU puts each script at its place before Hangul and Han and orders it by its own rules. A locale
//! with rules of its own (Swedish, Korean hanja, …) is not followed either: the root order is.

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::canonical_combining_class;

use super::collation_table::{CONTRACTIONS, ELEMENTS, SINGLE};

type Element = (u16, u16, u8);

fn table_elements(start: u16, count: u8) -> &'static [Element] {
    &ELEMENTS[usize::from(start)..usize::from(start) + usize::from(count)]
}

fn single(code: u32) -> Option<&'static [Element]> {
    SINGLE
        .binary_search_by_key(&code, |(point, _, _)| *point)
        .ok()
        .map(|index| table_elements(SINGLE[index].1, SINGLE[index].2))
}

fn contraction(sequence: &[u32]) -> Option<&'static [Element]> {
    CONTRACTIONS
        .iter()
        .find(|(points, _, _)| *points == sequence)
        .map(|(_, start, count)| table_elements(*start, *count))
}

/// UTS #10 section 10.1.3: the two elements of a code point the table does not hold.
fn implicit(code: u32) -> [Element; 2] {
    let core_han = matches!(code, 0x4e00..=0x9fff | 0xfa0e | 0xfa0f | 0xfa11 | 0xfa13 | 0xfa14 | 0xfa1f | 0xfa21 | 0xfa23 | 0xfa24 | 0xfa27..=0xfa29);
    let other_han =
        matches!(code, 0x3400..=0x4dbf | 0x20000..=0x2a6df | 0x2a700..=0x2ee5d | 0x30000..=0x3347f);
    let base: u32 = if core_han {
        0xfb40
    } else if other_han {
        0xfb80
    } else {
        0xfbc0
    };
    [
        ((base + (code >> 15)) as u16, 0x20, 2),
        (((code & 0x7fff) | 0x8000) as u16, 0, 0),
    ]
}

/// The collation elements of `text`, in order.
fn elements(text: &str) -> Vec<Element> {
    let points: Vec<char> = text.nfd().collect();
    let mut taken = vec![false; points.len()];
    let mut out = Vec::with_capacity(points.len() + 4);
    let mut index = 0;
    while index < points.len() {
        if taken[index] {
            index += 1;
            continue;
        }
        let mut sequence = vec![points[index] as u32];
        let mut found = single(sequence[0]);
        let mut next = index + 1;
        // The longest match that follows directly...
        while next < points.len() && !taken[next] {
            sequence.push(points[next] as u32);
            match contraction(&sequence) {
                Some(longer) => {
                    found = Some(longer);
                    next += 1;
                }
                None => {
                    sequence.pop();
                    break;
                }
            }
        }
        // ...then any combining mark further on that no mark of the same or a higher class stands before.
        let mut blocking = 0u8;
        for later in next..points.len() {
            let class = canonical_combining_class(points[later]);
            if class == 0 {
                break;
            }
            if taken[later] {
                continue;
            }
            if blocking >= class {
                continue;
            }
            sequence.push(points[later] as u32);
            match contraction(&sequence) {
                Some(longer) => {
                    found = Some(longer);
                    taken[later] = true;
                }
                None => {
                    sequence.pop();
                    blocking = blocking.max(class);
                }
            }
        }
        match found {
            Some(list) => out.extend_from_slice(list),
            None => out.extend_from_slice(&implicit(sequence[0])),
        }
        index = next;
    }
    out
}

/// The sort key of `text`: its primary weights, a zero, its secondary weights, a zero, its tertiary weights.
pub(super) fn sort_key(text: &str) -> Vec<u16> {
    let list = elements(text);
    let mut key = Vec::with_capacity(list.len() * 3 + 2);
    key.extend(
        list.iter()
            .map(|element| element.0)
            .filter(|weight| *weight != 0),
    );
    key.push(0);
    key.extend(
        list.iter()
            .map(|element| element.1)
            .filter(|weight| *weight != 0),
    );
    key.push(0);
    key.extend(
        list.iter()
            .map(|element| u16::from(element.2))
            .filter(|weight| *weight != 0),
    );
    key
}
