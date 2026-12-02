use super::{indices, sources, texts};
use crate::painting::frame::grid::{Frame, Position, Source};
use crate::painting::frame::layout::{layout, BufferText, LayoutInput, Span};
use pretty_assertions::assert_eq;
use rstest::rstest;

/// `> ` as the prompt, `: ` as the continuation, no hint, 10 columns.
fn input<'a>(before: &'a str, after: &'a str) -> LayoutInput<'a> {
    LayoutInput {
        prompt_left: "",
        indicator: "> ",
        continuation: ": ",
        before: BufferText::Drawn(before),
        after: BufferText::Drawn(after),
        hint: "",
        status: "",
        footer: "",
        width: 10,
    }
}

/// `before` and `after` as the editor's text, a plain run each, under
/// [`input`]. Not as drawn text, which gets no continuation.
fn laid_out(before: &str, after: &str) -> Frame {
    laid_out_runs(&[plain(before)], &[plain(after)])
}

#[test]
fn the_status_line_takes_the_rows_below_the_block_and_the_footer_the_next() {
    let frame = layout(&LayoutInput {
        hint: "h",
        status: "error\nhelp",
        footer: "foot",
        before: BufferText::Spans(&[plain("a\nb")]),
        ..input("", "")
    });
    assert_eq!(
        frame.region_map(),
        [
            " 0 |> a|",
            "   |IIB|",
            "   |   B|",
            " 1 |: bh|",
            "   |CCBH|",
            "   |   $|",
            " 2 |error|",
            "   |SSSSS|",
            " 3 |help|",
            "   |SSSS|",
            " 4 |foot|",
            "   |FFFF|",
        ]
        .join("\n")
    );
    assert_eq!(frame.block_rows(), 2);
    assert_eq!(frame.status_rows(), 2..4);
    assert_eq!(frame.footer_rows(), 4..5);
    // Neither moves the cursor.
    assert_eq!(frame.cursor, Position { row: 1, col: 3 });
}

#[rstest]
#[case::neither("", "", 1..1, 1..1)]
#[case::a_status_line_alone("s", "", 1..2, 2..2)]
#[case::a_footer_alone("", "f", 1..1, 1..2)]
#[case::a_status_line_that_wraps("0123456789ab", "f", 1..3, 3..4)]
#[case::a_status_line_that_fills_the_width("0123456789", "f", 1..2, 2..3)]
#[case::a_footer_that_wraps("s", "0123456789ab", 1..2, 2..4)]
fn the_rows_of_the_status_line_and_the_footer_are_the_rows_they_wrap_onto(
    #[case] status: &str,
    #[case] footer: &str,
    #[case] status_rows: std::ops::Range<u16>,
    #[case] footer_rows: std::ops::Range<u16>,
) {
    let frame = layout(&LayoutInput {
        status,
        footer,
        ..input("a", "")
    });
    assert_eq!(frame.block_rows(), 1);
    assert_eq!(frame.status_rows(), status_rows);
    assert_eq!(frame.footer_rows(), footer_rows);
    assert_eq!(frame.height(), frame.footer_rows().end);
}

/// The block ends on the cursor's row when nothing is drawn below it: a
/// line that fills the width leaves the cursor on a row of its own, and the
/// status line goes below that.
#[test]
fn the_status_line_starts_below_the_cursors_row() {
    let frame = layout(&LayoutInput {
        status: "s",
        ..input("abcdefgh", "")
    });
    assert_eq!(texts(&frame), ["> abcdefgh", "", "s"]);
    assert_eq!(frame.cursor, Position { row: 1, col: 0 });
    assert_eq!(frame.status_rows(), 2..3);
}

/// An empty last line is a row of the buffer wherever the cursor is.
#[test]
fn the_status_line_starts_below_an_empty_last_line() {
    let frame = layout(&LayoutInput {
        continuation: "",
        status: "s",
        ..input("a", "\nb\n")
    });
    assert_eq!(texts(&frame), ["> a", "b", "", "s"]);
    assert_eq!(frame.block_rows(), 3);
}

