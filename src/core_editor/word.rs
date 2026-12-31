//! Character classification for word-boundary detection — the shared substrate
//! for vi, emacs, and helix word motions.
//!
//! Every "word" notion in the editor is built on one classifier: each character
//! is sorted into a [`CharClass`], and a word boundary is a *transition* between
//! classes. The flavors differ only in which transitions count:
//! - **small word** (`w`/`b`/`e`/`ge`): any class change is a boundary.
//! - **big WORD** (`W`/`B`/`E`/`gE`): only whitespace/EOL transitions count, so a run
//!   of `Word` and `Punctuation` together is one WORD.
//!
//! Modes pick a flavor; the resolver (`locate_word`) scans with the matching
//! predicate. Keeping the classifier here — mode-agnostic and tested in isolation
//! — means vi-word, vi-WORD, emacs-word, and helix-word are thin variations over
//! one definition rather than eight ad-hoc functions.

use unicode_segmentation::UnicodeSegmentation;

use crate::core_editor::graphemes::{ensure_grapheme_boundary_prev, next_grapheme_boundary};
use crate::core_editor::line_buffer::is_whitespace_str;
use crate::enums::{Direction, WordEdge, WordKind};

/// Classification of a character for word-boundary detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CharClass {
    /// Alphanumeric or `_` — the characters that make up a "word".
    Word,
    /// Anything else that isn't whitespace or a line ending.
    Punctuation,
    /// Spaces, tabs, etc.
    Whitespace,
    /// Line endings, kept separate from whitespace so a newline always forms a
    /// boundary with adjacent spaces (a word motion never glides across lines).
    /// Both `\n` and the `\r` of a `\r\n` terminator land here, so a word motion
    /// never treats the carriage return as a punctuation "word" and never parks
    /// the cursor or an operator edge on it (matches `line::end_of_line`).
    Eol,
}

/// Sort `ch` into a [`CharClass`].
pub(crate) fn categorize_char(ch: char) -> CharClass {
    match ch {
        '\n' | '\r' => CharClass::Eol,
        ch if ch.is_alphanumeric() || ch == '_' => CharClass::Word,
        ch if ch.is_whitespace() => CharClass::Whitespace,
        _ => CharClass::Punctuation,
    }
}

/// `true` if a *small word* boundary lies between `a` and `b` — any class change.
pub(crate) fn is_word_boundary(a: char, b: char) -> bool {
    categorize_char(a) != categorize_char(b)
}

/// `true` if a *big WORD* boundary lies between `a` and `b` — a class change,
/// except `Word`↔`Punctuation`, which stay fused into one WORD.
pub(crate) fn is_long_word_boundary(a: char, b: char) -> bool {
    match (categorize_char(a), categorize_char(b)) {
        (CharClass::Word, CharClass::Punctuation) | (CharClass::Punctuation, CharClass::Word) => {
            false
        }
        (a, b) => a != b,
    }
}

