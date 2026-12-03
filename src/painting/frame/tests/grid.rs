use crate::painting::frame::grid::{Cell, Frame, Hit, Position, Row, Source};
use crate::painting::frame::style::CellStyle;
use pretty_assertions::assert_eq;
use rstest::rstest;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// A row of `text`, a cell per grapheme. With `first`, the cells are buffer
/// text numbered from it; without, they are prompt text.
fn row(text: &str, first: Option<usize>) -> Row {
    let cells = text
        .graphemes(true)
        .enumerate()
        .map(|(i, grapheme)| Cell {
            grapheme: grapheme.to_owned(),
            width: grapheme.width() as u16,
            source: first.map_or(Source::Prompt, |first| Source::Buffer(first + i)),
            style: CellStyle::default(),
        })
        .collect();
    Row {
        cells,
        asides: Vec::new(),
    }
}

/// `> ` as prompt, then `text` as buffer graphemes 0, 1, 2...
fn prompt_row(text: &str) -> Row {
    let mut prompt = row("> ", None);
    prompt.cells.extend(row(text, Some(0)).cells);
    prompt
}

/// A frame of empty rows: a block of `block` rows with the cursor on
/// `cursor_row`, then `status` rows of a status line and `footer` rows of a
/// footer.
fn frame(block: u16, cursor_row: u16, status: u16, footer: u16) -> Frame {
    Frame {
        rows: vec![Row::default(); usize::from(block + status + footer)],
        cursor: Position {
            row: cursor_row,
            col: 0,
        },
        prompt_rows: 1,
        status: block..block + status,
        footer: block + status..block + status + footer,
        menu: None,
    }
}

#[rstest]
#[case::empty("", 0)]
#[case::narrow("abc", 3)]
#[case::wide("あい", 4)]
#[case::mixed("aあb", 4)]
fn a_row_is_as_wide_as_its_cells(#[case] text: &str, #[case] expected: u16) {
    assert_eq!(row(text, None).width(), expected);
}

#[rstest]
#[case::first(0, 0)]
#[case::after_a_narrow_cell(1, 1)]
#[case::after_a_wide_cell(2, 3)]
#[case::the_end(3, 4)]
#[case::past_the_end(99, 4)]
fn column_of_is_where_a_cell_starts(#[case] cell: usize, #[case] expected: u16) {
    assert_eq!(row("aあb", None).column_of(cell), expected);
}

#[rstest]
#[case::prompt(0, Some(Source::Prompt))]
#[case::prompt_end(1, Some(Source::Prompt))]
#[case::first_buffer_cell(2, Some(Source::Buffer(0)))]
#[case::wide_cell_left_half(3, Some(Source::Buffer(1)))]
#[case::wide_cell_right_half(4, Some(Source::Buffer(1)))]
#[case::after_the_wide_cell(5, Some(Source::Buffer(2)))]
#[case::past_the_text(6, None)]
fn source_at_names_the_cell_under_a_column(#[case] column: u16, #[case] expected: Option<Source>) {
    assert_eq!(prompt_row("aあb").source_at(column), expected);
}

#[test]
fn a_frame_looks_a_column_up_on_its_row() {
    let frame = Frame {
        rows: vec![prompt_row("ab"), row("cd", Some(3))],
        cursor: Position { row: 1, col: 2 },
        prompt_rows: 1,
        ..Frame::default()
    };
    assert_eq!(frame.height(), 2);
    assert_eq!(
        frame.hit(Position { row: 0, col: 2 }),
        Some(Hit::On(Source::Buffer(0)))
    );
    assert_eq!(
        frame.hit(Position { row: 1, col: 1 }),
        Some(Hit::On(Source::Buffer(4)))
    );
    assert_eq!(frame.hit(Position { row: 2, col: 0 }), None);
}

/// A cell of no width, tagged `source`: an escape, or a place in the buffer
/// that draws nothing.
fn mark(source: Source) -> Cell {
    Cell {
        grapheme: String::new(),
        width: 0,
        source,
        style: CellStyle::default(),
    }
}

/// An escape is a cell too, so the cell on screen column `x` is not
/// `cells[x]`. The lookup adds up widths and steps over it.
#[test]
fn a_cell_of_no_width_shifts_no_column() {
    let mut row = row("ab", Some(0));
    row.cells.insert(0, mark(Source::Escape));
    row.cells.insert(2, mark(Source::Escape));
    assert_eq!(row.hit(0), Some(Hit::On(Source::Buffer(0))));
    assert_eq!(row.hit(1), Some(Hit::On(Source::Buffer(1))));
}

