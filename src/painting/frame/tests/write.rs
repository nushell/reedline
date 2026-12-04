//! The writer's output run through a terminal emulator: these assert on
//! what reaches the screen, not on the bytes. The room the writer needs is
//! plain arithmetic, tested as such at the end.

use crate::painting::frame::grid::Frame;
use crate::painting::frame::layout::{layout, BufferText, LayoutInput, Span};
use crate::painting::frame::write::{make_room, write_frame, Room};
use crate::painting::test_screen::TestScreen;
use pretty_assertions::assert_eq;
use rstest::rstest;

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
    write_frame(frame, top..frame.height(), anchor, width, height, &mut out).unwrap();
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
        write_frame(&frame, 0..frame.height(), 0, 20, 3, &mut out).unwrap();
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
    write_frame(&frame, 0..frame.height(), 0, 20, 3, &mut out).unwrap();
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
    write_frame(frame, 0..frame.height(), 0, width, 3, &mut out).unwrap();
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
        "\x1b[1;1H\x1b[J\x1b[1;1H> ab\x1b[1;5H"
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
            "\x1b[1;1H\x1b[J",
            "\x1b[1;1H",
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
            "\x1b[1;1H\x1b[J",
            "\x1b[1;1H> \x1b[41mab\x1b[0m",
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
            "\x1b[1;1H\x1b[J",
            "\x1b[1;1Habcd",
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
    write_frame(&before, 0..before.height(), 0, 20, 4, &mut out).unwrap();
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
    write_frame(&lines("ab\ncd", "", 4), 0..2, 1, 4, 4, &mut out).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "\x1b[2;1H\x1b[J\x1b[2;1Hab\x1b[3;1Hcd\x1b[3;3H"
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
            "\x1b[1;1H\x1b[J",
            "\x1b[1;1Habc",
            "\x1b[2;1Hあd",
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
            "\x1b[1;1H\x1b[J",
            "\x1b[1;1Habcd\x1b[?25h",
            "\x1b[2;1Hef",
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
    write_frame(&frame, 1..3, 0, 4, 2, &mut out).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "\x1b[1;1H\x1b[J\x1b[1;1Hefghi\x1b[2;2Hj\x1b[2;3H"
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
            "\x1b[1;1H\x1b[J",
            "\x1b[1;1H\x1b[1m~ ",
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