/// Byte offset of the *bar* word boundary reached from `origin`, scanning
/// `forward` (or backward), using `kind`'s boundary predicate and landing on
/// `edge`. A boundary is a gap between graphemes — a `Start` is a word's first
/// grapheme, an `End` is the gap *after* its last grapheme (forward) or the
/// start of its last grapheme (backward).
///
/// This is the single resolver the 8 ad-hoc `LineBuffer::*_index` functions
/// collapse into. The `(forward, edge)` pairs map to motions:
/// - `(true,  Start)` → `w` / `W`   (next word's first char)
/// - `(true,  End)`   → `M-f` / `E` (word's trailing boundary)
/// - `(false, Start)` → `b` / `B`   (previous word's first char)
/// - `(false, End)`   → `ge` / `gE` (previous word's last char)
///
/// Pure word *structure* — caret geometry (block vs bar) lives one layer up in
/// [`resolve_motion`](super::resolve_motion), which turns a forward word-end
/// into the on-grapheme vi-`e` landing when the mode is block-cellular.
pub(crate) fn locate_word(
    buf: &str,
    origin: usize,
    kind: WordKind,
    edge: WordEdge,
    direction: Direction,
) -> usize {
    let forward = direction == Direction::Forward;

    let is_boundary: fn(char, char) -> bool = match kind {
        WordKind::Word => is_word_boundary,
        WordKind::LongWord => is_long_word_boundary,
        // `Unicode` (emacs) is the one flavor not expressible as a char-class
        // boundary predicate — it uses UAX-29 segmentation, with its own scan.
        WordKind::Unicode => return locate_unicode_word(buf, origin, edge, direction),
    };

    // Is `ch` (with neighbors `before`/`after`, `None` at the buffer edges) the
    // `edge` of a word? A word excludes whitespace/EOL, so its `Start` is a
    // non-whitespace char with a boundary on its left (or the buffer start),
    // and its `End` one with a boundary on its right (or the buffer end).
    let is_target = |before: Option<char>, ch: char, after: Option<char>| -> bool {
        // A word excludes whitespace and line endings — use the module's own
        // classifier rather than a bare `is_whitespace` so `\n` (an `Eol`) is
        // handled by the same definition the boundary checks trust.
        if matches!(categorize_char(ch), CharClass::Whitespace | CharClass::Eol) {
            return false;
        }
        match edge {
            WordEdge::Start => before.is_none_or(|b| is_boundary(b, ch)),
            WordEdge::End => after.is_none_or(|a| is_boundary(ch, a)),
        }
    };

    // Scan outward from the origin without materializing the buffer: each
    // candidate's outer neighbor is read through `peek()`, its inner neighbor
    // carried from the previous step (seeded with the char on the origin's
    // other side).
    if forward {
        // first target strictly after origin
        let mut before = buf[..origin].chars().next_back();
        let mut iter = buf[origin..]
            .char_indices()
            .map(|(i, c)| (origin + i, c))
            .peekable();
        while let Some((byte, ch)) = iter.next() {
            let after = iter.peek().map(|&(_, c)| c);
            if is_target(before, ch, after) {
                // Bar boundary: a `Start` is the first grapheme of the word; an
                // `End` is the gap *after* its last grapheme. (The block-caret
                // `e` rendering is applied by the identity at the top.)
                let boundary = match edge {
                    // `char_indices` yields char boundaries, which can fall
                    // *inside* a grapheme cluster (e.g. a base char followed by a
                    // combining mark of a different `CharClass`). Floor a `Start`
                    // onto its grapheme boundary so operators never cut mid-cluster
                    // and orphan a combining mark. (`End` already snaps forward.)
                    WordEdge::Start => ensure_grapheme_boundary_prev(buf, byte),
                    WordEdge::End => next_grapheme_boundary(buf, byte),
                };
                if boundary > origin {
                    return boundary;
                }
            }
            before = Some(ch);
        }
        // none found: both `w` and the trailing-boundary `e` run to the end.
        buf.len()
    } else {
        // nearest target strictly before origin
        let mut after = buf[origin..].chars().next();
        let mut iter = buf[..origin].char_indices().rev().peekable();
        while let Some((byte, ch)) = iter.next() {
            let before = iter.peek().map(|&(_, c)| c);
            if is_target(before, ch, after) {
                // Floor onto a grapheme boundary — see the forward `Start` note.
                return ensure_grapheme_boundary_prev(buf, byte);
            }
            after = Some(ch);
        }
        0
    }
}

