//! The writer's output run through a terminal emulator: these assert on
//! what reaches the screen, not on the bytes. The room the writer needs is
//! plain arithmetic, tested as such at the end.

use crate::painting::frame::grid::Frame;
use crate::painting::frame::layout::{layout, BufferText, LayoutInput, Marks, Span};
use crate::painting::frame::write::{
    make_room, rows_above_cursor_after_reflow, write_frame, OnScreen, Place, Room,
};
use crate::painting::test_screen::TestScreen;
use pretty_assertions::assert_eq;
use rstest::rstest;

/// Written from the top row of the screen, by screen rows.
const ON_TOP: Place = on_row(0);

/// Written from screen row `anchor`, by screen rows.
const fn on_row(anchor: u16) -> Place {
    Place {
        anchor,
        cursor: None,
    }
}

/// A frame of `> ` and the buffer, the cursor between `before` and
/// `after`, no continuation.
fn frame(before: &str, after: &str, width: u16) -> Frame {
    layout(&prompt_input(before, after, width))
}

/// Buffer lines only, no prompt: row `i` of the frame reads line `i`.
fn lines(before: &str, after: &str, width: u16) -> Frame {
    layout(&LayoutInput {
        indicator: "",
        ..prompt_input(before, after, width)
    })
}

fn prompt_input<'a>(before: &'a str, after: &'a str, width: u16) -> LayoutInput<'a> {
    LayoutInput {
        prompt_left: "",
        indicator: "> ",
        continuation: "",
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
        width,
        height: 24,
    }
}

/// A `width` by `height` screen holding `before`, then `frame` written
/// over it.
fn screen(
    before: &[u8],
    frame: &Frame,
    top: u16,
    anchor: u16,
    width: u16,
    height: u16,
) -> TestScreen {
    let mut screen = TestScreen::new(width, height);
    screen.feed(before);
    let mut out = Vec::new();
    write_frame(
        frame,
        top..frame.height(),
        on_row(anchor),
        None,
        width,
        height,
        &mut out,
    )
    .unwrap();
    screen.feed(&out);
    screen
}

#[test]
fn rows_go_down_from_the_anchor_and_leave_the_rows_above() {
    let screen = screen(b"out", &frame("ab", "", 10), 0, 1, 10, 4);
    assert_eq!(screen.rows(), ["out", "> ab", "", ""]);
    assert_eq!(screen.cursor(), (4, 1));
}

#[test]
fn a_row_replaces_all_that_was_on_it() {
    let screen = screen(b"\r\nxxxxxxxxxx", &frame("ab", "", 10), 0, 1, 10, 3);
    assert_eq!(screen.row(1), "> ab");
}

#[test]
fn the_rows_below_the_frame_are_cleared() {
    let screen = screen(
        b"out\r\nold\r\nold\r\nold",
        &frame("ab", "", 10),
        0,
        1,
        10,
        4,
    );
    assert_eq!(screen.rows(), ["out", "> ab", "", ""]);
}

#[test]
fn a_row_that_fills_the_width_keeps_its_last_cell() {
    // Clearing to the end of the line from a pending wrap erases the cell
    // the cursor is still on.
    let frame = frame("ab", "", 4);
    assert_eq!(frame.height(), 2);
    let screen = screen(b"", &frame, 0, 0, 4, 3);
    assert_eq!(screen.rows(), ["> ab", "", ""]);
    assert_eq!(screen.cursor(), (0, 1));
}

#[test]
fn the_cursor_goes_to_its_row_and_column_of_the_frame() {
    let screen = screen(b"out", &lines("a\nbc", "d", 10), 0, 1, 10, 4);
    assert_eq!(screen.rows(), ["out", "a", "bcd", ""]);
    assert_eq!(screen.cursor(), (2, 2));
}

#[test]
fn a_frame_taller_than_the_screen_shows_from_top() {
    let frame = lines("1\n2\n3\n4\n5", "", 10);
    let top = frame.viewport(3).start;
    assert_eq!(top, 2);
    let screen = screen(b"", &frame, top, 0, 10, 3);
    assert_eq!(screen.rows(), ["3", "4", "5"]);
    // Frame row 4 is screen row 2: counted from `top`, not from row 0.
    assert_eq!(screen.cursor(), (1, 2));
}

#[test]
fn rows_past_the_bottom_of_the_screen_are_not_written() {
    // A `MoveTo` past the last row lands on the last row, so writing them
    // would draw each over the one before.
    let frame = lines("", "1\n2\n3\n4\n5", 10);
    let mut screen = screen(b"", &frame, frame.viewport(3).start, 0, 10, 3);
    assert_eq!(screen.rows(), ["1", "2", "3"]);
    assert_eq!(screen.cursor(), (0, 0));
    assert_eq!(screen.scrolled(), 0);
}

#[test]
fn an_escape_is_sent_and_takes_no_column() {
    let screen = screen(b"", &frame("\x1b[31mab\x1b[0m", "c", 10), 0, 0, 10, 2);
    assert_eq!(screen.row(0), "> abc");
    assert_eq!(screen.cursor(), (4, 0));
}

/// [`frame`] on 20 columns with `RIGHT` as the right prompt.
fn frame_with_right(before: &str, after: &str) -> Frame {
    layout(&LayoutInput {
        prompt_right: "RIGHT",
        ..prompt_input(before, after, 20)
    })
}

