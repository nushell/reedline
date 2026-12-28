//! A sub-frame placed into a frame: as a block of rows of its own, or
//! anchored at a column, over what the rows there hold. What shows, what a
//! click finds, and what the writer sends for such rows.
//!
//! The menus that draw themselves as text are all placed as a block, by
//! the layout. Nothing anchors a sub-frame yet: these tests are what holds
//! that half of the mechanism until a menu draws its own cells.

use crate::painting::frame::grid::{Aside, Frame, Hit, Placement, Position, Rectangle, Source};
use crate::painting::frame::layout::{layout, sub_frame, BufferText, LayoutInput};
use crate::painting::frame::region_map_of;
use crate::painting::frame::write::{write_frame, Place};
use crate::painting::test_screen::TestScreen;
use pretty_assertions::assert_eq;
use rstest::rstest;

/// Columns of the screen in these tests.
const WIDTH: u16 = 12;

/// Written from the top row of the screen, by screen rows.
const ON_TOP: Place = Place {
    anchor: 0,
    cursor: None,
};

/// A frame of `before` as the buffer, drawn as it is, with no prompt, on
/// [`WIDTH`] columns.
fn text(before: &str) -> Frame {
    layout(&LayoutInput {
        prompt_left: "",
        indicator: "",
        continuation: "",
        before: BufferText::Drawn(before),
        after: BufferText::Drawn(""),
        hint: "",
        status: "",
        footer: "",
        prompt_right: "",
        right_prompt_on_last_line: false,
        right_margin: 0,
        marks: None,
        menu: None,
        width: WIDTH,
        height: 6,
    })
}

/// `frame` with the sub-frame of `drawn`, `width` columns wide, anchored
/// at column `col` of row `row`, and the rectangle it took.
fn anchored(
    mut frame: Frame,
    drawn: &str,
    width: u16,
    (col, row): (u16, u16),
) -> (Frame, Rectangle) {
    let rows = sub_frame(drawn, Source::Menu, width, u16::MAX);
    let at = Placement::Anchored(Position { row, col });
    let rectangle = frame.place(rows, (width, Source::Menu), at, WIDTH);
    (frame, rectangle)
}

/// What the writer sends to draw all of `frame` from the top row of a
/// screen of [`WIDTH`] columns and four rows.
fn written(frame: &Frame) -> String {
    let mut out = Vec::new();
    write_frame(frame, 0..frame.height(), ON_TOP, None, WIDTH, 4, &mut out)
        .expect("writing to a Vec");
    String::from_utf8(out).expect("the writer sends text")
}

/// The screen after `frame` is drawn over one full of `x`.
fn drawn_over_a_full_screen(frame: &Frame) -> TestScreen {
    let mut screen = TestScreen::new(WIDTH, 4);
    for _ in 0..4 {
        screen.feed("x".repeat(usize::from(WIDTH)).as_bytes());
    }
    screen.feed(written(frame).as_bytes());
    screen
}

/// As a block the sub-frame gets rows of its own, as wide as the screen,
/// and what the frame had from its first row down is gone. Its cells are
/// the cells of those rows.
#[test]
fn a_block_takes_rows_of_its_own_in_place_of_the_rows_below() {
    let mut frame = text("ab\ncd\nef");
    let rows = sub_frame("m1\nm2 m3", Source::Menu, WIDTH, u16::MAX);

    let rectangle = frame.place(rows, (WIDTH, Source::Menu), Placement::Block(1), WIDTH);

    assert_eq!(
        rectangle,
        Rectangle {
            rows: 1..3,
            column: 0,
            width: WIDTH
        }
    );
    assert_eq!(
        frame.region_map(),
        region_map_of(
            "
             0 |ab|
               |BB|
               |  B|
             1 |m1|
               |NN|
             2 |m2 m3|
               |NNNNN|
            "
        )
    );
    assert!(frame.rows.iter().all(|row| row.asides.is_empty()));
}

/// A block below the last row of the frame leaves the rows between empty.
#[test]
fn a_block_below_the_frame_opens_the_rows_up_to_it() {
    let mut frame = text("ab");
    let rows = sub_frame("m1", Source::Menu, WIDTH, u16::MAX);

    let rectangle = frame.place(rows, (WIDTH, Source::Menu), Placement::Block(2), WIDTH);

    assert_eq!(rectangle.rows, 2..3);
    assert_eq!(frame.height(), 3);
    assert_eq!(frame.rows[1].cells, []);
}

