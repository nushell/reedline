//! The region map, which is also how other tests of the layout say where
//! they expect each cell. These double as the description of its format.

use crate::painting::frame::grid::Frame;
use crate::painting::frame::layout::{layout, BufferText, LayoutInput, Span};
use pretty_assertions::assert_eq;

/// The map of `buffer`, one plain run before the cursor, under `~ ` as the
/// prompt, `> ` as the indicator and `: ` as the continuation on 12
/// columns, once `rest` has changed what the test is about.
fn mapped(buffer: &str, rest: impl Fn(&mut LayoutInput)) -> String {
    let run = [Span {
        text: buffer.into(),
        ..Span::default()
    }];
    let mut input = LayoutInput {
        prompt_left: "~ ",
        indicator: "> ",
        continuation: ": ",
        before: BufferText::Spans(&run),
        after: BufferText::Spans(&[]),
        hint: "",
        status: "",
        footer: "",
        prompt_right: "",
        right_prompt_on_last_line: false,
        marks: None,
        width: 12,
    };
    rest(&mut input);
    layout(&input).region_map()
}

/// Three lines a row: what is drawn, the source of the cell on each
/// column, and the cells of no width under the column they sit before.
/// Here that is only the end of the buffer, before the hint.
#[test]
fn a_row_is_its_text_then_the_source_under_each_column() {
    let map = mapped("ab", |input| input.hint = "cd");
    assert_eq!(
        map,
        [
            " 0 |~ > abcd|", //
            "   |PPIIBBHH|",
            "   |      $|",
        ]
        .join("\n")
    );
}

/// The number before a row is its place in the frame. The cell of a
/// newline has no width and ends its row, the continuation starts the next
/// one, and the status line and the footer are rows below.
#[test]
fn rows_are_numbered_and_each_part_has_its_letter() {
    let map = mapped("a\nb", |input| {
        input.status = "error";
        input.footer = "foot";
    });
    assert_eq!(
        map,
        [
            " 0 |~ > a|",
            "   |PPIIB|",
            "   |     B|",
            " 1 |: b|",
            "   |CCB|",
            "   |   $|",
            " 2 |error|",
            "   |SSSSS|",
            " 3 |foot|",
            "   |FFFF|",
        ]
        .join("\n")
    );
}

/// A wide grapheme is drawn once and owns both its columns. A tab is the
/// blanks to its stop, each of them a cell of the tab.
#[test]
fn a_wide_grapheme_has_its_letter_on_both_columns() {
    let map = mapped("あ\tb", |input| input.prompt_left = "");
    assert_eq!(
        map,
        [
            " 0 |> あ    b|", //
            "   |IIBBBBBBB|",
            "   |         $|",
        ]
        .join("\n")
    );
}

/// An escape takes no column, so it shifts neither line above it. A second
/// cell of no width before the same column goes on a line of its own, in
/// the order the two are written: the end of the buffer, then the color
/// the hint starts with.
#[test]
fn cells_of_no_width_before_one_column_stack() {
    let map = mapped("a", |input| {
        input.prompt_left = "";
        input.indicator = "\x1b[1m>\x1b[0m";
        input.hint = "\x1b[2mh\x1b[0m";
    });
    assert_eq!(
        map,
        [
            " 0 |>ah|", //
            "   |IBH|",
            "   |^^$^|",
            "   |  ^|",
        ]
        .join("\n")
    );
}

/// Every line ends in a bar, so a blank the row ends with can be told from
/// no cell at all. A frame without rows is an empty map.
#[test]
fn a_blank_at_the_end_of_a_row_shows() {
    let map = mapped("\n", |_| {});
    assert_eq!(
        map,
        [
            " 0 |~ > |", //
            "   |PPII|",
            "   |    B|",
            " 1 |: |",
            "   |CC|",
            "   |  $|",
        ]
        .join("\n")
    );
    assert_eq!(Frame::default().region_map(), "");
}