/// The right prompt is drawn on its own columns, the gap before it is
/// emptied of what the paint before left there, and the cursor is put
/// where the frame has it, not where the right prompt ended.
#[rstest]
#[case::with_a_gap("ls", "", "> ls           RIGHT", (4, 0))]
#[case::with_the_cursor_inside_the_buffer("l", "s", "> ls           RIGHT", (3, 0))]
#[case::touching_the_buffer("0123456789abc", "", "> 0123456789abcRIGHT", (15, 0))]
fn the_right_prompt_is_drawn_up_against_the_margin(
    #[case] before: &str,
    #[case] after: &str,
    #[case] row: &str,
    #[case] cursor: (u16, u16),
) {
    let frame = frame_with_right(before, after);
    let screen = screen(b"xxxxxxxxxxxxxxxxxxxx\r\nxxx", &frame, 0, 0, 20, 3);
    assert_eq!(screen.rows(), [row, "", ""]);
    assert_eq!(screen.cursor(), cursor);
}

/// A row without the right prompt, drawn over one that had it, leaves
/// nothing of it.
#[test]
fn a_row_that_lost_its_right_prompt_is_cleared_to_its_end() {
    let mut out = Vec::new();
    for before in ["ls", "0123456789abcd"] {
        let frame = frame_with_right(before, "");
        write_frame(&frame, 0..frame.height(), ON_TOP, None, 20, 3, &mut out).unwrap();
    }
    let mut screen = TestScreen::new(20, 3);
    screen.feed(&out);
    assert_eq!(screen.row(0), "> 0123456789abcd");
}

/// The right prompt is part of the prompt, so it is written after the
/// prompt's cells and before the buffer's, wherever it is on the row. The
/// screen cannot tell: what goes between the two, a mark that the input
/// starts, has to find the cursor back at the buffer's first column.
#[test]
fn the_right_prompt_is_written_between_the_prompt_and_the_buffer() {
    let frame = frame_with_right("ls", "");
    let mut out = Vec::new();
    write_frame(&frame, 0..frame.height(), ON_TOP, None, 20, 3, &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();

    let place = |text: &str| out.find(text).unwrap_or_else(|| panic!("no {text:?}"));
    assert!(place("> ") < place("RIGHT"), "{out:?}");
    // Back to column 2 of the row, 1-based in the sequence, then the buffer.
    assert!(out.contains("RIGHT\x1b[1;3Hls"), "{out:?}");
}

// Styles: what the writer sends for the styles the cells hold, to the
// byte, and what a screen makes of it.

/// What the writer sends for all of `frame` from the top row of a screen
/// `width` columns wide and 3 rows tall.
fn written(frame: &Frame, width: u16) -> String {
    let mut out = Vec::new();
    write_frame(frame, 0..frame.height(), ON_TOP, None, width, 3, &mut out).unwrap();
    String::from_utf8(out).unwrap()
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

/// A frame without a style is the clear, the moves and the text.
#[test]
fn a_plain_row_is_written_without_any_style() {
    assert_eq!(
        written(&frame("ab", "", 10), 10),
        "\x1b[1;1H\x1b[K\x1b[1;2H\x1b[J\x1b[1;1H> ab\x1b[1;5H"
    );
}

/// Each cell is written after what takes the terminal to its style: a
/// reset when a style ends, then the new one. A wide grapheme, the two
/// cells of a caret form and the blank of a tab are cells like any other,
/// and the cells that draw nothing, the end of the buffer here, send
/// nothing.
#[test]
fn a_row_is_written_in_the_styles_of_its_cells() {
    let before = [
        run("\x1b[1m", "a"),
        run("\x1b[31m", "あ\x01"),
        run("", "\tb"),
    ];
    let frame = layout(&LayoutInput {
        indicator: "\x1b[96m> \x1b[0m",
        before: BufferText::Spans(&before),
        after: BufferText::Spans(&[]),
        ..prompt_input("", "", 20)
    });
    assert_eq!(
        written(&frame, 20),
        concat!(
            "\x1b[1;1H\x1b[K\x1b[1;2H\x1b[J\x1b[1;1H",
            "\x1b[96m> ",
            "\x1b[0m\x1b[1ma",
            "\x1b[0m\x1b[31mあ^A",
            "\x1b[0m b",
            "\x1b[1;10H"
        )
    );
}

/// A style still on at the end of a row is ended there, and turned on
/// again for the row below. The row below is one the text wrapped
/// onto, so its first cell follows with no move, see "Rows the text
/// wrapped onto" below, and the style holds across the move after it.
#[test]
fn a_style_is_ended_on_every_row_and_started_again_on_the_next() {
    let frame = frame("\x1b[41mabcd", "", 4);
    assert_eq!(
        written(&frame, 4),
        concat!(
            "\x1b[1;1H\x1b[K\x1b[1;2H\x1b[J\x1b[1;1H",
            "> \x1b[41mab\x1b[0m",
            "\x1b[41mc\x1b[2;2Hd\x1b[0m",
            "\x1b[2;3H"
        )
    );
}

// Rows the text wrapped onto. A terminal takes two rows for one line only
// when it wrapped between them itself, so the writer leaves that wrap to
// it. No row reads differently for it: these ask the screen which rows it
// wrapped off, and the bytes for the moves.

/// The rows of `frame` the terminal wrapped off, written from the top of
/// a screen `width` columns wide and as tall as the frame.
fn wrapped(frame: &Frame, width: u16) -> Vec<bool> {
    screen(b"", frame, 0, 0, width, frame.height()).wrapped_rows()
}

#[test]
fn the_terminal_wraps_onto_a_row_the_text_wrapped_onto() {
    let frame = lines("abcdefghij", "", 4);
    let screen = screen(b"", &frame, 0, 0, 4, 3);
    assert_eq!(screen.rows(), ["abcd", "efgh", "ij"]);
    assert_eq!(screen.wrapped_rows(), [true, true, false]);
    assert_eq!(screen.cursor(), (2, 2));
}

/// One cell goes through the wrap, and the rest of the row is written
/// from a move to the column after it. A terminal that counts a grapheme
/// of the row above narrower or wider than the frame does has that one
/// cell in the wrong place, and the row is where the frame has it.
#[test]
fn a_row_the_text_wrapped_onto_is_written_from_a_move_after_its_first_cell() {
    assert_eq!(
        written(&lines("abcdefg", "", 4), 4),
        concat!(
            "\x1b[1;1H\x1b[K\x1b[1;2H\x1b[J\x1b[1;1H",
            "abcd",
            "e\x1b[2;2Hfg",
            "\x1b[2;4H"
        )
    );
}

#[test]
fn a_line_break_is_not_a_wrap_even_after_a_row_that_fills_the_width() {
    let frame = lines("abcd\nef", "", 4);
    assert_eq!(frame.height(), 2);
    assert_eq!(wrapped(&frame, 4), [false, false]);
}

/// A wrap the screen holds from the paint before is gone where the row is
/// the end of its line now: the rows the terminal takes for one line are
/// those of the frame, whatever was drawn there before. Writing over the
/// cells of a row does not end a wrap off it, so the screen is cleared
/// first.
#[rstest]
#[case::a_break_where_the_line_wrapped(lines("abcdefg", "", 4), lines("abcd\nefg", "", 4))]
#[case::a_line_that_fills_the_width_now(lines("abcde", "", 4), lines("abcd", "", 4))]
#[case::a_right_prompt_on_a_row_that_wrapped(
    frame("0123456789abcdefghijk", "", 20),
    frame_with_right("ls", "")
)]
fn a_wrap_of_the_paint_before_does_not_outlast_it(#[case] before: Frame, #[case] after: Frame) {
    let mut out = Vec::new();
    write_frame(&before, 0..before.height(), ON_TOP, None, 20, 4, &mut out).unwrap();
    let over = screen(&out, &after, 0, 0, 20, 4);
    let alone = screen(b"", &after, 0, 0, 20, 4);
    assert_eq!(over.wrapped_rows(), alone.wrapped_rows());
    assert_eq!(over.rows(), alone.rows());
}

