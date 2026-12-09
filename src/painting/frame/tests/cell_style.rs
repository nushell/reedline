//! The style each cell of a laid out frame holds, read off
//! [`Frame::style_map`]: where a style a part of the paint leaves open
//! reaches into the next part, and where it does not.
//!
//! One style runs through the block in the order the streaming painter
//! prints its parts: left prompt, indicator, buffer with its
//! continuations, hint, status line, footer. Nothing but the text ends a
//! style, so what the painter hands over decides: it ends the indicator,
//! the continuation, the status line and the footer with a reset while
//! coloring is on, and a highlighted run ends itself. The right prompt is
//! laid out apart and has a style of its own.

use crate::painting::frame::grid::{Frame, Source};
use crate::painting::frame::layout::{layout, BufferText, LayoutInput, Marks, Span};
use crate::painting::frame::region_map_of;
use pretty_assertions::assert_eq;

/// The parts as the painter hands them over with coloring on, each in a
/// color: the left prompt with its color before it, the indicator and the
/// continuation with theirs and a reset after. 20 columns.
fn colored<'a>(before: BufferText<'a>, after: BufferText<'a>) -> LayoutInput<'a> {
    LayoutInput {
        prompt_left: "\x1b[92m~ ",
        indicator: "\x1b[96m> \x1b[0m",
        continuation: "\x1b[94m: \x1b[0m",
        before,
        after,
        hint: "",
        status: "",
        footer: "",
        prompt_right: "",
        right_prompt_on_last_line: false,
        marks: None,
        menu: None,
        width: 20,
        height: 24,
    }
}

/// [`colored`] with `before` as text that arrives drawn.
fn drawn(before: &str) -> LayoutInput<'_> {
    colored(BufferText::Drawn(before), BufferText::Drawn(""))
}

/// `text` as a run of the editor's text between `prefix` and a reset.
fn run(prefix: &str, text: &str) -> Span {
    Span {
        prefix: prefix.into(),
        text: text.into(),
        suffix: "\x1b[0m".into(),
        newline_shows: false,
    }
}

/// The style map of `frame` against the one `expected` spells out.
#[track_caller]
fn assert_styles(frame: &Frame, expected: &str) {
    assert_eq!(frame.style_map(), region_map_of(expected));
}

/// The indicator adds its color to what the left prompt left on, and its
/// reset ends both before the buffer.
#[test]
fn the_left_prompts_style_reaches_the_indicator_and_ends_before_the_buffer() {
    assert_styles(
        &layout(&drawn("ls")),
        "
         0 |{92}~ {92 96}> {}ls|
        ",
    );
}

/// A row break is no end of a style, in the prompt or in the buffer, and
/// neither is a soft wrap.
#[test]
fn a_style_holds_over_a_row_break_and_a_soft_wrap() {
    let frame = layout(&LayoutInput {
        prompt_left: "\x1b[31mdir\nmore ",
        width: 10,
        ..drawn("\x1b[1mabcd\x1b[0me")
    });
    assert_styles(
        &frame,
        "
         0 |{31}dir|
         1 |{31}more {31 96}> {1}abc|
         2 |{1}d{}e|
        ",
    );
}

/// A highlighted run is styled on each of its lines. The continuation
/// between them is in its own color and nothing else, and the buffer
/// after it not in the continuation's.
#[test]
fn a_run_over_a_newline_is_styled_on_both_lines_and_the_continuation_in_its_own() {
    let before = [run("\x1b[1m", "a\nb"), run("", "c")];
    let frame = layout(&colored(BufferText::Spans(&before), BufferText::Spans(&[])));
    assert_styles(
        &frame,
        "
         0 |{92}~ {92 96}> {1}a|
         1 |{94}: {1}b{}c|
        ",
    );
}

/// The blank a selected newline shows on is in the selection's style, as
/// the line it ends.
#[test]
fn the_blank_of_a_selected_newline_is_in_the_style_of_its_run() {
    let before = [Span {
        newline_shows: true,
        ..run("\x1b[7m", "a\nb")
    }];
    let frame = layout(&colored(BufferText::Spans(&before), BufferText::Spans(&[])));
    assert_styles(
        &frame,
        "
         0 |{92}~ {92 96}> {7}a |
         1 |{94}: {7}b|
        ",
    );
}

/// A prefix of several sequences is each of them, and a run without one
/// is plain.
#[test]
fn a_run_takes_every_sequence_of_its_prefix() {
    let before = [run("\x1b[1m\x1b[38;5;208m", "a"), run("", "b")];
    let frame = layout(&colored(BufferText::Spans(&before), BufferText::Spans(&[])));
    assert_styles(
        &frame,
        "
         0 |{92}~ {92 96}> {1 38;5;208}a{}b|
        ",
    );
}

