//! Folding text before secret detection.
//!
//! A credential filter that reads the raw characters is blind to a keyword
//! with a zero-width space inside (`pass\u{200B}word`), a soft hyphen, a bidi
//! control, full-width letters (`ｐａｓｓｗｏｒｄ`) or any other compatibility
//! form. The detectors therefore run on a *folded* copy of the text:
//!
//! * invisible and format characters are dropped (the Unicode `Cf` class, plus
//!   the other characters that draw nothing: soft hyphen, combining grapheme
//!   joiner, variation selectors, Hangul fillers, tag characters),
//! * the rest is put through NFKC, so full-width forms, ligatures, circled
//!   letters and the many Unicode spaces become their plain counterparts.
//!
//! The folded text is only used to *decide*. Spans found in it are mapped back
//! onto the original ([`Folded::start`] / [`Folded::end`]), and a caller that
//! keeps or shows text keeps the original, which is unchanged when it passes.
//!
//! Letter case is not folded here: the labels (`password`, `şifre`, ...) are
//! matched case-insensitively by the detectors, while a key body such as
//! `AKIA...` is case-sensitive by definition.
//!
//! ASCII control characters (NUL, backspace, vertical tab, form feed, escape,
//! DEL, ...) split a keyword just as well (`pass\u{000B}word`) and are dropped
//! too. Tab, line feed and carriage return are not: they are the separators of
//! ordinary text, and dropping them would glue a value onto the next line
//! (`password: hunter2\nthanks` would read `hunter2thanks`). A keyword split
//! by one of those three still reads as two words to a person.
//!
//! ASCII text without such a control character has nothing to fold and is
//! never copied.

use std::ops::Range;

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::canonical_combining_class;

/// Characters that draw nothing (or only steer the layout of their
/// neighbours). Text with one of them inside a word reads as that word to a
/// person, so detection must not see them.
#[must_use]
pub fn is_invisible(c: char) -> bool {
    matches!(
        c,
        // Soft hyphen.
        '\u{00AD}'
        // Combining grapheme joiner.
        | '\u{034F}'
        // Arabic number signs, letter mark, end of ayah, Syriac abbreviation
        // mark, Arabic pound / piastre marks and disputed end of ayah.
        | '\u{0600}'..='\u{0605}'
        | '\u{061C}'
        | '\u{06DD}'
        | '\u{070F}'
        | '\u{0890}'..='\u{0891}'
        | '\u{08E2}'
        // Hangul choseong / jungseong fillers.
        | '\u{115F}'..='\u{1160}'
        // Khmer inherent vowels.
        | '\u{17B4}'..='\u{17B5}'
        // Mongolian free variation selectors and vowel separator.
        | '\u{180B}'..='\u{180F}'
        // Zero-width space / joiners, direction marks.
        | '\u{200B}'..='\u{200F}'
        // Line and paragraph separators: they never show in the middle of a
        // word, so a keyword split by one reads as that keyword.
        | '\u{2028}'..='\u{2029}'
        // Bidi embeddings and overrides (LRE, RLE, PDF, LRO, RLO).
        | '\u{202A}'..='\u{202E}'
        // Word joiner, invisible operators, isolates, deprecated controls.
        | '\u{2060}'..='\u{206F}'
        // Hangul filler, halfwidth Hangul filler.
        | '\u{3164}'
        | '\u{FFA0}'
        // Variation selectors.
        | '\u{FE00}'..='\u{FE0F}'
        // Byte order mark / zero-width no-break space.
        | '\u{FEFF}'
        // Interlinear annotation anchors.
        | '\u{FFF9}'..='\u{FFFB}'
        // Brahmi / Kaithi number joiners, Egyptian hieroglyph format controls,
        // shorthand and musical format controls.
        | '\u{110BD}'
        | '\u{110CD}'
        | '\u{13430}'..='\u{1343F}'
        | '\u{1BCA0}'..='\u{1BCA3}'
        | '\u{1D173}'..='\u{1D17A}'
        // Tag characters and supplementary variation selectors.
        | '\u{E0000}'..='\u{E007F}'
        | '\u{E0100}'..='\u{E01EF}'
    )
}

/// An ASCII control that splits a keyword (`pass\u{000B}word`) without being
/// one of the separators of ordinary text (tab, line feed, carriage return).
fn is_dropped_control(c: char) -> bool {
    c.is_ascii_control() && !matches!(c, '\t' | '\n' | '\r')
}