/// The clear comes before the first row, from the first column of the
/// row the frame starts on. tmux keeps a wrap with the row it leaves and
/// drops it only when that row is erased from its first column: a clear
/// behind the text of a shorter row leaves the row joined to the one
/// below, for a copy and when a resize reflows the screen. The screen
/// these tests draw on forgets a wrap on any erase, so it is the bytes
/// that are checked here.
#[test]
fn the_screen_is_cleared_from_the_first_column_before_any_row_is_written() {
    let mut out = Vec::new();
    write_frame(
        &lines("ab\ncd", "", 4),
        0..2,
        on_row(1),
        None,
        4,
        4,
        &mut out,
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "\x1b[2;1H\x1b[Jab\r\ncd\x1b[3;3H"
    );
}

/// A wide grapheme that does not fit on the last column leaves it free.
/// A terminal wraps such a grapheme off the row, but not every one takes
/// the two rows for one line then, so the row below starts from a move.
#[test]
fn a_row_a_wide_grapheme_did_not_fit_on_is_a_line_of_its_own() {
    let frame = lines("abcあd", "", 4);
    assert_eq!(
        written(&frame, 4),
        concat!(
            "\x1b[1;1H\x1b[K\x1b[1;2H\x1b[J\x1b[1;1H",
            "abc\r\n",
            "あd",
            "\x1b[2;4H"
        )
    );
}

/// Each row of a line that fills several is wrapped off, whatever the
/// rows hold besides: the prompt before the line, a style that changes
/// at the margin.
#[rstest]
#[case::after_a_prompt(frame("abcde", "", 4), [true, false])]
#[case::a_style_changing_at_the_margin(lines("ab\x1b[31mcd\x1b[0mef", "", 4), [true, false])]
#[case::the_cursor_on_the_first_row(lines("ab", "cdef", 4), [true, false])]
fn the_terminal_wraps_whatever_else_the_rows_hold(
    #[case] frame: Frame,
    #[case] expected: [bool; 2],
) {
    assert_eq!(wrapped(&frame, 4), expected);
}

/// An escape kept as a cell after the last grapheme of a full row is sent
/// while the wrap is pending, and may end it. The row below then starts
/// from a move, as a line of its own.
#[test]
fn a_row_ending_in_an_escape_that_is_no_style_is_not_wrapped_off() {
    let frame = lines("abcd\x1b[?25hef", "", 4);
    assert_eq!(
        written(&frame, 4),
        concat!(
            "\x1b[1;1H\x1b[K\x1b[1;2H\x1b[J\x1b[1;1H",
            "abcd\x1b[?25h\r\n",
            "ef",
            "\x1b[2;3H"
        )
    );
}

/// The first row shown has no row written before it to wrap off, also
/// when the frame's text wrapped onto it.
#[test]
fn the_first_row_shown_starts_from_a_move() {
    let frame = lines("abcdefghij", "", 4);
    let mut out = Vec::new();
    write_frame(&frame, 1..3, ON_TOP, None, 4, 2, &mut out).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "\x1b[1;1H\x1b[K\x1b[1;2H\x1b[J\x1b[1;1Hefghi\x1b[2;2Hj\x1b[2;3H"
    );
}

/// The right prompt is written from moves, and its row is never one the
/// text wrapped off: a row that wraps hides it.
#[test]
fn a_row_with_the_right_prompt_starts_the_row_below_from_a_move() {
    let frame = layout(&LayoutInput {
        prompt_left: "~/dir\n",
        prompt_right: "RIGHT",
        ..prompt_input("ab", "", 20)
    });
    assert_eq!(wrapped(&frame, 20), [false, false]);
}