/// `Unicode` (emacs) word location via UAX-29 segmentation: skip whitespace
/// segments from `split_word_bound_indices`, land on the requested *bar*
/// boundary. The block-caret `e` rendering is applied by the identity at the top
/// of [`locate_word`], so this only ever computes exclusive boundaries.
fn locate_unicode_word(buf: &str, origin: usize, edge: WordEdge, direction: Direction) -> usize {
    let forward = direction == Direction::Forward;
    match (forward, edge) {
        // `w` — start of the next word (skip the cursor's own segment + whitespace).
        (true, WordEdge::Start) => buf[origin..]
            .split_word_bound_indices()
            .find(|(i, w)| *i != 0 && !is_whitespace_str(w))
            .map_or(buf.len(), |(i, _)| origin + i),
        // `M-f` — the trailing boundary of the next word (the gap after its last
        // grapheme), strictly past origin so a caret mid-word completes it.
        (true, WordEdge::End) => buf[origin..]
            .split_word_bound_indices()
            .filter(|(_, w)| !is_whitespace_str(w))
            .find_map(|(i, w)| (origin + i + w.len() > origin).then_some(origin + i + w.len()))
            .unwrap_or(buf.len()),
        // `b` — start of the previous word.
        (false, WordEdge::Start) => buf[..origin]
            .split_word_bound_indices()
            .rfind(|(_, w)| !is_whitespace_str(w))
            .map_or(0, |(i, _)| i),
        // `ge` — last grapheme of the previous word. No legacy reference (vi `ge`
        // uses a class flavor); defined here only to keep the resolver total.
        (false, WordEdge::End) => buf[..origin]
            .split_word_bound_indices()
            .rev()
            .find(|(_, w)| !is_whitespace_str(w))
            .and_then(|(i, w)| w.grapheme_indices(true).next_back().map(|(gi, _)| i + gi))
            .unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categorize_each_class() {
        assert_eq!(categorize_char('a'), CharClass::Word);
        assert_eq!(categorize_char('Z'), CharClass::Word);
        assert_eq!(categorize_char('7'), CharClass::Word);
        assert_eq!(categorize_char('_'), CharClass::Word);
        assert_eq!(categorize_char('é'), CharClass::Word); // unicode alphanumeric
        assert_eq!(categorize_char(' '), CharClass::Whitespace);
        assert_eq!(categorize_char('\t'), CharClass::Whitespace);
        assert_eq!(categorize_char('\n'), CharClass::Eol);
        assert_eq!(categorize_char('\r'), CharClass::Eol);
        assert_eq!(categorize_char('.'), CharClass::Punctuation);
        assert_eq!(categorize_char('-'), CharClass::Punctuation);
    }

    #[test]
    fn carriage_return_is_eol_not_a_word() {
        // `\r` and `\n` are line endings, not word chars. "ab\r\ncd" is bytes
        // a=0 b=1 \r=2 \n=3 c=4 d=5. A forward word-end stops at "ab"'s trailing
        // boundary (byte 2, the gap before `\r`) — `\r` is not fused into the
        // word...
        assert_eq!(
            locate_word(
                "ab\r\ncd",
                0,
                WordKind::Word,
                WordEdge::End,
                Direction::Forward
            ),
            2
        );
        // ...and from the line ending it crosses `\r\n` to finish "cd" at the
        // buffer end (byte 6), never parking on `\r` as a word of its own.
        assert_eq!(
            locate_word(
                "ab\r\ncd",
                2,
                WordKind::Word,
                WordEdge::End,
                Direction::Forward
            ),
            6
        );
    }

    #[test]
    fn small_word_boundary_is_any_class_change() {
        assert!(is_word_boundary('a', '.')); // Word → Punctuation
        assert!(is_word_boundary('.', 'a')); // Punctuation → Word
        assert!(is_word_boundary('a', ' ')); // Word → Whitespace
        assert!(is_word_boundary(' ', '\n')); // Whitespace → Eol
        assert!(!is_word_boundary('a', 'b')); // both Word
        assert!(!is_word_boundary('.', ',')); // both Punctuation
    }

    #[test]
    fn big_word_boundary_fuses_word_and_punctuation() {
        // Word↔Punctuation is NOT a big-WORD boundary (e.g. `foo.bar` is one WORD)
        assert!(!is_long_word_boundary('o', '.'));
        assert!(!is_long_word_boundary('.', 'b'));
        // but whitespace/eol transitions still are
        assert!(is_long_word_boundary('a', ' '));
        assert!(is_long_word_boundary('.', ' '));
        assert!(is_long_word_boundary(' ', '\n'));
        assert!(!is_long_word_boundary('a', 'b')); // same class, no boundary
    }

    #[test]
    fn locate_word_backward_end_small_word() {
        let ge = |buf: &str, origin: usize| {
            locate_word(
                buf,
                origin,
                WordKind::Word,
                WordEdge::End,
                Direction::Backward,
            )
        };

        // "foo bar baz": f0 o1 o2 _3 b4 a5 r6 _7 b8 a9 z10
        for (origin, expected) in [
            (10, 6),
            (9, 6),
            (8, 6),
            (7, 6),
            (6, 2),
            (5, 2),
            (4, 2),
            (3, 2),
            (2, 0),
            (1, 0),
            (0, 0),
        ] {
            assert_eq!(ge("foo bar baz", origin), expected, "origin {origin}");
        }

        // Punctuation forms its own words (`a.b.c`, `foo...bar`, `...`).
        for (origin, expected) in [(4, 3), (3, 2), (2, 1), (1, 0), (0, 0)] {
            assert_eq!(ge("a.b.c", origin), expected, "a.b.c @ {origin}");
        }
        for (origin, expected) in [(8, 5), (6, 5), (5, 2), (4, 2), (3, 2), (2, 0), (0, 0)] {
            assert_eq!(ge("foo...bar", origin), expected, "foo...bar @ {origin}");
        }
        assert_eq!(ge("...", 2), 0);
        assert_eq!(ge("...", 1), 0);
        assert_eq!(ge("...", 0), 0);

        // Underscore is part of a word (`foo_bar.baz`).
        assert_eq!(ge("foo_bar.baz", 10), 7);
        assert_eq!(ge("foo_bar.baz", 8), 7);
        assert_eq!(ge("foo_bar.baz", 7), 6);
        assert_eq!(ge("foo_bar.baz", 6), 0);

        // Leading and trailing whitespace, single-char words, empty/blank buffers.
        for (origin, expected) in [
            (14, 11),
            (12, 11),
            (11, 5),
            (9, 5),
            (6, 5),
            (5, 0),
            (3, 0),
            (1, 0),
            (0, 0),
        ] {
            assert_eq!(ge("   foo   bar   ", origin), expected, "spaces @ {origin}");
        }
        assert_eq!(ge("a b c", 4), 2);
        assert_eq!(ge("a b c", 3), 2);
        assert_eq!(ge("a b c", 2), 0);
        assert_eq!(ge("", 0), 0);
        assert_eq!(ge("   ", 2), 0);

        // Multiline LF and CRLF: never parks on `\r` or `\n`.
        assert_eq!(ge("foo\nbar", 6), 2);
        assert_eq!(ge("foo\nbar", 4), 2);
        assert_eq!(ge("ab\r\ncd", 5), 1);
        assert_eq!(ge("ab\r\ncd", 4), 1);
        assert_eq!(ge("ab\r\ncd", 1), 0);

        // Multi-byte UTF-8, combining marks, and ZWJ emoji land on grapheme starts.
        assert_eq!(ge("café bar", 8), 3);
        assert_eq!(ge("café bar", 6), 3);
        assert_eq!(ge("café bar", 3), 0);
        assert_eq!(ge("你好 世界", 10), 3);
        assert_eq!(ge("你好 世界", 7), 3);
        assert_eq!(ge("你好 世界", 3), 0);
        assert_eq!(ge("cafe\u{0301} bar", 9), 3);
        assert_eq!(ge("cafe\u{0301} bar", 7), 3);
        assert_eq!(ge("cafe\u{0301} bar", 3), 0);

        let emoji_buf = "foo 👨‍👩‍👧 bar";
        let emoji_start = "foo ".len();
        let bar_start = "foo 👨‍👩‍👧 ".len();
        assert_eq!(ge(emoji_buf, bar_start), emoji_start);
        assert_eq!(ge(emoji_buf, emoji_start), 2);
    }

    #[test]
    fn locate_word_backward_end_big_word() {
        let g_big_e = |buf: &str, origin: usize| {
            locate_word(
                buf,
                origin,
                WordKind::LongWord,
                WordEdge::End,
                Direction::Backward,
            )
        };

        // "foo.bar baz.qux": foo.bar = 0..7 (r@6), space@7, baz.qux = 8..15 (x@14)
        for (origin, expected) in [(14, 6), (12, 6), (8, 6), (7, 6), (6, 0), (3, 0), (0, 0)] {
            assert_eq!(
                g_big_e("foo.bar baz.qux", origin),
                expected,
                "origin {origin}"
            );
        }

        // Single WORD with punctuation runs all the way to 0.
        for origin in 0..5 {
            assert_eq!(g_big_e("a.b.c", origin), 0, "a.b.c @ {origin}");
        }

        // "foo...bar baz": foo...bar = 0..9 (r@8), space@9, baz = 10..13 (z@12)
        assert_eq!(g_big_e("foo...bar baz", 12), 8);
        assert_eq!(g_big_e("foo...bar baz", 10), 8);
        assert_eq!(g_big_e("foo...bar baz", 9), 8);
        assert_eq!(g_big_e("foo...bar baz", 8), 0);
        assert_eq!(g_big_e("foo...bar baz", 5), 0);

        // Leading/trailing whitespace and CRLF multiline.
        assert_eq!(g_big_e("   foo   bar   ", 14), 11);
        assert_eq!(g_big_e("   foo   bar   ", 9), 5);
        assert_eq!(g_big_e("   foo   bar   ", 5), 0);
        assert_eq!(g_big_e("ab.cd\r\nef.gh", 11), 4);
        assert_eq!(g_big_e("ab.cd\r\nef.gh", 7), 4);
        assert_eq!(g_big_e("ab.cd\r\nef.gh", 4), 0);
    }
}