/// True when ASCII `text` has something to fold after all.
fn has_dropped_control(text: &str) -> bool {
    text.chars().any(is_dropped_control)
}

/// `text` without its invisible characters ([`is_invisible`]). Borrowed when
/// there is nothing to drop.
#[must_use]
pub fn strip_invisible(text: &str) -> std::borrow::Cow<'_, str> {
    if text.is_ascii() || !text.contains(is_invisible) {
        return std::borrow::Cow::Borrowed(text);
    }
    std::borrow::Cow::Owned(text.chars().filter(|c| !is_invisible(*c)).collect())
}

/// One stretch of the original that the folded text spells differently.
#[derive(Debug, Clone, Copy)]
struct Edit {
    norm_start: usize,
    norm_end: usize,
    orig_start: usize,
    orig_end: usize,
}

/// A folded copy of a text, with the means to map byte spans of the copy back
/// onto the original.
#[derive(Debug)]
pub(crate) struct Folded {
    /// The folded text the detectors read.
    pub(crate) text: String,
    /// Stretches that differ, ordered. Everything between two of them is
    /// byte-for-byte the original, shifted.
    edits: Vec<Edit>,
}

impl Folded {
    /// Fold `text`; `None` when folding changes nothing (ASCII without control
    /// characters, or non-ASCII text that is already in folded form), so the
    /// caller scans the original. With `invisible_as_space`, an invisible
    /// character or ASCII control becomes a space instead of vanishing, which
    /// reads `password\u{200B}is x` as the words it was meant to be.
    pub(crate) fn new(text: &str, invisible_as_space: bool) -> Option<Self> {
        if text.is_ascii() && !has_dropped_control(text) {
            return None;
        }
        let mut out = String::with_capacity(text.len());
        let mut edits: Vec<Edit> = Vec::new();
        let mut chars = text.char_indices().peekable();
        while let Some((start, first)) = chars.next() {
            let norm_start = out.len();
            let mut end = start + first.len_utf8();
            if is_invisible(first) || is_dropped_control(first) {
                if invisible_as_space {
                    out.push(' ');
                }
                edits.push(Edit {
                    norm_start,
                    norm_end: out.len(),
                    orig_start: start,
                    orig_end: end,
                });
                continue;
            }
            // A base character and the combining marks after it compose
            // together (`e` + U+0301), so they are folded as one piece.
            while let Some(&(i, next)) = chars.peek() {
                if is_invisible(next) || canonical_combining_class(next) == 0 {
                    break;
                }
                end = i + next.len_utf8();
                chars.next();
            }
            let piece = &text[start..end];
            if piece.is_ascii() {
                out.push_str(piece);
                continue;
            }
            out.extend(piece.nfkc().filter(|c| !is_invisible(*c)));
            if out[norm_start..] != *piece {
                edits.push(Edit {
                    norm_start,
                    norm_end: out.len(),
                    orig_start: start,
                    orig_end: end,
                });
            }
        }
        if edits.is_empty() {
            return None;
        }
        Some(Self { text: out, edits })
    }

    /// The edit that holds folded byte `at`, or the number of edits that end
    /// at or before it.
    fn locate(&self, at: usize) -> Result<&Edit, usize> {
        let before = self.edits.partition_point(|e| e.norm_end <= at);
        match self.edits.get(before) {
            Some(e) if e.norm_start <= at => Ok(e),
            _ => Err(before),
        }
    }

    /// Original byte offset of folded byte `at` (a span start).
    pub(crate) fn start(&self, at: usize) -> usize {
        match self.locate(at) {
            Ok(e) => e.orig_start,
            Err(0) => at,
            Err(n) => at - self.edits[n - 1].norm_end + self.edits[n - 1].orig_end,
        }
    }

    /// Original byte offset one past folded span end `at` (exclusive).
    pub(crate) fn end(&self, at: usize) -> usize {
        let Some(last) = at.checked_sub(1) else {
            return self.start(at);
        };
        match self.locate(last) {
            Ok(e) => e.orig_end,
            Err(0) => at,
            Err(n) => last - self.edits[n - 1].norm_end + self.edits[n - 1].orig_end + 1,
        }
    }