/// Nothing ends a style between the buffer and the hint, as nothing does
/// in what the streaming painter prints.
#[test]
fn the_hint_starts_in_what_the_buffer_left_on() {
    let ended = layout(&LayoutInput {
        hint: "\x1b[2m -l\x1b[0m",
        ..drawn("\x1b[31mls\x1b[0m")
    });
    assert_styles(
        &ended,
        "
         0 |{92}~ {92 96}> {31}ls{2} -l|
        ",
    );

    let left_open = layout(&LayoutInput {
        hint: "\x1b[2m -l\x1b[0m",
        ..drawn("\x1b[31mls")
    });
    assert_styles(
        &left_open,
        "
         0 |{92}~ {92 96}> {31}ls{31 2} -l|
        ",
    );
}

/// The status line and the footer are rows of their own, each from a
/// source of its own, so each starts plain: a style the hint leaves on is
/// not the status line's, and one the status line leaves on is not the
/// footer's.
#[test]
fn the_status_line_and_the_footer_each_start_plain() {
    let frame = layout(&LayoutInput {
        hint: "\x1b[31m -l",
        status: "\x1b[1merror\nhelp",
        footer: "footer",
        ..drawn("ls")
    });
    assert_styles(
        &frame,
        "
         0 |{92}~ {92 96}> {}ls{31} -l|
         1 |{1}error|
         2 |{1}help|
         3 |footer|
        ",
    );
}

/// The right prompt is laid out apart from the row it is on: nothing the
/// left prompt leaves on is on it, and nothing it leaves on reaches the
/// text of its row or the rows below.
#[test]
fn the_right_prompt_has_a_style_of_its_own() {
    let frame = layout(&LayoutInput {
        prompt_left: "\x1b[1mdir\nmore ",
        indicator: "> ",
        prompt_right: "\x1b[35;44mR",
        ..drawn("ls")
    });
    assert_styles(
        &frame,
        "
         0 |{1}dir{}                {35;44}R|
         1 |{1}more > ls|
        ",
    );
}

#[test]
fn a_hyperlink_is_part_of_the_style_of_its_cells() {
    let frame = layout(&LayoutInput {
        prompt_left: "",
        indicator: "",
        ..drawn("a\x1b]8;;http://x\x1b\\b\x1b[4mc\x1b]8;;\x1b\\d\x1b[0m")
    });
    assert_styles(
        &frame,
        "
         0 |a{@http://x}b{4 @http://x}c{4}d|
        ",
    );
}

/// A cell of no width holds the style in effect where it sits, like any
/// other: the cell of a newline, the end of the buffer, a semantic mark,
/// and an escape sequence that is no style, which may act on the style it
/// was written in.
#[test]
fn a_cell_of_no_width_holds_the_style_in_effect() {
    let before = [run("\x1b[1m", "a\n")];
    let frame = layout(&LayoutInput {
        hint: "\x1b[31m\x1b[Kh",
        marks: Some(Marks {
            prompt: "\x1b]A\x07",
            input: "\x1b]B\x07",
            continuation: "\x1b]C\x07",
            right: "\x1b]R\x07",
        }),
        ..colored(BufferText::Spans(&before), BufferText::Spans(&[]))
    });
    let style_of = |row: usize, wanted: fn(&Source, &str) -> bool| {
        frame.rows[row]
            .cells
            .iter()
            .find(|cell| cell.width == 0 && wanted(&cell.source, &cell.grapheme))
            .map(|cell| cell.style.sgr.to_string())
    };

    let prompt_mark = style_of(0, |source, text| {
        *source == Source::Mark && text == "\x1b]A\x07"
    });
    assert_eq!(prompt_mark.as_deref(), Some(""));
    let input_mark = style_of(0, |source, text| {
        *source == Source::Mark && text == "\x1b]B\x07"
    });
    assert_eq!(input_mark.as_deref(), Some(""));
    let newline = style_of(0, |source, _| *source == Source::Buffer(1));
    assert_eq!(newline.as_deref(), Some("\x1b[1m"));
    let end = style_of(1, |source, _| *source == Source::BufferEnd);
    assert_eq!(end.as_deref(), Some(""));
    let erase = style_of(1, |_, text| text == "\x1b[K");
    assert_eq!(erase.as_deref(), Some("\x1b[31m"));
}