#[test]
fn the_cursor_sits_between_before_and_after() {
    let frame = laid_out("ab", "cd");
    assert_eq!(texts(&frame), ["> abcd"]);
    assert_eq!(frame.cursor, Position { row: 0, col: 4 });
    assert_eq!(
        indices(&frame.rows[0]),
        [None, None, Some(0), Some(1), Some(2), Some(3), None]
    );
    assert_eq!(frame.prompt_rows, 1);
}

#[test]
fn a_prompt_over_several_rows_puts_the_buffer_after_its_last() {
    let frame = layout(&LayoutInput {
        prompt_left: "~/dir\n",
        ..input("x", "")
    });
    assert_eq!(texts(&frame), ["~/dir", "> x"]);
    assert_eq!(frame.prompt_rows, 2);
    assert_eq!(frame.cursor, Position { row: 1, col: 3 });
}

#[test]
fn a_newline_that_ends_the_prompt_adds_no_prompt_row() {
    // The row it opens is the buffer's, where the right prompt goes.
    let frame = layout(&LayoutInput {
        prompt_left: "info\n",
        indicator: "",
        ..input("x", "")
    });
    assert_eq!(texts(&frame), ["info", "x"]);
    assert_eq!(frame.prompt_rows, 1);
    assert_eq!(frame.cursor, Position { row: 1, col: 1 });
}

#[test]
fn a_prompt_that_fills_its_row_takes_only_that_row() {
    // The wrap the prompt owes belongs to the buffer's first grapheme.
    let frame = layout(&LayoutInput {
        indicator: "> ab",
        width: 4,
        ..input("x", "")
    });
    assert_eq!(texts(&frame), ["> ab", "x"]);
    assert_eq!(frame.prompt_rows, 1);
    assert_eq!(frame.cursor, Position { row: 1, col: 1 });
}

#[rstest]
#[case::lf("a\nb", "")]
#[case::crlf("a\r\nb", "")]
#[case::after_the_cursor("a", "\nb")]
fn the_continuation_follows_each_newline_and_takes_no_index(
    #[case] before: &str,
    #[case] after: &str,
) {
    let frame = laid_out(before, after);
    assert_eq!(texts(&frame), ["> a", ": b"]);
    // The newline is index 1, thus `b` is 2 and not 4. The end of the
    // buffer follows it, with no index.
    assert_eq!(indices(&frame.rows[1]), [None, None, Some(2), None]);
}

/// Text that arrives drawn is finished, as a history search match is: the
/// layout adds no continuation after its newlines.
#[test]
fn drawn_text_gets_no_continuation() {
    let frame = layout(&input("a\nb", "c\nd"));
    assert_eq!(texts(&frame), ["> a", "bc", "d"]);
    assert_eq!(indices(&frame.rows[1]), [Some(2), Some(3), Some(4)]);
    assert_eq!(frame.cursor, Position { row: 1, col: 1 });
}

#[test]
fn a_cursor_on_an_empty_line_sits_after_the_continuation() {
    let frame = laid_out("a\n", "");
    assert_eq!(texts(&frame), ["> a", ": "]);
    assert_eq!(frame.cursor, Position { row: 1, col: 2 });
}

#[test]
fn the_index_runs_on_from_before_into_after_across_lines() {
    let frame = laid_out("a\nb", "c\nd");
    assert_eq!(texts(&frame), ["> a", ": bc", ": d"]);
    // Each row but the last ends in its newline's cell.
    assert_eq!(indices(&frame.rows[0]), [None, None, Some(0), Some(1)]);
    assert_eq!(
        indices(&frame.rows[1]),
        [None, None, Some(2), Some(3), Some(4)]
    );
    assert_eq!(indices(&frame.rows[2]), [None, None, Some(5), None]);
}

#[test]
fn the_hint_follows_the_buffer_and_takes_no_index() {
    let frame = layout(&LayoutInput {
        hint: "cd",
        ..input("ab", "")
    });
    assert_eq!(texts(&frame), ["> abcd"]);
    assert_eq!(
        indices(&frame.rows[0]),
        [None, None, Some(0), Some(1), None, None, None]
    );
    // The hint does not move the cursor.
    assert_eq!(frame.cursor, Position { row: 0, col: 4 });
}