/// The right prompt is written from a move to its column, in its own
/// style, and ends plain. The rest of the row is back in the style of its
/// own cells after the move back, and plain at its end.
#[test]
fn an_aside_is_written_in_its_own_style_between_two_parts_of_a_styled_row() {
    let frame = layout(&LayoutInput {
        prompt_left: "\x1b[1m~ ",
        indicator: "",
        prompt_right: "\x1b[35mR\x1b[0m",
        ..prompt_input("ls", "", 10)
    });
    assert_eq!(
        written(&frame, 10),
        concat!(
            "\x1b[1;1H\x1b[K\x1b[1;2H\x1b[J\x1b[1;1H",
            "\x1b[1m~ ",
            "\x1b[1;10H\x1b[0m\x1b[35mR\x1b[0m",
            "\x1b[1;3H\x1b[1mls\x1b[0m",
            "\x1b[1;5H"
        )
    );
}

/// A reset followed by the same style again changes nothing between the
/// two cells, so nothing is sent between them.
#[test]
fn cells_of_one_style_are_written_without_a_change_between_them() {
    let out = written(&frame("\x1b[32ma\x1b[0m\x1b[32mb", "", 10), 10);
    assert!(out.contains("> \x1b[32mab\x1b[0m\x1b[1;5H"), "{out:?}");
}

#[test]
fn a_hyperlink_is_started_before_its_first_cell_and_ended_after_its_last() {
    let out = written(&frame("\x1b]8;;http://x\x07a\x1b]8;;\x07b", "", 10), 10);
    assert!(
        out.contains("> \x1b]8;;http://x\x07a\x1b]8;;\x1b\\b\x1b[1;5H"),
        "{out:?}"
    );
}

/// A sequence that is no style stays a cell and is sent where it was
/// written, in the style in effect there.
#[test]
fn an_escape_that_is_no_style_is_sent_in_place_in_the_style_around_it() {
    let out = written(&frame("\x1b[31ma\x1b]1337;x\x07b\x1b[0m", "", 10), 10);
    assert!(
        out.contains("> \x1b[31ma\x1b]1337;x\x07b\x1b[0m\x1b[1;5H"),
        "{out:?}"
    );
}

/// The styled rows a `width` by 3 screen full of `x` shows once the rows
/// of `frame` from `top` on are written over it.
fn styled_screen(frame: &Frame, top: u16, width: u16) -> Vec<String> {
    let filled = "x".repeat(usize::from(width) * 3);
    screen(filled.as_bytes(), frame, top, 0, width, 3).styled_rows()
}

/// The rest of a row is cleared in no style, and so are the rows below
/// the frame, whatever the last cell left on.
#[test]
fn a_background_left_on_is_not_carried_into_what_is_cleared() {
    let frame = frame("\x1b[41mab", "", 10);
    assert_eq!(styled_screen(&frame, 0, 10), ["> {on red}ab", "", ""]);
}

/// A row is drawn from its own cells: the style of the rows shown does
/// not depend on a row above them having been written.
#[test]
fn a_style_turned_on_above_the_first_row_shown_is_on_the_rows_shown() {
    let frame = lines("\x1b[31m1\n2\n3\n4\x1b[0m\n5", "", 10);
    assert_eq!(styled_screen(&frame, 2, 10), ["{red}3", "{red}4", "5"]);
}

/// A right prompt beside styled text, on the first of two prompt rows:
/// it is not in the left prompt's style, and the row below still is.
#[test]
fn an_aside_and_the_styled_text_beside_it_keep_their_own_styles() {
    let frame = layout(&LayoutInput {
        prompt_left: "\x1b[1mdir\nmore ",
        indicator: "> \x1b[0m",
        prompt_right: "\x1b[35mR\x1b[0m",
        ..prompt_input("ls", "", 12)
    });
    assert_eq!(
        styled_screen(&frame, 0, 12),
        ["{bold}dir{}        {purple}R", "{bold}more > {}ls", ""]
    );
}

// Writing over the frame the screen shows: only what differs.

/// What the screen shows after a paint that drew all of `frame` from its
/// first row, and left the terminal with `pen` as the last mark.
fn on_screen<'a>(frame: &'a Frame, resume: &'a [&'a str], pen: Option<&'a str>) -> OnScreen<'a> {
    OnScreen {
        frame,
        top: 0,
        rows: frame.height(),
        resume,
        pen,
    }
}

/// Written from the top row of the screen, with the terminal's cursor
/// where a paint of all of `frame` left it.
fn from_cursor_of(frame: &Frame) -> Place {
    Place {
        anchor: 0,
        cursor: Some(frame.cursor),
    }
}

/// What is sent for `after` on a screen of 6 rows that shows `before`.
fn written_over(before: &Frame, after: &Frame, width: u16) -> String {
    let mut out = Vec::new();
    write_frame(
        after,
        0..after.height(),
        from_cursor_of(before),
        Some(&on_screen(before, &[], None)),
        width,
        6,
        &mut out,
    )
    .unwrap();
    String::from_utf8(out).unwrap()
}

/// A screen of 6 rows that was painted `before` and then `after` over it,
/// and one that was painted `after` alone.
fn over_and_alone(before: &Frame, after: &Frame, width: u16) -> [TestScreen; 2] {
    let alone = screen(b"", after, 0, 0, width, 6);
    let mut over = screen(b"", before, 0, 0, width, 6);
    over.feed(written_over(before, after, width).as_bytes());
    [over, alone]
}