/// Anchored on rows that hold nothing else, which it opens: each row of
/// the sub-frame is a run from its column, as wide as the sub-frame, and
/// no cell covers the columns before it.
#[test]
fn anchored_below_the_text_a_sub_frame_is_a_run_on_each_row_it_opens() {
    let (frame, rectangle) = anchored(text("abcdef"), "\x1b[7mm1\x1b[0m\nmenu2", 5, (4, 1));

    assert_eq!(
        rectangle,
        Rectangle {
            rows: 1..3,
            column: 4,
            width: 5
        }
    );
    assert_eq!(
        frame.region_map(),
        region_map_of(
            "
             0 |abcdef|
               |BBBBBB|
               |      $|
             1 |    m1   |
               |....NNNNN|
             2 |    menu2|
               |....NNNNN|
            "
        )
    );
    assert_eq!(
        frame.style_map(),
        region_map_of(
            "
             0 |abcdef|
             1 |    {7}m1{}   |
             2 |    menu2|
            "
        )
    );
    assert_eq!(frame.cursor, Position { row: 0, col: 6 });
    // A click on the gap is past the end of an empty row: nothing.
    assert_eq!(frame.hit(Position { row: 1, col: 2 }), None);
    assert_eq!(
        frame.hit(Position { row: 1, col: 8 }),
        Some(Hit::On(Source::Menu))
    );
}

/// Anchored on a row of styled text: the run shows in place of the cells
/// it is over, in its own styles, and the text before and after it stays
/// what it was, style and all. The row is as wide as its text.
#[test]
fn anchored_over_styled_text_a_run_and_the_text_beside_it_keep_their_styles() {
    let (frame, rectangle) = anchored(text("\x1b[31mabcdefghij"), "\x1b[7mXY\x1b[0m\nZ", 3, (3, 0));

    assert_eq!(rectangle.rows, 0..2);
    assert_eq!(
        frame.region_map(),
        region_map_of(
            "
             0 |abcXY ghij|
               |BBBNNNBBBB|
               |          $|
             1 |   Z  |
               |...NNN|
            "
        )
    );
    assert_eq!(
        frame.style_map(),
        region_map_of(
            "
             0 |{31}abc{7}XY{} {31}ghij|
             1 |   Z  |
            "
        )
    );
    assert_eq!(frame.rows[0].width(), 10);
}

/// What a click finds on such a row: the run where it is, the text on
/// either side of it, and past the end of the row the row's last cell, as
/// on a row without a run.
#[rstest]
#[case::the_text_before_the_run(2, Some(Hit::On(Source::Buffer(2))))]
#[case::the_first_cell_of_the_run(3, Some(Hit::On(Source::Menu)))]
#[case::the_blank_that_fills_the_run(5, Some(Hit::On(Source::Menu)))]
#[case::the_text_after_the_run(6, Some(Hit::On(Source::Buffer(6))))]
#[case::past_the_end_of_the_text(11, Some(Hit::After(Source::BufferEnd)))]
fn a_click_finds_the_run_over_the_text_and_the_text_beside_it(
    #[case] col: u16,
    #[case] expected: Option<Hit>,
) {
    let (frame, _) = anchored(text("abcdefghij"), "XY", 3, (3, 0));
    assert_eq!(frame.hit(Position { row: 0, col }), expected);
}

/// A sub-frame that would run past the right margin is moved left until
/// it ends on it. One wider than the screen starts on the first column
/// and is cut at the margin.
#[rstest]
#[case::with_room(4, 4, 4)]
#[case::ending_on_the_margin(8, 4, 8)]
#[case::past_the_margin(10, 4, 8)]
#[case::far_past_the_margin(99, 4, 8)]
#[case::as_wide_as_the_screen(5, 12, 0)]
fn a_sub_frame_past_the_right_margin_is_moved_left_to_fit(
    #[case] col: u16,
    #[case] width: u16,
    #[case] column: u16,
) {
    let (frame, rectangle) = anchored(text(""), "menu", width, (col, 1));

    assert_eq!(rectangle.column, column);
    assert_eq!(rectangle.width, width);
    assert_eq!(frame.rows[1].asides[0].column, column);
}

#[test]
fn a_sub_frame_wider_than_the_screen_is_cut_at_the_margin() {
    let (frame, rectangle) = anchored(text(""), "0123456789abあdef", 20, (5, 1));

    assert_eq!((rectangle.column, rectangle.width), (0, WIDTH));
    assert_eq!(
        frame.region_map(),
        region_map_of(
            "
             0 ||
               ||
               |$|
             1 |0123456789ab|
               |NNNNNNNNNNNN|
            "
        )
    );
}

/// A wide grapheme cannot be drawn by half. One of the text that the
/// edge of a run cuts leaves a blank in its style on the column still
/// seen, tagged as the grapheme it was. One of the sub-frame that its own
/// width cuts is a blank of the sub-frame.
///
/// The run is `XY` on columns 2 and 3. `blank` is the column of the blank
/// and the index of the grapheme it stands for, which a click there finds.
#[rstest]
#[case::cut_by_the_left_edge("aあcdef", "a XYdef", "{31}a {7}XY{31}def", Some((1, 1)))]
#[case::cut_by_the_right_edge("abcあef", "abXY ef", "{31}ab{7}XY{31} ef", Some((4, 3)))]
#[case::under_the_run_whole("abあdef", "abXYdef", "{31}ab{7}XY{31}def", None)]
fn a_wide_grapheme_of_the_text_cut_by_the_edge_of_a_run_leaves_a_blank(
    #[case] line: &str,
    #[case] shown: &str,
    #[case] styles: &str,
    #[case] blank: Option<(u16, usize)>,
) {
    let styled = format!("\x1b[31m{line}");
    let (frame, _) = anchored(text(&styled), "\x1b[7mXY", 2, (2, 0));

    assert_eq!(frame.style_map(), format!(" 0 |{styles}|"));
    if let Some((col, index)) = blank {
        assert_eq!(
            frame.hit(Position { row: 0, col }),
            Some(Hit::On(Source::Buffer(index)))
        );
    }
    let screen = drawn_over_a_full_screen(&frame);
    assert_eq!(screen.row(0), shown);
}

