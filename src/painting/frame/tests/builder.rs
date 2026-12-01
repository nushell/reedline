use super::{indices, texts};
use crate::painting::frame::builder::Builder;
use crate::painting::frame::grid::{Frame, Position, Source};
use pretty_assertions::assert_eq;
use rstest::rstest;

/// `text` put as prompt text into a builder of width 4, then the frame
/// with the cursor wherever the walk stopped.
fn build(text: &str) -> Frame {
    let mut builder = Builder::new(4);
    builder.put(text, Source::Prompt);
    let cursor = builder.position();
    builder.frame(cursor, 1)
}

#[test]
fn text_wraps_at_the_width() {
    assert_eq!(texts(&build("abcdef")), ["abcd", "ef"]);
}

#[test]
fn a_filled_row_leaves_the_wrap_pending() {
    let mut builder = Builder::new(4);
    builder.put("abcd", Source::Prompt);
    // The next grapheme would start the next row, but nothing opened it.
    assert_eq!(builder.position(), Position { row: 1, col: 0 });
    let frame = builder.frame(Position { row: 0, col: 3 }, 1);
    assert_eq!(texts(&frame), ["abcd"]);
}

#[test]
fn the_frame_opens_the_row_a_pending_wrap_puts_the_cursor_on() {
    let frame = build("abcd");
    assert_eq!(texts(&frame), ["abcd", ""]);
    assert_eq!(frame.cursor, Position { row: 1, col: 0 });
}

#[rstest]
#[case::lf("ab\ncd")]
#[case::crlf("ab\r\ncd")]
fn a_newline_breaks_the_row_and_takes_one_index(#[case] text: &str) {
    let mut builder = Builder::new(4);
    let mut index = 0;
    builder.put_buffer(text, &mut index);
    let frame = builder.frame(Position { row: 1, col: 2 }, 1);
    assert_eq!(texts(&frame), ["ab", "cd"]);
    assert_eq!(indices(&frame.rows[0]), [Some(0), Some(1)]);
    // The newline is index 2 and has no cell.
    assert_eq!(indices(&frame.rows[1]), [Some(3), Some(4)]);
    assert_eq!(index, 5);
}

#[test]
fn a_wide_grapheme_that_does_not_fit_starts_the_next_row() {
    let frame = build("abcあ");
    assert_eq!(texts(&frame), ["abc", "あ"]);
    // The last column of row 0 stays blank.
    assert_eq!(frame.rows[0].width(), 3);
    assert_eq!(frame.rows[1].width(), 2);
}

#[test]
fn the_index_runs_on_across_puts_and_skips_prompt_text() {
    let mut builder = Builder::new(8);
    let mut index = 0;
    builder.put("> ", Source::Prompt);
    builder.put_buffer("ab", &mut index);
    builder.put_buffer("cd", &mut index);
    let frame = builder.frame(Position { row: 0, col: 6 }, 1);
    assert_eq!(
        indices(&frame.rows[0]),
        [None, None, Some(0), Some(1), Some(2), Some(3)]
    );
    assert_eq!(index, 4);
}

#[test]
fn an_escape_stays_in_place_at_no_width_and_takes_no_index() {
    let mut builder = Builder::new(4);
    let mut index = 0;
    builder.put_buffer("a\x1b[31mb", &mut index);
    let frame = builder.frame(Position { row: 0, col: 2 }, 1);
    let row = &frame.rows[0];
    assert_eq!(texts(&frame), ["a\x1b[31mb"]);
    assert_eq!(row.cells[1].grapheme, "\x1b[31m");
    assert_eq!(row.cells[1].width, 0);
    assert_eq!(indices(row), [Some(0), None, Some(1)]);
    assert_eq!(row.width(), 2);
    assert_eq!(index, 2);
}

#[test]
fn an_escape_does_not_count_toward_the_wrap() {
    // Four glyphs fill the row; the escape between them takes no column.
    assert_eq!(texts(&build("ab\x1b[1mcde")), ["ab\x1b[1mcd", "e"]);
}