/// Whatever the screen shows and whatever is to follow it, writing what
/// differs leaves the screen a paint of all rows leaves: the text, the
/// cursor, and which rows the terminal takes for one line.
#[rstest]
#[case::nothing_changed(("ab\ncd", ""), ("ab\ncd", ""))]
#[case::typed_at_the_end(("ab\ncd", ""), ("ab\ncde", ""))]
#[case::typed_in_the_first_line(("ab", "\ncd\nef"), ("abx", "\ncd\nef"))]
#[case::a_line_shorter(("abcd\nef", ""), ("ab", "\nef"))]
#[case::a_line_more(("ab", ""), ("ab\ncd", ""))]
#[case::lines_fewer(("ab\ncd\nef", ""), ("ab", ""))]
#[case::a_line_starts_to_wrap(("abcd", ""), ("abcde", ""))]
#[case::a_wrapped_line_grows(("abcdefg", ""), ("abcdefgh", ""))]
#[case::a_wrapped_line_grows_a_row(("abcdefgh", ""), ("abcdefghi", ""))]
#[case::a_wrapped_line_loses_a_row(("abcdefghi", ""), ("abcdefgh", ""))]
#[case::a_wrapped_line_stops_wrapping(("abcdef", ""), ("abc", ""))]
#[case::a_wrapped_line_shrinks_to_the_width(("abcde", ""), ("abcd", ""))]
#[case::a_wrapped_line_changes_on_its_first_row(("a", "bcdefg"), ("ax", "bcdefg"))]
#[case::a_wrapped_line_changes_one_cell_of_its_first_row(("abc", "defgh"), ("abX", "defgh"))]
#[case::a_wrapped_line_changes_its_last_cell_before_a_wrap(("abcd", "efgh"), ("abcX", "efgh"))]
#[case::a_wrapped_line_changes_on_a_row_in_its_middle(("abcdef", "ghijk"), ("abcdeX", "ghijk"))]
#[case::a_wrapped_line_changes_the_first_cell_of_a_row(("abcde", "fgh"), ("abcdX", "fgh"))]
#[case::a_grapheme_less_in_a_wrapped_line(("abcdefghij", ""), ("abcdefghi", ""))]
#[case::a_break_where_the_line_wrapped(("abcdefg", ""), ("abcd\nefg", ""))]
#[case::a_wrap_where_the_line_broke(("abcd\nefg", ""), ("abcdefg", ""))]
#[case::a_wide_grapheme_that_does_not_fit(("abc", ""), ("abcあ", ""))]
#[case::a_wide_grapheme_for_two_narrow_ones(("abcd", ""), ("aあd", ""))]
#[case::the_cursor_moved(("ab\ncd", ""), ("ab", "\ncd"))]
fn writing_what_differs_leaves_the_screen_a_full_paint_leaves(
    #[case] before: (&str, &str),
    #[case] after: (&str, &str),
) {
    let before = lines(before.0, before.1, 4);
    let after = lines(after.0, after.1, 4);

    let [over, alone] = over_and_alone(&before, &after, 4);

    assert_eq!(over.rows(), alone.rows());
    assert_eq!(over.wrapped_rows(), alone.wrapped_rows());
    assert_eq!(over.cursor(), alone.cursor());
}

/// Written over the frame the screen shows, a frame lands on the rows that
/// frame is on, wherever the caller takes them to be. The writer goes from
/// the row its cursor is on, so a prompt the terminal moved without a word,
/// here two rows down from where `written_over` says it starts, is still
/// written over in place.
#[rstest]
#[case::typed_at_the_end(("ab\ncd", ""), ("ab\ncde", ""))]
#[case::typed_in_the_first_line(("ab", "\ncd\nef"), ("abx", "\ncd\nef"))]
#[case::a_line_more(("ab", ""), ("ab\ncd", ""))]
#[case::lines_fewer(("ab\ncd\nef", ""), ("ab", ""))]
#[case::a_wrapped_line_grows_a_row(("abcdefgh", ""), ("abcdefghi", ""))]
#[case::a_wrapped_line_stops_wrapping(("abcdef", ""), ("abc", ""))]
#[case::the_cursor_moved(("ab\ncd", ""), ("ab", "\ncd"))]
fn a_frame_written_over_another_goes_by_the_cursor_and_not_by_the_anchor(
    #[case] before: (&str, &str),
    #[case] after: (&str, &str),
) {
    let before = lines(before.0, before.1, 4);
    let after = lines(after.0, after.1, 4);

    let sent = written_over(&before, &after, 4);
    let mut over = screen(b"", &before, 0, 2, 4, 8);
    over.feed(sent.as_bytes());
    let alone = screen(b"", &after, 0, 2, 4, 8);

    assert!(!sent.contains('H'), "a move to a screen row in {sent:?}");
    assert_eq!(over.rows(), alone.rows());
    assert_eq!(over.wrapped_rows(), alone.wrapped_rows());
    assert_eq!(over.cursor(), alone.cursor());
}

/// The next of a fixed run of numbers that look random, below `below`:
/// a test drawing from it tries many inputs and is the same on every run.
fn drawn(seed: &mut u64, below: usize) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    usize::try_from(*seed % below as u64).unwrap()
}

/// A buffer of up to 14 graphemes with line breaks and wide graphemes
/// among them, cut in two where the cursor is.
fn drawn_buffer(seed: &mut u64) -> (String, String) {
    let graphemes: Vec<&str> = (0..drawn(seed, 15))
        .map(|_| ["a", "b", "c", "d", "\n", "あ"][drawn(seed, 6)])
        .collect();
    let (before, after) = graphemes.split_at(drawn(seed, graphemes.len() + 1));
    (before.concat(), after.concat())
}