/// Past the end of a row the lookup answers with the row's last cell, which
/// may have no width, but never with an escape.
#[rstest]
#[case::a_grapheme(&[], Some(Hit::After(Source::Buffer(1))))]
#[case::the_cell_of_a_newline(&[Source::Buffer(2)], Some(Hit::After(Source::Buffer(2))))]
#[case::an_escape_after_it(
    &[Source::BufferEnd, Source::Escape],
    Some(Hit::After(Source::BufferEnd))
)]
fn past_the_end_of_a_row_is_after_its_last_cell(
    #[case] marks: &[Source],
    #[case] expected: Option<Hit>,
) {
    let mut row = row("ab", Some(0));
    row.cells.extend(marks.iter().copied().map(mark));
    assert_eq!(row.hit(2), expected);
    assert_eq!(row.hit(u16::MAX), expected);
}

#[test]
fn a_row_that_draws_nothing_is_hit_nowhere() {
    assert_eq!(Row::default().hit(0), None);
    let escapes = Row {
        cells: vec![mark(Source::Escape)],
        asides: Vec::new(),
    };
    assert_eq!(escapes.hit(0), None);
}

/// The viewport scrolls down just far enough to show the cursor's row, so
/// the top of the frame stays until then, and never past the cursor's row.
/// What does not fit below the cursor is cut from the bottom.
#[rstest]
#[case::fits(3, 0, 5, 0..3)]
#[case::fits_exactly(5, 4, 5, 0..5)]
#[case::cursor_at_the_bottom(6, 5, 5, 1..6)]
#[case::cursor_at_the_top(6, 0, 5, 0..5)]
#[case::cursor_on_a_row_that_fits(20, 2, 5, 0..5)]
#[case::cursor_on_the_last_row_that_fits(20, 4, 5, 0..5)]
#[case::cursor_near_the_end(20, 18, 5, 14..19)]
#[case::no_screen(6, 5, 0, 5..5)]
fn the_viewport_keeps_the_cursor_row_on_screen(
    #[case] block: u16,
    #[case] cursor_row: u16,
    #[case] screen_rows: u16,
    #[case] expected: std::ops::Range<u16>,
) {
    assert_eq!(
        frame(block, cursor_row, 0, 0).viewport(screen_rows),
        expected
    );
}

/// A block of two rows with the cursor on the second, and below it a
/// status line of `status` rows and a footer of `footer` rows. The footer
/// goes first, then the status line, each whole and each only while a row
/// stays free below it; the rows of the block go last.
#[rstest]
#[case::all_of_it_and_a_row_to_spare((1, 2), 6, 0..5)]
#[case::no_row_to_spare_for_the_footer((1, 2), 5, 0..3)]
#[case::the_status_line_with_its_spare_row((1, 2), 4, 0..3)]
#[case::no_row_to_spare_for_the_status_line((1, 2), 3, 0..2)]
#[case::the_block_alone_fills_the_screen((1, 2), 2, 0..2)]
#[case::the_block_gives_its_top_row((1, 2), 1, 1..2)]
#[case::a_footer_alone((0, 2), 5, 0..4)]
#[case::a_footer_alone_without_room((0, 2), 4, 0..2)]
#[case::a_status_line_of_three_rows((3, 1), 6, 0..5)]
// The footer is never shown below a status line that is not.
#[case::no_footer_without_its_status_line((3, 1), 5, 0..2)]
fn the_viewport_gives_up_the_footer_then_the_status_line_then_the_block(
    #[case] (status, footer): (u16, u16),
    #[case] screen_rows: u16,
    #[case] expected: std::ops::Range<u16>,
) {
    assert_eq!(frame(2, 1, status, footer).viewport(screen_rows), expected);
}

/// A block taller than the screen shows neither, whatever is free below
/// the rows it is cut to.
#[test]
fn a_block_taller_than_the_screen_shows_no_status_line() {
    assert_eq!(frame(8, 0, 1, 1).viewport(5), 0..5);
    assert_eq!(frame(8, 7, 1, 1).viewport(5), 3..8);
}