    /// A span of the folded text as a span of the original.
    pub(crate) fn span(&self, folded: Range<usize>) -> Range<usize> {
        self.start(folded.start)..self.end(folded.end)
    }
}

/// The folded copies of `text` worth scanning besides `text` itself: none for
/// text that folding leaves alone, otherwise one with invisible characters
/// dropped and, when `text` has any, one with each turned into a space.
pub(crate) fn folds(text: &str) -> Vec<Folded> {
    let Some(dropped) = Folded::new(text, false) else {
        return Vec::new();
    };
    let spaced = if text.contains(is_invisible) {
        Folded::new(text, true)
    } else {
        None
    };
    let mut out = vec![dropped];
    out.extend(spaced);
    out
}

/// Merge spans that overlap or touch, sorted by start.
pub(crate) fn merge_spans(mut spans: Vec<Range<usize>>) -> Vec<Range<usize>> {
    spans.sort_by_key(|s| (s.start, std::cmp::Reverse(s.end)));
    let mut out: Vec<Range<usize>> = Vec::with_capacity(spans.len());
    for s in spans {
        match out.last_mut() {
            Some(last) if s.start <= last.end => last.end = last.end.max(s.end),
            _ => out.push(s),
        }
    }
    out
}

/// The text the detectors should *also* read, as plain strings: `text` with
/// invisible characters dropped and NFKC applied, and, when it had invisible
/// characters, the same with each of them turned into a space. Empty when
/// `text` is already in folded form (pure ASCII, almost always).
///
/// For a detector that works on strings and has no use for spans: run it on
/// `text` and on every returned string, and treat a hit in any of them as a
/// hit. Never store or display a returned string in place of `text`.
#[must_use]
pub fn fold_for_detection(text: &str) -> Vec<String> {
    folds(text).into_iter().map(|f| f.text).collect()
}

