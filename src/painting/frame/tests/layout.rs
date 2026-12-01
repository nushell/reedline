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
        width: 10,
    }
}

fn laid_out(before: &str, after: &str) -> Frame {
    layout(&input(before, after))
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
    use Source::{Buffer, BufferEnd, Continuation, Hint, Indicator, Prompt};
    let frame = layout(&LayoutInput {
        prompt_left: "~ ",
        hint: "h",
        ..input("a\nb", "")
    });
    assert_eq!(texts(&frame), ["~ > a", ": bh"]);
    assert_eq!(
        sources(&frame.rows[0]),
        [Prompt, Prompt, Indicator, Indicator, Buffer(0), Buffer(1)]
    );
    assert_eq!(
        sources(&frame.rows[1]),
        [Continuation, Continuation, Buffer(2), BufferEnd, Hint]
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
        sources(&frame.rows[0]),
        [
            Source::Escape,
            Source::Indicator,
            Source::Escape,
            Source::Escape,
            Source::Buffer(0),
            Source::BufferEnd,
            Source::Escape,
            Source::Hint
        ]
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
