use super::{indices, sources, texts};
use crate::painting::frame::grid::{Frame, Position, Source};
use crate::painting::frame::layout::{layout, BufferText, LayoutInput, Marks, Span};
use crate::painting::frame::region_map_of;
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
        prompt_right: "",
        right_prompt_on_last_line: false,
        right_margin: 0,
        marks: None,
        menu: None,
        width: 10,
        height: 24,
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
        region_map_of(
            "
             0 |> a|
               |IIB|
               |   B|
             1 |: bh|
               |CCBH|
               |   $|
             2 |error|
               |SSSSS|
             3 |help|
               |SSSS|
             4 |foot|
               |FFFF|
            "
        )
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
        region_map_of(
            "
             0 |~ > a|
               |PPIIB|
               |     B|
             1 |: bh|
               |CCBH|
               |   $|
            "
        )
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
    assert_eq!(texts(&frame), ["> ab ", ": c"]);
    assert_eq!(
        indices(&frame.rows[0]),
        [None, None, Some(0), Some(1), Some(2)]
    );
    assert_eq!(frame.rows[0].cells[4].width, 1);
    assert_eq!(indices(&frame.rows[1]), [None, None, Some(3), None]);
}

/// A space the buffer holds before a selected newline is a grapheme of its
/// own, and never taken for the newline's blank.
#[test]
fn a_trailing_space_of_the_buffer_keeps_its_own_index() {
    let frame = laid_out_runs(&[selected("a \nb")], &[]);
    assert_eq!(texts(&frame), ["> a  ", ": b"]);
    assert_eq!(
        indices(&frame.rows[0]),
        [None, None, Some(0), Some(1), Some(2)]
    );
    assert_eq!(indices(&frame.rows[1]), [None, None, Some(3), None]);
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
    assert_eq!(texts(&frame), ["> a", ": b"]);
    assert_eq!(
        frame.style_map(),
        region_map_of(
            "
             0 |> {7}a|
             1 |: {7}b|
            "
        )
    );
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

/// An escape sequence that sets no style is a cell tagged as an escape,
/// in every part. One that sets a style is no cell at all.
#[test]
fn an_escape_that_is_no_style_is_tagged_as_one_whichever_part_it_is_in() {
    let frame = layout(&LayoutInput {
        indicator: "\x1b[1m\x1b]0;i\x07>\x1b[0m",
        hint: "\x1b]0;h\x07\x1b[2mh",
        ..input("\x1b]0;b\x07\x1b[31ma", "")
    });
    assert_eq!(
        frame.region_map(),
        region_map_of(
            "
             0 |>ah|
               |IBH|
               |^^$|
               |  ^|
            "
        )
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

// The right prompt: up against the margin of the prompt's first row, or of
// the row the buffer starts on, while that row has room for it.

/// The frame of `buffer`, the editor's text before the cursor, under `> `
/// on 20 columns with `RIGHT` as the right prompt, once `rest` has changed
/// what the test is about.
fn with_right(buffer: &str, rest: impl Fn(&mut LayoutInput)) -> Frame {
    let run = [plain(buffer)];
    let mut input = LayoutInput {
        continuation: "",
        before: BufferText::Spans(&run),
        prompt_right: "RIGHT",
        width: 20,
        ..input("", "")
    };
    rest(&mut input);
    layout(&input)
}

#[test]
fn the_right_prompt_ends_on_the_margin_of_the_first_row() {
    let frame = with_right("ls", |_| {});
    assert_eq!(
        frame.region_map(),
        region_map_of(
            "
             0 |> ls           RIGHT|
               |IIBB...........RRRRR|
               |    $|
            "
        )
    );
    assert_eq!(frame.cursor, Position { row: 0, col: 4 });
}

/// The columns of the margin stay free, and the buffer hides the right
/// prompt that many columns earlier.
#[rstest]
#[case::no_margin(0, "0123456789abc", Some(15))]
#[case::a_free_column(1, "0123456789ab", Some(14))]
#[case::a_free_column_and_no_room(1, "0123456789abc", None)]
#[case::room_for_nothing_else(15, "", None)]
#[case::wider_than_the_screen(30, "", None)]
fn the_right_prompt_keeps_its_margin_free(
    #[case] margin: u16,
    #[case] buffer: &str,
    #[case] column: Option<u16>,
) {
    let frame = with_right(buffer, |input| input.right_margin = margin);
    assert_eq!(frame.right_prompt().map(|right| right.at.col), column);
}

/// Under a prompt of several rows it is on the first unless the prompt
/// asks for the last, which is the row the buffer starts on.
#[rstest]
#[case::on_the_first_row(
    false,
    "
     0 |~/dir          RIGHT|
       |PPPPP..........RRRRR|
     1 |> ls|
       |IIBB|
       |    $|
    "
)]
#[case::on_the_last_row(
    true,
    "
     0 |~/dir|
       |PPPPP|
     1 |> ls           RIGHT|
       |IIBB...........RRRRR|
       |    $|
    "
)]
fn the_prompt_says_which_of_its_rows_the_right_prompt_is_on(
    #[case] on_last_line: bool,
    #[case] expected: &str,
) {
    let frame = with_right("ls", |input| {
        input.prompt_left = "~/dir\n";
        input.right_prompt_on_last_line = on_last_line;
    });
    assert_eq!(frame.region_map(), region_map_of(expected));
}

