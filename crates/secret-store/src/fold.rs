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
//! Pure ASCII text has nothing to fold and is never copied.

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
    /// Fold `text`; `None` when folding changes nothing (all of ASCII, or
    /// non-ASCII text that is already in folded form), so the caller scans the
    /// original. With `invisible_as_space`, an invisible character becomes a
    /// space instead of vanishing, which reads `password\u{200B}is x` as the
    /// words it was meant to be.
    pub(crate) fn new(text: &str, invisible_as_space: bool) -> Option<Self> {
        if text.is_ascii() {
            return None;
        }
        let mut out = String::with_capacity(text.len());
        let mut edits: Vec<Edit> = Vec::new();
        let mut chars = text.char_indices().peekable();
        while let Some((start, first)) = chars.next() {
            let norm_start = out.len();
            let mut end = start + first.len_utf8();
            if is_invisible(first) {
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
    fn merge_joins_overlapping_and_touching_spans() {
        assert_eq!(merge_spans(vec![5..8, 0..2, 1..3, 3..4]), vec![0..4, 5..8]);
    }
}