/// A few hundred frames, each written over the one before it on the same
/// screen: after every one the screen is what a paint of all its rows
/// leaves on a blank one, with the rows the terminal takes for one line.
/// `with_prompt` puts a prompt, a right prompt and a status line around
/// the buffer, which come and go.
#[rstest]
#[case::lines_only(false, 4)]
#[case::with_a_prompt_a_right_prompt_and_a_status_line(true, 12)]
fn frames_written_one_over_the_other_leave_what_a_full_paint_leaves(
    #[case] with_prompt: bool,
    #[case] width: u16,
) {
    let mut seed = 0x2545_f491_4f6c_dd1d;
    let mut next = || loop {
        let (before, after) = drawn_buffer(&mut seed);
        let input = LayoutInput {
            indicator: ["", "> "][usize::from(with_prompt)],
            prompt_right: ["", "", "R", "RIGHT"][drawn(&mut seed, 4) * usize::from(with_prompt)],
            status: ["", "", "st", "a status"][drawn(&mut seed, 4) * usize::from(with_prompt)],
            ..prompt_input(&before, &after, width)
        };
        let frame = layout(&input);
        if frame.height() <= 6 {
            return (frame, format!("{before:?} | {after:?}"));
        }
    };

    let (mut shown, mut was) = next();
    let mut over = screen(b"", &shown, 0, 0, width, 6);
    for _ in 0..400 {
        let (frame, is) = next();
        over.feed(written_over(&shown, &frame, width).as_bytes());
        let alone = screen(b"", &frame, 0, 0, width, 6);

        assert_eq!(over.rows(), alone.rows(), "{is} over {was}");
        assert_eq!(over.wrapped_rows(), alone.wrapped_rows(), "{is} over {was}");
        assert_eq!(over.cursor(), alone.cursor(), "{is} over {was}");
        (shown, was) = (frame, is);
    }
}

/// The same with a prompt, a right prompt and a status line around the
/// buffer: `(before the cursor, right prompt, status line)`.
#[rstest]
#[case::nothing_changed(("ls", "RIGHT", ""), ("ls", "RIGHT", ""))]
#[case::typed(("ls", "RIGHT", ""), ("ls -l", "RIGHT", ""))]
#[case::deleted(("ls -l", "RIGHT", ""), ("ls", "RIGHT", ""))]
#[case::another_right_prompt(("ls", "12:00", ""), ("ls", "12:01", ""))]
#[case::a_shorter_right_prompt(("ls", "RIGHT", ""), ("ls", "R", ""))]
#[case::a_longer_right_prompt(("ls", "R", ""), ("ls", "RIGHT", ""))]
#[case::a_right_prompt_more(("ls", "", ""), ("ls", "RIGHT", ""))]
#[case::a_right_prompt_less(("ls", "RIGHT", ""), ("ls", "", ""))]
#[case::a_buffer_that_reaches_the_right_prompt(("ls", "RIGHT", ""), ("ls 0123456789abc", "RIGHT", ""))]
#[case::a_buffer_that_leaves_the_right_prompt(("ls 0123456789abc", "RIGHT", ""), ("ls", "RIGHT", ""))]
#[case::a_second_line(("ls", "RIGHT", ""), ("ls\ncd", "RIGHT", ""))]
#[case::a_status_line_more(("ls", "RIGHT", ""), ("ls", "RIGHT", "status"))]
#[case::another_status_line(("ls", "RIGHT", "one"), ("ls", "RIGHT", "other"))]
#[case::a_status_line_less(("ls", "RIGHT", "status"), ("ls", "RIGHT", ""))]
fn writing_what_differs_of_a_row_with_a_right_prompt_leaves_what_a_full_paint_leaves(
    #[case] before: (&str, &str, &str),
    #[case] after: (&str, &str, &str),
) {
    let frame = |(buffer, prompt_right, status): (&str, &str, &str)| {
        layout(&LayoutInput {
            prompt_right,
            status,
            ..prompt_input(buffer, "", 20)
        })
    };
    let (before, after) = (frame(before), frame(after));

    let [over, alone] = over_and_alone(&before, &after, 20);

    assert_eq!(over.rows(), alone.rows());
    assert_eq!(over.cursor(), alone.cursor());
}

/// The frame the screen shows already, the cursor where it belongs:
/// nothing is sent.
#[test]
fn a_frame_the_screen_shows_sends_nothing() {
    let frame = lines("ab\ncd", "", 10);
    assert_eq!(written_over(&frame, &frame, 10), "");
    let frame = frame_with_right("ls", "");
    assert_eq!(written_over(&frame, &frame, 20), "");
}

/// Of three lines the second got a grapheme more: that grapheme is all
/// that is written. Right of it the screen is blank already, so nothing
/// is cleared, on the row or below the frame.
#[test]
fn a_row_is_written_from_the_first_cell_that_differs() {
    let before = lines("ab\ncd", "\nef", 10);
    let after = lines("ab\ncdx", "\nef", 10);
    assert_eq!(written_over(&before, &after, 10), "x\x1b[4G");
}

/// A row that got shorter is cleared from where it ends now.
#[test]
fn a_row_that_got_shorter_is_cleared_from_its_new_end() {
    let before = lines("ab\ncdef", "", 10);
    let after = lines("ab\ncd", "", 10);
    assert_eq!(written_over(&before, &after, 10), "\x1b[3G\x1b[K\x1b[3G");
}

/// A grapheme typed into the first line moves the buffer index of every
/// cell after it. The lines below are still what the screen shows.
#[test]
fn a_row_whose_cells_only_changed_their_index_is_not_written() {
    let before = lines("ab", "\ncd", 10);
    let after = lines("abx", "\ncd", 10);
    assert_eq!(written_over(&before, &after, 10), "x\x1b[4G");
}