/// What a click on a cell means comes from its source alone, so each part
/// of the paint has to tag its own cells and no other's.
#[test]
fn every_part_tags_its_cells_with_where_they_come_from() {
    let frame = layout(&LayoutInput {
        prompt_left: "~ ",
        hint: "h",
        before: BufferText::Spans(&[plain("a\nb")]),
        ..input("", "")
    });
    assert_eq!(
        frame.region_map(),
        [
            " 0 |~ > a|",
            "   |PPIIB|",
            "   |     B|",
            " 1 |: bh|",
            "   |CCBH|",
            "   |   $|",
        ]
        .join("\n")
    );
}

/// The editor's text in one plain run.
fn plain(text: &str) -> Span {
    Span {
        text: text.into(),
        ..Span::default()
    }
}

/// `text` as a selected run: styled, and showing its newlines.
fn selected(text: &str) -> Span {
    Span {
        prefix: "\x1b[7m".into(),
        text: text.into(),
        suffix: "\x1b[0m".into(),
        newline_shows: true,
    }
}

/// `before` and `after` as runs of the editor's text, under [`input`].
fn laid_out_runs(before: &[Span], after: &[Span]) -> Frame {
    layout(&LayoutInput {
        before: BufferText::Spans(before),
        after: BufferText::Spans(after),
        ..input("", "")
    })
}

/// An empty line holds only the continuation, which is no place in the
/// buffer. The newline that ends it is, and its cell is there to be found.
#[test]
fn an_empty_line_holds_the_cell_of_the_newline_that_ends_it() {
    use Source::{Buffer, BufferEnd, Continuation};
    let frame = laid_out_runs(&[plain("a\n\nb")], &[]);
    assert_eq!(texts(&frame), ["> a", ": ", ": b"]);
    assert_eq!(
        sources(&frame.rows[1]),
        [Continuation, Continuation, Buffer(2)]
    );
    assert_eq!(
        sources(&frame.rows[2]),
        [Continuation, Continuation, Buffer(3), BufferEnd]
    );
}

/// The blank a selected newline shows on is the newline's cell: it takes
/// the newline's index and the newline no second one, so the line after
/// counts on from it.
#[test]
fn the_blank_of_a_selected_newline_is_the_newlines_one_cell() {
    let frame = laid_out_runs(&[plain("ab"), selected("\n"), plain("c")], &[]);
    assert_eq!(texts(&frame), ["> ab\x1b[7m \x1b[0m", ": c"]);
    assert_eq!(
        indices(&frame.rows[0]),
        [None, None, Some(0), Some(1), None, Some(2), None]
    );
    assert_eq!(frame.rows[0].cells[5].width, 1);
    assert_eq!(indices(&frame.rows[1]), [None, None, Some(3), None]);
}

/// A space the buffer holds before a selected newline is a grapheme of its
/// own, and never taken for the newline's blank.
#[test]
fn a_trailing_space_of_the_buffer_keeps_its_own_index() {
    let frame = laid_out_runs(&[selected("a \nb")], &[]);
    assert_eq!(texts(&frame), ["> \x1b[7ma  \x1b[0m", ": \x1b[7mb\x1b[0m"]);
    assert_eq!(
        indices(&frame.rows[0]),
        [None, None, None, Some(0), Some(1), Some(2), None]
    );
    assert_eq!(
        indices(&frame.rows[1]),
        [None, None, None, Some(3), None, None]
    );
}

/// The style is closed before the line break and opened again after the
/// continuation, so it never colors the continuation.
#[test]
fn a_styled_run_over_two_lines_is_styled_line_by_line() {
    let run = Span {
        newline_shows: false,
        ..selected("a\nb")
    };
    let frame = laid_out_runs(&[run], &[]);
    assert_eq!(texts(&frame), ["> \x1b[7ma\x1b[0m", ": \x1b[7mb\x1b[0m"]);
}