/// A newline that ends the prompt opens the row the buffer starts on, and
/// that is the last row also without an indicator on it.
#[test]
fn the_last_row_of_a_prompt_ending_in_a_newline_is_the_buffers() {
    let frame = with_right("ls", |input| {
        input.prompt_left = "~/dir\n";
        input.indicator = "";
        input.right_prompt_on_last_line = true;
    });
    assert_eq!(
        frame.region_map(),
        region_map_of(
            "
             0 |~/dir|
               |PPPPP|
             1 |ls             RIGHT|
               |BB.............RRRRR|
               |  $|
            "
        )
    );
}

/// The row may reach the column the right prompt starts on, with nothing
/// between the two. One column more and the right prompt is gone, and
/// back when the row is shorter again. The hint counts as the buffer does.
#[rstest]
#[case::the_buffer_touches_it("0123456789abc", "", true)]
#[case::the_buffer_reaches_into_it("0123456789abcd", "", false)]
#[case::the_hint_touches_it("0123456789", "abc", true)]
#[case::the_hint_reaches_into_it("0123456789", "abcd", false)]
#[case::a_line_that_wraps("0123456789abcdefghijklmn", "", false)]
#[case::a_line_that_fills_the_width("0123456789abcdefgh", "", false)]
fn the_right_prompt_is_drawn_while_its_row_ends_before_it(
    #[case] buffer: &str,
    #[case] hint: &'static str,
    #[case] shown: bool,
) {
    let frame = with_right(buffer, |input| input.hint = hint);
    assert_eq!(frame.right_prompt().is_some(), shown);
    if shown {
        assert_eq!(texts(&frame), [format!("> {buffer}{hint}")]);
        assert_eq!(frame.rows[0].width(), 15);
    }
}

/// A wide grapheme that does not fit the last column wraps and leaves that
/// column free. The line still goes on below, so a right prompt of one
/// column has no room there: it would read as the next of the buffer.
#[test]
fn a_column_left_free_by_a_wrap_is_no_room_for_the_right_prompt() {
    let frame = with_right("0123456789abcdefgあ", |input| input.prompt_right = "R");
    assert_eq!(texts(&frame), ["> 0123456789abcdefg", "あ"]);
    assert_eq!(frame.rows[0].width(), 19);
    assert_eq!(frame.right_prompt(), None);
}

/// Only its own row decides. The lines of the buffer below it may be as
/// long as they like, and a first line that is short keeps it.
#[test]
fn a_long_line_below_its_row_does_not_hide_the_right_prompt() {
    let frame = with_right("ab\n0123456789abcdefg", |_| {});
    assert_eq!(
        frame.region_map(),
        region_map_of(
            "
             0 |> ab           RIGHT|
               |IIBB...........RRRRR|
               |    B|
             1 |0123456789abcdefg|
               |BBBBBBBBBBBBBBBBB|
               |                 $|
            "
        )
    );
}

/// A style takes no column and no cell, a wide grapheme two columns, and
/// a tab is the blanks to the next stop, counted from the right prompt's
/// own first column since where it starts depends on how wide it is. The
/// text kept for the exit path is the cells in their style.
#[test]
fn the_right_prompt_is_as_wide_as_its_cells() {
    let frame = with_right("ls", |input| input.prompt_right = "\x1b[31mあ\tb\x1b[0m");
    assert_eq!(
        frame.region_map(),
        region_map_of(
            "
             0 |> ls       あ      b|
               |IIBB.......RRRRRRRRR|
               |    $|
            "
        )
    );
    let right = frame.right_prompt().expect("a right prompt");
    assert_eq!(right.at, Position { row: 0, col: 11 });
    assert_eq!(right.width, 9);
    assert_eq!(right.text, "\x1b[31mあ      b\x1b[0m");
}