/// With a right prompt on the row, a grapheme typed is all that is
/// written: the prompt and the right prompt are stretches of their own,
/// and the screen shows them. What was deleted is erased together with
/// the gap up to the right prompt, which is one erase either way.
#[test]
fn beside_a_right_prompt_only_what_was_typed_is_written() {
    let (short, long) = (frame_with_right("ls", ""), frame_with_right("ls -", ""));
    assert_eq!(written_over(&short, &long, 20), " -\x1b[7G");
    assert_eq!(written_over(&long, &short, 20), "\x1b[5G\x1b[11X\x1b[5G");
}

/// A right prompt that changed is written, and nothing else of its row.
#[test]
fn a_right_prompt_that_changed_is_written_alone() {
    let frame = |prompt_right| {
        layout(&LayoutInput {
            prompt_right,
            ..prompt_input("ls", "", 20)
        })
    };
    assert_eq!(
        written_over(&frame("12:00"), &frame("12:01"), 20),
        "\x1b[16G12:01\x1b[5G"
    );
}

/// As long as every wrap of a line is as it was, a row of it is written
/// like any other: here the last one, from the grapheme it got.
#[test]
fn a_row_of_a_wrapped_line_is_written_alone_while_the_wraps_stay() {
    let before = lines("ab\ncdefgh", "", 4);
    let after = lines("ab\ncdefghi", "", 4);
    assert_eq!(written_over(&before, &after, 4), "i\x1b[4G");
}

/// A row written up to the margin takes the first cell of the row it
/// wraps onto along, through the wrap. A terminal that keeps the wrap with
/// the last cell of the row lost it when that cell was written, and gets
/// it again. The rest of the row below is on screen.
#[test]
fn a_row_written_up_to_the_margin_takes_the_first_cell_below_through_the_wrap() {
    let before = lines("abc", "defgh", 4);
    let after = lines("abX", "defgh", 4);
    assert_eq!(written_over(&before, &after, 4), "\x1b[3GXde\x1b[1A\x1b[4G");
}

/// A line that wraps onto a row more is erased and written whole, also
/// the rows that did not change: the first of them from a move, the
/// others through the terminal's wrap, as a paint of all rows writes them.
#[test]
fn a_line_one_of_whose_wraps_changed_is_written_whole() {
    let before = lines("ab\ncdefgh", "", 4);
    let after = lines("ab\ncdefghijk", "", 4);
    assert_eq!(
        written_over(&before, &after, 4),
        concat!(
            "\x1b[1A\x1b[1G\x1b[K\x1b[1B\x1b[K\x1b[1B\x1b[K",
            "\x1b[2Acdef",
            "g\x1b[2Ghij",
            "k\x1b[2G",
            "\x1b[2G"
        )
    );
}

/// A row the terminal wrapped off, which is a line of its own now, is
/// erased from its first column before it is written. tmux keeps the wrap
/// with the row and drops it only then: clearing from further right, as
/// behind the text of a shorter row, leaves the row joined to whatever
/// the row below shows next. The screen these tests draw on forgets a wrap
/// on any erase, so it is the bytes that are checked here.
#[test]
fn a_row_that_stops_wrapping_is_erased_from_its_first_column() {
    let before = lines("abcdef", "", 4);
    let after = lines("abc", "", 4);
    assert_eq!(
        written_over(&before, &after, 4),
        concat!(
            "\x1b[1A\x1b[1G\x1b[K",
            "abc",
            "\x1b[1B\x1b[1G\x1b[J",
            "\x1b[1A\x1b[4G"
        )
    );
}

/// Rows the frame before had and this one has not are cleared, and only
/// then: below a paint the screen is blank already.
#[test]
fn the_rows_below_are_cleared_only_when_the_frame_before_had_them() {
    let two = lines("ab\ncd", "", 10);
    let one = lines("ab", "", 10);
    assert_eq!(written_over(&two, &one, 10), "\x1b[1G\x1b[J\x1b[1A\x1b[3G");
    assert_eq!(written_over(&one, &two, 10), "\x1b[1B\x1b[1Gcd\x1b[3G");
}

const MARKS: Marks<'static> = Marks {
    prompt: "<P>",
    input: "<I>",
    continuation: "<C>",
    right: "<R>",
};

/// What is sent for `after` over `before` when the terminal was sent
/// `pen` last and may be sent `resume` again, and the mark sent last
/// after it.
fn written_with_marks(
    before: &Frame,
    after: &Frame,
    resume: &[&str],
    pen: Option<&str>,
) -> (String, Option<String>) {
    let mut out = Vec::new();
    let pen = write_frame(
        after,
        0..after.height(),
        from_cursor_of(before),
        Some(&on_screen(before, resume, pen)),
        20,
        6,
        &mut out,
    )
    .unwrap();
    (String::from_utf8(out).unwrap(), pen)
}

/// A row that is not written does not send its marks. Cells written
/// below it are what the last mark above them says, here input, and the
/// terminal takes them for what it was sent last. Where that is another
/// mark, or not known, it is told first, if the mark may be sent again.
#[test]
fn cells_below_a_mark_that_was_not_sent_are_told_what_they_are() {
    let with_status = |status| {
        layout(&LayoutInput {
            status,
            marks: Some(MARKS),
            ..prompt_input("ab", "", 20)
        })
    };
    let (before, after) = (with_status("one"), with_status("two"));
    let sent = |resume: &[&str], pen| written_with_marks(&before, &after, resume, pen).0;

    assert_eq!(
        sent(&["<I>"], Some("<I>")),
        "\x1b[1B\x1b[1Gtwo\x1b[1A\x1b[5G"
    );
    assert_eq!(
        sent(&["<I>"], Some("<R>")),
        "\x1b[1B\x1b[1G<I>two\x1b[1A\x1b[5G"
    );
    assert_eq!(sent(&["<I>"], None), "\x1b[1B\x1b[1G<I>two\x1b[1A\x1b[5G");
    assert_eq!(sent(&[], Some("<R>")), "\x1b[1B\x1b[1Gtwo\x1b[1A\x1b[5G");
}