/// Rows the walk has drawn on. Only a newline nothing followed gives its
/// row away, to whatever is put next.
#[rstest]
#[case::nothing("", 1)]
#[case::one_row("a", 1)]
#[case::a_trailing_newline("a\n", 1)]
#[case::only_a_newline("\n", 1)]
#[case::a_blank_row_then_a_newline("\n\n", 2)]
#[case::two_rows("a\nb", 2)]
#[case::a_filled_row("abcd", 1)]
#[case::a_wrapped_row("abcde", 2)]
fn rows_drawn_leaves_out_the_row_a_last_newline_opened(#[case] text: &str, #[case] expected: u16) {
    let mut builder = Builder::new(4);
    builder.put(text, Source::Prompt);
    assert_eq!(builder.rows_drawn(), expected);
}

#[test]
fn a_prompt_ending_in_a_newline_puts_the_buffer_on_its_own_row() {
    let mut builder = Builder::new(4);
    let mut index = 0;
    builder.put("> \n", Source::Prompt);
    builder.put_buffer("x", &mut index);
    let cursor = builder.position();
    let frame = builder.frame(cursor, 1);
    assert_eq!(texts(&frame), ["> ", "x"]);
    assert_eq!(cursor, Position { row: 1, col: 1 });
    assert_eq!(indices(&frame.rows[1]), [Some(0)]);
}

/// `text` put as buffer text into a builder of width 10, then the frame
/// with the cursor wherever the walk stopped.
fn build_buffer(text: &str) -> Frame {
    let mut builder = Builder::new(10);
    let mut index = 0;
    builder.put_buffer(text, &mut index);
    let cursor = builder.position();
    builder.frame(cursor, 1)
}

/// A tab is never a cell: a terminal draws nothing for one, and a row is as
/// wide as its cells.
#[rstest]
#[case::from_the_first_column("\ta", "        a", 9)]
#[case::mid_row("abc\td", "abc     d", 9)]
#[case::one_column_short_of_a_stop("abcdefg\th", "abcdefg h", 9)]
fn a_tab_is_the_blanks_up_to_the_next_stop(
    #[case] text: &str,
    #[case] row: &str,
    #[case] width: u16,
) {
    let frame = build_buffer(text);
    assert_eq!(texts(&frame), [row]);
    assert_eq!(frame.rows[0].width(), width);
    assert!(frame.rows[0].cells.iter().all(|cell| cell.grapheme != "\t"));
}

#[test]
fn every_blank_of_a_tab_carries_the_tabs_index() {
    let frame = build_buffer("a\tb");
    let mut expected = vec![Some(0)];
    expected.extend([Some(1); 7]);
    expected.push(Some(2));
    assert_eq!(indices(&frame.rows[0]), expected);
    // A click on any of its columns finds the tab.
    assert_eq!(
        frame.source_at(Position { row: 0, col: 4 }),
        Some(Source::Buffer(1))
    );
}

#[test]
fn a_tab_in_prompt_text_takes_no_index() {
    let mut builder = Builder::new(10);
    builder.put("a\t", Source::Prompt);
    let frame = builder.frame(Position { row: 0, col: 8 }, 1);
    assert_eq!(texts(&frame), ["a       "]);
    assert_eq!(indices(&frame.rows[0]), [None; 8]);
}

/// The stops are counted on the screen row, so on the row a wrap opened
/// they start over from its first column.
#[test]
fn a_tab_counts_its_stop_on_the_row_it_starts_on() {
    let frame = build_buffer("abcdefghijkl\tm");
    assert_eq!(texts(&frame), ["abcdefghij", "kl      m"]);
    assert_eq!(frame.cursor, Position { row: 1, col: 9 });
}

#[test]
fn a_tab_after_a_filled_row_starts_on_the_next_one() {
    let frame = build_buffer("abcdefghij\tk");
    assert_eq!(texts(&frame), ["abcdefghij", "        k"]);
    assert_eq!(indices(&frame.rows[1])[..8], [Some(10); 8]);
}

/// A terminal would stop the tab on the last column. The blanks wrap like
/// text instead, and all of them are still the one tab.
#[test]
fn a_tab_whose_stop_is_past_the_margin_wraps_its_blanks() {
    let frame = build_buffer("abcdefghi\tj");
    assert_eq!(texts(&frame), ["abcdefghi ", "      j"]);
    assert_eq!(indices(&frame.rows[0])[9], Some(9));
    assert_eq!(indices(&frame.rows[1])[..6], [Some(9); 6]);
    assert_eq!(indices(&frame.rows[1])[6], Some(10));
}