/// Run a `mask` that works on plain strings (a keyword mask, a regex) over
/// `text` read in every folded spelling, and return the masked text.
///
/// `mask` runs on `text` as it is, then on each folded copy of that result
/// ([`fold_for_detection`]); the first copy it changes gives the result. So a
/// secret that only one spelling shows (`Bearer<ZWSP>abc` reads as two words
/// with the invisible character as a space, as one with it dropped) is masked.
/// The result is always a folded spelling (invisible characters dropped), as
/// these display sinks always showed, never the original: use it for display
/// and logs, never to store.
///
/// When both folded copies have something to mask, the first (invisible
/// characters dropped) wins and a secret that only the other shows stays in
/// the output: a caller that needs every hit uses the spans of
/// [`crate::detect_secrets`] instead.
pub fn mask_folded(text: &str, mask: impl Fn(&str) -> String) -> String {
    let own = mask(text);
    let folds = fold_for_detection(&own);
    let first = folds.first().cloned();
    folds
        .into_iter()
        .find_map(|f| {
            let m = mask(&f);
            (m != f).then_some(m)
        })
        .or(first)
        .unwrap_or(own)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_and_already_folded_text_is_not_copied() {
        assert!(Folded::new("plain ascii", false).is_none());
        assert!(Folded::new("Şifre ve 密码 😀 café", false).is_none());
        assert_eq!(fold_for_detection("plain ascii"), Vec::<String>::new());
        assert_eq!(
            fold_for_detection("Merhaba dünya, 你好 👋"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn ascii_control_characters_are_folded_and_line_separators_are_invisible() {
        // Every C0 control and DEL but tab, line feed and carriage return
        // splits a keyword in ASCII-only text.
        for b in (0u8..=0x1F).chain([0x7F]) {
            if matches!(b, b'\t' | b'\n' | b'\r') {
                continue;
            }
            let t = format!("pass{}word", char::from(b));
            let f = Folded::new(&t, false).unwrap_or_else(|| panic!("{b:#04x}"));
            assert_eq!(f.text, "password", "{b:#04x}");
            assert_eq!(&t[f.span(0..8)], t, "{b:#04x}");
            assert_eq!(fold_for_detection(&t), vec!["password"], "{b:#04x}");
        }
        // U+2028 / U+2029 are invisible, so they also get a spaced copy.
        assert!(is_invisible('\u{2028}') && is_invisible('\u{2029}'));
        assert_eq!(
            fold_for_detection("pass\u{2028}word"),
            vec!["password", "pass word"]
        );
        // The spaced copy turns an ASCII control into a space as well.
        let t = "a\u{000B}b\u{200B}c";
        assert_eq!(Folded::new(t, false).unwrap().text, "abc");
        assert_eq!(Folded::new(t, true).unwrap().text, "a b c");
        // The separators of ordinary text stay: nothing to fold.
        assert!(Folded::new("one\ttwo\r\nthree\n", false).is_none());
        assert_eq!(
            fold_for_detection("one\ttwo\r\nthree\n"),
            Vec::<String>::new()
        );
        // Next to a real control they are kept, and spans still map back.
        let t = "one\ttwo\u{000B}three\nfour";
        let f = Folded::new(t, false).unwrap();
        assert_eq!(f.text, "one\ttwothree\nfour");
        let at = f.text.find("three").unwrap();
        assert_eq!(&t[f.span(at..at + 5)], "three");
        assert_eq!(&t[f.span(3..at + 5)], "\ttwo\u{000B}three");
    }

    #[test]
    fn invisible_characters_vanish_or_become_spaces() {
        let t = "pass\u{200B}word\u{00AD} is\u{2060}x\u{FEFF}";
        let f = Folded::new(t, false).unwrap();
        assert_eq!(f.text, "password isx");
        let s = Folded::new(t, true).unwrap();
        assert_eq!(s.text, "pass word  is x ");
        assert_eq!(fold_for_detection(t), vec![f.text, s.text]);
    }

    #[test]
    fn compatibility_forms_fold_to_ascii() {
        let f = Folded::new("ｐａｓｓｗｏｒｄ：ｈｕｎｔｅｒ２ ｆｉ ①", false).unwrap();
        assert_eq!(f.text, "password:hunter2 fi 1");
        // Ligatures and combining sequences compose.
        let g = Folded::new("e\u{0301}ﬁ", false).unwrap();
        assert_eq!(g.text, "éfi");
    }

    #[test]
    fn spans_map_back_onto_the_original() {
        let t = "né\u{200B} ｓｋ-\u{200B}abc \u{202E}end";
        let f = Folded::new(t, false).unwrap();
        let at = f.text.find("sk-abc").unwrap();
        let span = f.span(at..at + "sk-abc".len());
        assert_eq!(&t[span], "ｓｋ-\u{200B}abc");
        // A span after the last edit is a plain shift.
        let at = f.text.find("end").unwrap();
        assert_eq!(&t[f.span(at..at + 3)], "end");
        // A span before the first edit is the identity.
        assert_eq!(&t[f.span(0..1)], "n");
        // A span that starts right after dropped characters skips them.
        let t = "a\u{200B}\u{200B}bc";
        let f = Folded::new(t, false).unwrap();
        assert_eq!(f.text, "abc");
        assert_eq!(&t[f.span(1..3)], "bc");
        assert_eq!(&t[f.span(0..2)], "a\u{200B}\u{200B}b");
    }

    #[test]
    fn span_ends_inside_an_expansion_cover_it_whole() {
        let t = "x ㎏ y";
        let f = Folded::new(t, false).unwrap();
        assert_eq!(f.text, "x kg y");
        assert_eq!(&t[f.span(2..3)], "㎏");
        assert_eq!(&t[f.span(3..4)], "㎏");
    }

    #[test]
    fn mask_folded_tries_every_copy_and_keeps_text_nothing_masks() {
        let bearer = |s: &str| s.replace("Bearer abc", "Bearer [x]");
        // Dropped: `Bearerabc`; spaced: `Bearer abc`: only the second masks.
        assert_eq!(mask_folded("a Bearer\u{200B}abc", bearer), "a Bearer [x]");
        // The text as it is wins when it has something to mask.
        assert_eq!(mask_folded("Bearer abc \u{200B}", bearer), "Bearer [x] ");
        // Nothing to mask: the dropped copy comes back (the text, when there is nothing to fold).
        assert_eq!(mask_folded("pl\u{200B}ain", bearer), "plain");
        assert_eq!(mask_folded("plain", bearer), "plain");
    }

    #[test]
    fn merge_joins_overlapping_and_touching_spans() {
        assert_eq!(merge_spans(vec![5..8, 0..2, 1..3, 3..4]), vec![0..4, 5..8]);
    }
}
