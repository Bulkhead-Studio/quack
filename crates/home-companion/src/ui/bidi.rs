// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Bidirectional text helpers (UAX #9 isolation) for Hebrew and mixed RTL/LTR strings.
//!
//! Slint (`i-slint-core 1.18` with `parley` + `harfrust`) performs UAX #9 BiDi reordering,
//! but strings containing Hebrew alongside Latin tokens or digits (e.g. `"YouTube מוכן"` or
//! `"3:30 דקות"`) need an explicit Right-to-Left Isolate (`RLI` `U+2067` ... `PDI` `U+2069`)
//! so the phrase keeps RTL reading order when embedded in an LTR UI layout.

/// Unicode Right-to-Left Isolate (RLI).
pub const RLI: char = '\u{2067}';
/// Unicode Left-to-Right Isolate (LRI).
pub const LRI: char = '\u{2066}';
/// Unicode Pop Directional Isolate (PDI).
pub const PDI: char = '\u{2069}';

/// True if `c` is a Hebrew character (block `U+0590..=U+05FF` or presentation forms `U+FB1D..=U+FB4F`).
pub fn is_hebrew_char(c: char) -> bool {
    matches!(c, '\u{0590}'..='\u{05FF}' | '\u{FB1D}'..='\u{FB4F}')
}

/// True if `c` is a strongly Right-to-Left script character (Hebrew, Arabic, Syriac, Thaana, NKo).
pub fn is_rtl_char(c: char) -> bool {
    is_hebrew_char(c)
        || matches!(
            c,
            '\u{0600}'..='\u{06FF}'
                | '\u{0700}'..='\u{074F}'
                | '\u{0750}'..='\u{077F}'
                | '\u{0780}'..='\u{07BF}'
                | '\u{07C0}'..='\u{07FF}'
                | '\u{08A0}'..='\u{08FF}'
                | '\u{FB50}'..='\u{FDFF}'
                | '\u{FE70}'..='\u{FEFF}'
        )
}

/// True if `text` contains at least one Hebrew character.
pub fn contains_hebrew(text: &str) -> bool {
    text.chars().any(is_hebrew_char)
}

/// True if `text` contains at least one RTL character (Hebrew, Arabic, etc.).
pub fn contains_rtl(text: &str) -> bool {
    text.chars().any(is_rtl_char)
}

/// Wraps strings containing RTL characters (such as Hebrew or mixed `"YouTube מוכן"` / `"3:30 דקות"`)
/// in Unicode Right-to-Left Isolate (`\u{2067}...\u{2069}`).
///
/// Pure LTR strings (English, Italian, Russian/Cyrillic, digits) are returned unchanged, and
/// strings already wrapped in `RLI..PDI` are not double-wrapped.
pub fn wrap_rtl_isolate(text: &str) -> String {
    if text.is_empty() || !contains_rtl(text) {
        return text.to_string();
    }
    if text.starts_with(RLI) && text.ends_with(PDI) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + RLI.len_utf8() + PDI.len_utf8());
    out.push(RLI);
    out.push_str(text);
    out.push(PDI);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_hebrew_and_mixed_strings_in_rli_pdi() {
        assert_eq!(
            wrap_rtl_isolate("YouTube מוכן"),
            "\u{2067}YouTube מוכן\u{2069}"
        );
        assert_eq!(wrap_rtl_isolate("3:30 דקות"), "\u{2067}3:30 דקות\u{2069}");
        assert_eq!(wrap_rtl_isolate("שלום עולם"), "\u{2067}שלום עולם\u{2069}");
    }

    #[test]
    fn leaves_ltr_english_and_russian_untouched() {
        assert_eq!(wrap_rtl_isolate("Hello world"), "Hello world");
        assert_eq!(wrap_rtl_isolate("Привет мир"), "Привет мир");
        assert_eq!(wrap_rtl_isolate("12:34"), "12:34");
        assert_eq!(wrap_rtl_isolate(""), "");
    }

    #[test]
    fn wrap_is_idempotent() {
        let once = wrap_rtl_isolate("YouTube מוכן");
        let twice = wrap_rtl_isolate(&once);
        assert_eq!(once, twice);
    }

    #[test]
    fn script_detectors_match_expected_ranges() {
        assert!(contains_hebrew("מוכן"));
        assert!(contains_hebrew("YouTube מוכן"));
        assert!(!contains_hebrew("Привет"));
        assert!(!contains_hebrew("YouTube ready"));
        assert!(contains_rtl("3:30 דקות"));
    }
}