/// A screen narrower than the right prompt has no column for it to start
/// on, whatever is on the row. One that draws nothing is left out too.
#[rstest]
#[case::a_screen_too_narrow("RIGHT", 2)]
#[case::a_screen_one_column_short("RIGHT", 4)]
#[case::escapes_only("\x1b[31m\x1b[0m", 20)]
#[case::none("", 20)]
fn a_right_prompt_without_room_or_width_is_not_drawn(
    #[case] right: &'static str,
    #[case] width: u16,
) {
    let frame = with_right("", |input| {
        input.indicator = "";
        input.prompt_right = right;
        input.width = width;
    });
    assert_eq!(frame.right_prompt(), None);
    assert_eq!(frame.region_map(), " 0 ||\n   ||\n   |$|");
}

/// With nothing else on the row it may take the whole of it.
#[test]
fn a_right_prompt_as_wide_as_the_screen_fits_an_empty_row() {
    let frame = with_right("", |input| {
        input.indicator = "";
        input.width = 5;
    });
    assert_eq!(
        frame.region_map(),
        region_map_of(
            "
             0 |RIGHT|
               |RRRRR|
               |$|
            "
        )
    );
}

/// The right prompt is one row: of a text of several lines the first.
#[test]
fn only_the_first_line_of_a_right_prompt_is_drawn() {
    let frame = with_right("ls", |input| input.prompt_right = "one\ntwo");
    assert_eq!(texts(&frame), ["> ls"]);
    assert_eq!(
        frame.right_prompt().map(|right| (right.at.col, right.text)),
        Some((17, "one".into()))
    );
}

/// A click on the right prompt finds it, and one on the gap before it is
/// past the end of the row's text, as on a row without a right prompt.
#[test]
fn the_gap_before_the_right_prompt_is_past_the_end_of_the_row() {
    use crate::painting::frame::grid::Hit;
    let frame = with_right("ls", |_| {});
    let hit = |col| frame.hit(Position { row: 0, col });
    assert_eq!(hit(3), Some(Hit::On(Source::Buffer(1))));
    assert_eq!(hit(4), Some(Hit::After(Source::BufferEnd)));
    assert_eq!(hit(14), Some(Hit::After(Source::BufferEnd)));
    assert_eq!(hit(15), Some(Hit::On(Source::RightPrompt)));
    assert_eq!(hit(19), Some(Hit::On(Source::RightPrompt)));
    assert_eq!(hit(20), Some(Hit::After(Source::BufferEnd)));
}

// The semantic marks: cells of no width, each where its marker is sent.

/// Short stand-ins for the four markers, so a row's text shows which is
/// where.
const MARKS: Marks<'static> = Marks {
    prompt: "\x1b]A\x07",
    input: "\x1b]B\x07",
    continuation: "\x1b]S\x07",
    right: "\x1b]R\x07",
};

/// The frame of `buffer` before the cursor under `~ ` as the prompt, `> `
/// as the indicator, `: ` as the continuation and `R` as the right prompt
/// on 12 columns, with [`MARKS`], once `rest` has changed what the test is
/// about.
fn with_marks(buffer: &str, rest: impl Fn(&mut LayoutInput)) -> Frame {
    let run = [plain(buffer)];
    let mut input = LayoutInput {
        prompt_left: "~ ",
        before: BufferText::Spans(&run),
        prompt_right: "R",
        marks: Some(MARKS),
        width: 12,
        ..input("", "")
    };
    rest(&mut input);
    layout(&input)
}

/// One mark before the prompt, one where the input starts, one before the
/// right prompt, and around each continuation the pair that says a prompt
/// starts again and the input goes on.
#[test]
fn every_mark_is_a_cell_of_no_width_where_it_applies() {
    let frame = with_marks("a\nb", |_| {});
    assert_eq!(
        frame.region_map(),
        region_map_of(
            "
             0 |~ > a      R|
               |PPIIB......R|
               |M   MB     M|
             1 |: b|
               |CCB|
               |M M$|
            "
        )
    );
    assert_eq!(
        texts(&frame),
        ["\x1b]A\x07~ > \x1b]B\x07a", "\x1b]S\x07: \x1b]B\x07b"]
    );
    assert_eq!(
        frame.right_prompt().map(|right| right.text),
        Some("R".into())
    );
}