/// A mark of a row above that is due is sent ahead of the row it is due
/// on, which is then written from its first column: not from the column
/// the row first differs on.
#[test]
fn a_mark_of_a_row_above_is_sent_ahead_of_the_whole_row() {
    let with_status = |status| {
        layout(&LayoutInput {
            status,
            marks: Some(MARKS),
            ..prompt_input("ab", "", 20)
        })
    };
    let (before, after) = (with_status("say one"), with_status("say two"));
    let sent = |pen| written_with_marks(&before, &after, &["<I>"], pen).0;

    assert_eq!(sent(Some("<I>")), "\x1b[1Btwo\x1b[1A\x1b[5G");
    assert_eq!(sent(Some("<R>")), "\x1b[1B\x1b[1G<I>say two\x1b[1A\x1b[5G");
}

/// A right prompt written alone leaves the terminal taking what follows
/// for more of it. The next grapheme typed is then written from the mark
/// that says the input starts, with the input before it: the mark stays
/// on the column the input starts on, where a terminal may keep it.
#[test]
fn input_typed_after_a_right_prompt_written_alone_is_written_from_its_mark() {
    let frame = |buffer, prompt_right| {
        layout(&LayoutInput {
            prompt_right,
            marks: Some(MARKS),
            ..prompt_input(buffer, "", 20)
        })
    };
    let resume = ["<P>", "<I>"];

    let (sent, pen) = written_with_marks(
        &frame("l", "12:00"),
        &frame("l", "12:01"),
        &resume,
        Some("<I>"),
    );
    assert_eq!(sent, "\x1b[16G<R>12:01\x1b[4G");
    assert_eq!(pen.as_deref(), Some("<R>"));

    let typed = |pen| written_with_marks(&frame("l", "12:01"), &frame("ls", "12:01"), &resume, pen);
    assert_eq!(
        typed(Some("<R>")),
        ("\x1b[3G<I>ls\x1b[5G".to_owned(), Some("<I>".to_owned()))
    );
    assert_eq!(
        typed(Some("<I>")),
        ("s\x1b[5G".to_owned(), Some("<I>".to_owned()))
    );
}

/// How far the screen scrolls so `visible` rows fit from `anchor`, and
/// where the anchor ends up: moved up by exactly the scroll, since the
/// rows above it scroll with it.
#[rstest]
#[case::fits_with_rows_to_spare(2, 1, 5, 0, 2)]
#[case::fits_exactly(3, 2, 5, 0, 3)]
#[case::one_row_short_on_the_last_row(4, 2, 5, 1, 3)]
#[case::a_frame_the_height_of_the_screen(3, 5, 5, 3, 0)]
#[case::already_at_the_top(0, 5, 5, 0, 0)]
// More than the screen holds is cut to the screen: the scroll stops once
// the anchor reaches the top, rather than push blank rows into scrollback.
#[case::more_than_the_screen_holds(2, 7, 5, 2, 0)]
#[case::a_sum_past_u16_still_scrolls(65_534, 34, 65_535, 33, 65_501)]
fn make_room_scrolls_just_enough_and_moves_the_anchor_with_it(
    #[case] anchor: u16,
    #[case] visible: u16,
    #[case] height: u16,
    #[case] scroll: u16,
    #[case] anchor_after: u16,
) {
    assert_eq!(
        make_room(anchor, visible, height),
        Room {
            scroll,
            anchor: anchor_after,
        }
    );
}

/// Where a terminal that lays its lines out again leaves the cursor, in
/// rows below the first one of a frame of `> ` and `buffer`, the cursor at
/// its end.
#[rstest]
// `> abcdefgh` fills the row, and the blank typed after it is on the next.
#[case::the_same_width_moves_nothing("abcdefgh ", 10, 10, 1)]
#[case::a_blank_before_the_cursor_is_part_of_its_line("abcdefgh ", 10, 5, 2)]
#[case::a_wrapped_line_is_one_row_again_where_it_fits("abcdefghijkl", 10, 20, 0)]
#[case::a_wrapped_line_is_cut_again("abcdefghijkl", 10, 5, 2)]
#[case::the_cursor_stays_on_a_last_row_the_line_fills("abcdefghijkl", 10, 7, 1)]
#[case::a_row_above_takes_two_rows("abcdefghijkl\ncd", 20, 10, 2)]
#[case::a_row_above_that_still_fits("ab\ncd", 20, 10, 1)]
#[case::the_second_row_of_the_cursors_line("ab\nabcdefghijkl", 20, 10, 2)]
fn the_reflow_is_counted_by_the_lines_the_terminal_knows(
    #[case] buffer: &str,
    #[case] width: u16,
    #[case] new_width: u16,
    #[case] below: u16,
) {
    let frame = frame(buffer, "", width);
    let rows = frame.height();

    assert_eq!(
        rows_above_cursor_after_reflow(&frame, &(0..rows), rows, frame.cursor(), width, new_width),
        below
    );
}

/// A row that wrapped in the frame before and does not any more is ended by
/// a line break, which is what makes ConPTY forget that it wrapped.
#[test]
fn a_row_that_stops_wrapping_ends_with_a_line_break() {
    let before = lines("abcdef", "", 4);
    let after = lines("ab\nef", "", 4);
    let sent = written_over(&before, &after, 4);
    assert!(sent.contains("ab\r\nef"), "{sent:?}");
}