/// The indices are the editor's whatever the text is drawn as: the caret
/// form of a control character is one grapheme, as is a CRLF.
#[test]
fn runs_count_the_graphemes_the_editor_holds() {
    let frame = laid_out_runs(&[plain("a\x01b\r\n")], &[plain("c")]);
    assert_eq!(texts(&frame), ["> a^Ab", ": c"]);
    assert_eq!(
        indices(&frame.rows[0]),
        [None, None, Some(0), Some(1), Some(1), Some(2), Some(3)]
    );
    assert_eq!(indices(&frame.rows[1]), [None, None, Some(4), None]);
    assert_eq!(frame.cursor, Position { row: 1, col: 2 });
}

/// The buffer indices of the frame's cells in the order drawn, without the
/// cells that are no buffer text.
fn buffer_indices(frame: &Frame) -> Vec<usize> {
    frame
        .rows
        .iter()
        .flat_map(indices)
        .flatten()
        .collect::<Vec<_>>()
}

/// A highlighter may end one style inside a grapheme and start the next
/// there, and the cursor may sit inside one. The parts are drawn apart and
/// are still the one grapheme the editor counts, so `b` after them keeps
/// its place. A flag is two code points, a family three joined by two more.
#[rstest]
#[case::a_crlf(&["a\r", "\nb"], &[], &[0, 1, 1, 1, 2])]
#[case::a_flag(&["a🇩", "🇪b"], &[], &[0, 1, 1, 2])]
#[case::a_flag_at_the_cursor(&["a🇩"], &["🇪b"], &[0, 1, 1, 2])]
#[case::a_joined_emoji(&["👨\u{200d}", "👩b"], &[], &[0, 0, 1])]
#[case::a_joined_emoji_before_its_joiner(&["👨", "\u{200d}👩b"], &[], &[0, 0, 0, 1])]
#[case::a_joined_emoji_in_three_runs(&["👨\u{200d}", "👩", "\u{200d}👧b"], &[], &[0, 0, 0, 0, 1])]
// Alone, the second run would pair `🇪🇫` and leave `🇷` over.
#[case::two_flags_cut_inside_the_first(&["🇩", "🇪🇫🇷b"], &[], &[0, 0, 1, 2])]
fn a_grapheme_split_between_two_runs_takes_one_index(
    #[case] before: &[&str],
    #[case] after: &[&str],
    #[case] expected: &[usize],
) {
    use unicode_segmentation::UnicodeSegmentation;
    let runs = |texts: &[&str]| texts.iter().copied().map(plain).collect::<Vec<_>>();

    let frame = laid_out_runs(&runs(before), &runs(after));

    assert_eq!(buffer_indices(&frame), expected);
    let buffer = [before.concat(), after.concat()].concat();
    assert_eq!(
        expected.last().map(|last| last + 1),
        Some(buffer.graphemes(true).count()),
        "the last index is the editor's last grapheme"
    );
}

#[test]
fn an_empty_buffer_still_has_its_end_after_the_prompt() {
    let frame = laid_out("", "");
    assert_eq!(
        sources(&frame.rows[0]),
        [Source::Indicator, Source::Indicator, Source::BufferEnd]
    );
}

#[test]
fn an_escape_is_tagged_as_one_whichever_part_it_is_in() {
    let frame = layout(&LayoutInput {
        indicator: "\x1b[1m>\x1b[0m",
        hint: "\x1b[2mh",
        ..input("\x1b[31ma", "")
    });
    assert_eq!(
        frame.region_map(),
        [
            " 0 |>ah|", //
            "   |IBH|", "   |^^$|", "   | ^^|",
        ]
        .join("\n")
    );
}

#[test]
fn a_zero_width_screen_lays_out_one_column() {
    let frame = layout(&LayoutInput {
        indicator: "",
        width: 0,
        ..input("ab", "")
    });
    assert_eq!(texts(&frame), ["a", "b", ""]);
    assert_eq!(frame.cursor, Position { row: 2, col: 0 });
}