/// The marks take no column: with them every cell is on the column it has
/// without, the cursor too, and the right prompt is hidden by the same
/// row.
#[rstest]
#[case::a_short_line("ab")]
#[case::two_lines("ab\ncd")]
#[case::a_line_up_to_the_right_prompt("0123456")]
#[case::a_line_into_the_right_prompt("01234567")]
#[case::a_line_that_wraps("0123456789ab")]
fn marks_move_no_cell_and_no_cursor(#[case] buffer: &str) {
    let marked = with_marks(buffer, |_| {});
    let bare = with_marks(buffer, |input| input.marks = None);

    let without_mark_lines = |frame: &Frame| {
        frame
            .region_map()
            .lines()
            .filter(|line| !line.contains('M'))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        without_mark_lines(&marked)[..2],
        without_mark_lines(&bare)[..2]
    );
    assert_eq!(marked.cursor, bare.cursor);
    assert_eq!(marked.height(), bare.height());
    assert_eq!(
        marked.right_prompt().map(|right| right.at),
        bare.right_prompt().map(|right| right.at)
    );
    for row in 0..marked.height() {
        for col in 0..14 {
            let at = Position { row, col };
            assert_eq!(marked.hit(at), bare.hit(at), "{at:?}");
        }
    }
}

/// The mark that the input starts follows the whole prompt, on the row the
/// buffer starts on, and the right prompt is written before it whichever
/// row it is on.
#[rstest]
#[case::the_right_prompt_on_the_first_row(
    false,
    "
     0 |~/dir      R|
       |PPPPP......R|
       |M          M|
     1 |> a|
       |IIB|
       |  M$|
    "
)]
#[case::the_right_prompt_on_the_last_row(
    true,
    "
     0 |~/dir|
       |PPPPP|
       |M|
     1 |> a        R|
       |IIB........R|
       |  M$       M|
    "
)]
fn the_input_mark_follows_a_prompt_of_several_rows(
    #[case] on_last_line: bool,
    #[case] expected: &str,
) {
    let frame = with_marks("a", |input| {
        input.prompt_left = "~/dir\n";
        input.right_prompt_on_last_line = on_last_line;
    });
    assert_eq!(frame.region_map(), region_map_of(expected));
    let row = usize::from(on_last_line);
    assert_eq!(
        frame.rows[row].asides.first().map(|aside| aside.after),
        Some(frame.rows[row].cells.len() - if on_last_line { 3 } else { 0 })
    );
}

/// Text that arrives drawn gets no continuation and no mark for one. The
/// marks of the prompt are there all the same.
#[test]
fn drawn_text_gets_no_continuation_mark() {
    let frame = with_marks("", |input| {
        input.before = BufferText::Drawn("a\nb");
        input.prompt_right = "";
    });
    assert_eq!(texts(&frame), ["\x1b]A\x07~ > \x1b]B\x07a", "b"]);
}

/// A hidden right prompt leaves no mark of its own behind.
#[test]
fn a_right_prompt_without_room_brings_no_mark() {
    let frame = with_marks("0123456789", |_| {});
    assert_eq!(frame.right_prompt(), None);
    assert!(!texts(&frame).concat().contains(MARKS.right));
}

/// What the terminal was last told when a row starts, for a paint that
/// starts below the first row: the input mark from the prompt's last row
/// on, the mark of the prompt before.
#[test]
fn the_mark_above_a_row_is_the_last_one_of_the_rows_before_it() {
    let frame = with_marks("a\nb\nc", |input| input.prompt_left = "~/dir\n");
    assert_eq!(texts(&frame).len(), 4);
    assert_eq!(frame.mark_above(0), None);
    assert_eq!(frame.mark_above(1), Some(MARKS.prompt));
    assert_eq!(frame.mark_above(2), Some(MARKS.input));
    assert_eq!(frame.mark_above(3), Some(MARKS.input));
    let bare = with_marks("a\nb", |input| input.marks = None);
    assert_eq!(bare.mark_above(1), None);
}

/// A click past the end of a row finds the row's last cell of text, never
/// a mark: on an empty buffer that is its end, after the input mark.
#[test]
fn a_mark_is_never_what_a_click_past_the_row_finds() {
    use crate::painting::frame::grid::Hit;
    let frame = with_marks("", |input| input.prompt_right = "");
    assert_eq!(texts(&frame), ["\x1b]A\x07~ > \x1b]B\x07"]);
    assert_eq!(
        frame.hit(Position { row: 0, col: 9 }),
        Some(Hit::After(Source::BufferEnd))
    );
    assert_eq!(
        frame.hit(Position { row: 0, col: 0 }),
        Some(Hit::On(Source::Prompt))
    );
}