#[test]
fn a_wide_grapheme_cut_by_the_width_of_a_sub_frame_is_a_blank_of_it() {
    // Three columns: the wide grapheme wraps inside the sub-frame, and the
    // column it left free is filled.
    let (frame, _) = anchored(text("0123456789"), "abあ", 3, (2, 0));
    assert_eq!(
        frame.region_map(),
        region_map_of(
            "
             0 |01ab 56789|
               |BBNNNBBBBB|
               |          $|
             1 |  あ |
               |..NNN|
            "
        )
    );
}

/// A later run is over an earlier one where they meet.
#[test]
fn a_run_put_later_is_over_the_one_put_before_it() {
    let (frame, _) = anchored(text("0123456789"), "aaaa", 4, (2, 0));
    let (frame, _) = anchored(frame, "bb", 2, (4, 0));

    assert_eq!(frame.region_map().lines().next(), Some(" 0 |01aabb6789|"));
    assert_eq!(frame.rows[0].asides.len(), 2);
}

/// What is under a run is not written: the text before it, the text after
/// it from a move to its column, then the run from a move to its own, each
/// in its style. A paint of all rows clears the screen first, so nothing
/// is left to erase around what it wrote.
#[test]
fn the_writer_sends_the_text_around_a_run_and_then_the_run() {
    let (frame, _) = anchored(text("\x1b[31mabcdefghij"), "\x1b[7mXY\x1b[0m\nZ", 3, (3, 0));

    assert_eq!(
        written(&frame),
        concat!(
            // Row 0: the text on both sides of the run, in its style.
            "\x1b[1;1H\x1b[K\x1b[1;2H\x1b[J\x1b[1;1H",
            "\x1b[31mabc",
            "\x1b[1;7Hghij",
            // The run.
            "\x1b[1;4H\x1b[0m\x1b[7mXY\x1b[0m \r\n",
            // Row 1: the run alone.
            "\x1b[2;4HZ  ",
            "\x1b[1;11H"
        )
    );
}

/// Drawn over a screen that held other text, a row with a run leaves
/// nothing of it: not in the gap before the run, not after it, and not
/// under the blank of a wide grapheme the run cut.
#[test]
fn a_row_with_a_run_leaves_nothing_of_the_paint_before() {
    let (frame, _) = anchored(text("aあcdef"), "XY\nZ", 2, (2, 0));

    let screen = drawn_over_a_full_screen(&frame);

    assert_eq!(screen.rows(), ["a XYdef", "  Z", "", ""]);
}

/// A run that ends on the right margin leaves the terminal owing its
/// wrap, so whatever is written after it starts with a move.
#[test]
fn a_run_that_ends_on_the_margin_is_followed_by_a_move() {
    let (frame, _) = anchored(text("ab"), "MENU", 4, (8, 0));

    let sent = written(&frame);

    assert_eq!(
        sent,
        concat!(
            "\x1b[1;1H\x1b[K\x1b[1;2H\x1b[J\x1b[1;1H",
            "ab",
            "\x1b[1;9HMENU",
            "\x1b[1;3H"
        )
    );
    let screen = drawn_over_a_full_screen(&frame);
    assert_eq!(screen.row(0), "ab      MENU");
}

/// The right prompt is an aside like the rows of a sub-frame, and both can
/// be on one row.
#[test]
fn a_run_shares_a_row_with_the_right_prompt() {
    let mut frame = layout(&LayoutInput {
        prompt_right: "R",
        indicator: "> ",
        ..LayoutInput {
            prompt_left: "",
            indicator: "",
            continuation: "",
            before: BufferText::Drawn("ab"),
            after: BufferText::Drawn(""),
            hint: "",
            status: "",
            footer: "",
            prompt_right: "",
            right_prompt_on_last_line: false,
            right_margin: 0,
            marks: None,
            menu: None,
            width: WIDTH,
            height: 6,
        }
    });
    let rows = sub_frame("M", Source::Menu, 1, 1);
    let at = Placement::Anchored(Position { row: 0, col: 6 });
    frame.place(rows, (1, Source::Menu), at, WIDTH);

    assert_eq!(
        frame.region_map().lines().take(2).collect::<Vec<_>>(),
        [" 0 |> ab  M    R|", "   |IIBB..N....R|"]
    );
    assert_eq!(frame.right_prompt().map(|right| right.at.col), Some(11));
    let asides: Vec<&Aside> = frame.rows[0].asides.iter().collect();
    assert_eq!(asides.len(), 2);
    let screen = drawn_over_a_full_screen(&frame);
    assert_eq!(screen.row(0), "> ab  M    R");
}
