//! An open menu in the layout: what it displaces, the area it gets, what
//! it is asked for, and what a click on it finds.

use std::cell::Cell;

use crate::painting::frame::click::click_offset;
use crate::painting::frame::grid::{Frame, Hit, MenuArea, Position, Source};
use crate::painting::frame::layout::{layout, BufferText, LayoutInput, MenuSlot};
use crate::painting::frame::region_map_of;
use pretty_assertions::assert_eq;
use rstest::rstest;

/// `> ` then `before`, the cursor, `after`, a hint `h`, on 10 columns.
fn input<'a>(before: &'a str, after: &'a str) -> LayoutInput<'a> {
    LayoutInput {
        prompt_left: "",
        indicator: "> ",
        continuation: "",
        before: BufferText::Drawn(before),
        after: BufferText::Drawn(after),
        hint: "h",
        status: "",
        footer: "",
        prompt_right: "",
        right_prompt_on_last_line: false,
        right_margin: 0,
        marks: None,
        menu: None,
        width: 10,
        height: 8,
    }
}

/// `input` laid out with a menu that books `wanted` rows, needs `min` of
/// them and draws `text` whatever area it gets.
fn with_menu(input: LayoutInput<'_>, (wanted, min): (u16, u16), text: &str) -> Frame {
    let draw = |_rows: u16, _columns: u16| text.to_owned();
    layout(&LayoutInput {
        menu: Some(MenuSlot {
            wanted,
            min,
            draw: &draw,
            columns: None,
        }),
        ..input
    })
}

/// The rows of the menu's area.
fn area_rows(frame: &Frame) -> std::ops::Range<u16> {
    frame
        .menu_area()
        .map(|area| area.rows.clone())
        .expect("a menu")
}

/// The menu opens on the row below the cursor's. What the buffer has below
/// that row is not drawn while the menu is open, nor is the hint. The text
/// after the cursor on its own row stays.
#[test]
fn a_menu_takes_the_place_of_everything_below_the_cursors_row() {
    let frame = with_menu(input("ab", "cd\nef"), (2, 1), "m1\nm2");
    assert_eq!(
        frame.region_map(),
        region_map_of(
            "
             0 |> abcd|
               |IIBBBB|
               |      B|
             1 |m1|
               |NN|
             2 |m2|
               |NN|
            "
        )
    );
    assert_eq!(frame.cursor, Position { row: 0, col: 4 });
    assert_eq!(frame.block_rows(), 1);
    assert_eq!(
        frame.menu_area(),
        Some(&MenuArea {
            rows: 1..3,
            column: 0,
            width: 10,
            asked: 7,
            min: 1,
        })
    );
}

/// A line that fills the width leaves the cursor on the row below it, and
/// that row is the one the menu opens under.
#[test]
fn a_menu_opens_below_the_row_a_filled_line_leaves_the_cursor_on() {
    let frame = with_menu(input("abcdefgh", ""), (1, 1), "m1");
    assert_eq!(frame.cursor, Position { row: 1, col: 0 });
    assert_eq!(frame.block_rows(), 2);
    assert_eq!(area_rows(&frame), 2..3);
}

/// The menu is asked for every row the screen has below the rows above it,
/// as if the frame were drawn from the top row, and for the screen's width.
#[rstest]
#[case::below_one_row("a", "", "", 7)]
#[case::below_three_rows("a\nb\nc", "", "", 5)]
#[case::below_the_cursors_row_only("a", "\nb\nc", "", 7)]
#[case::below_a_status_line("a", "", "status", 6)]
fn a_menu_is_asked_for_the_rows_the_screen_has_left(
    #[case] before: &str,
    #[case] after: &str,
    #[case] status: &str,
    #[case] expected: u16,
) {
    let asked = Cell::new(None);
    let draw = |rows: u16, columns: u16| {
        asked.set(Some((rows, columns)));
        String::from("m")
    };
    let frame = layout(&LayoutInput {
        status,
        menu: Some(MenuSlot {
            wanted: 1,
            min: 1,
            draw: &draw,
            columns: None,
        }),
        ..input(before, after)
    });
    assert_eq!(asked.get(), Some((expected, 10)));
    assert_eq!(frame.menu_area().map(|area| area.asked), Some(expected));
}

/// The status line and the footer go between the cursor's row and the
/// menu, each only with a row to spare below the rows the menu books. A
/// block of one row, a menu that books three, a status line and a footer
/// of one row each: the footer gives way first, then the status line.
#[rstest]
#[case::both_and_a_row_to_spare(7, 1..2, 2..3, 3..6)]
#[case::the_footer_gives_way(6, 1..2, 2..2, 2..5)]
#[case::the_status_line_gives_way(5, 1..1, 1..1, 1..4)]
#[case::the_menu_alone_fills_the_screen(4, 1..1, 1..1, 1..4)]
fn the_footer_then_the_status_line_give_way_to_the_rows_a_menu_books(
    #[case] height: u16,
    #[case] status: std::ops::Range<u16>,
    #[case] footer: std::ops::Range<u16>,
    #[case] menu: std::ops::Range<u16>,
) {
    let frame = with_menu(
        LayoutInput {
            status: "status",
            footer: "footer",
            height,
            ..input("a", "")
        },
        (3, 1),
        "m1\nm2\nm3",
    );
    assert_eq!(frame.status_rows(), status);
    assert_eq!(frame.footer_rows(), footer);
    assert_eq!(area_rows(&frame), menu);
    assert_eq!(frame.height(), menu.end);
    assert_eq!(frame.viewport(height), 0..menu.end);
}

#[test]
fn the_status_line_and_the_footer_are_rows_above_the_menu() {
    let frame = with_menu(
        LayoutInput {
            status: "status",
            footer: "footer",
            ..input("a", "\nb")
        },
        (1, 1),
        "m1",
    );
    assert_eq!(
        frame.region_map(),
        region_map_of(
            "
             0 |> a|
               |IIB|
               |   B|
             1 |status|
               |SSSSSS|
             2 |footer|
               |FFFFFF|
             3 |m1|
               |NN|
            "
        )
    );
}

/// A footer without a status line gives way the same.
#[test]
fn a_footer_alone_gives_way_to_a_menu() {
    let footed = |height| {
        with_menu(
            LayoutInput {
                footer: "footer",
                height,
                ..input("a", "")
            },
            (2, 1),
            "m1\nm2",
        )
    };
    assert_eq!(footed(5).footer_rows(), 1..2);
    assert_eq!(footed(4).footer_rows(), 1..1);
}

/// A menu draws as many rows as it has. The area has the rows it booked
/// while the screen has them, drawn on or not, and every row it draws past
/// them, down to the rows it was asked for.
#[rstest]
#[case::as_many_as_booked(2, "m1\nm2", 1..3)]
#[case::fewer_than_booked(3, "m1", 1..4)]
#[case::none_at_all(2, "", 1..3)]
#[case::more_than_booked(1, "m1\nm2\nm3", 1..4)]
#[case::more_than_the_screen_has(1, "1\n2\n3\n4\n5\n6\n7\n8\n9", 1..8)]
#[case::booked_past_the_screen(20, "m1", 1..8)]
#[case::a_line_break_after_the_last_row(2, "m1\nm2\n", 1..3)]
#[case::a_crlf_after_the_last_row(2, "m1\r\nm2\r\n", 1..3)]
#[case::a_row_that_wraps(1, "0123456789ab", 1..3)]
#[case::a_row_that_fills_the_width(2, "0123456789\nm2", 1..3)]
fn the_area_of_a_menu_is_the_rows_it_books_and_the_rows_it_draws(
    #[case] wanted: u16,
    #[case] text: &str,
    #[case] rows: std::ops::Range<u16>,
) {
    let frame = with_menu(input("a", ""), (wanted, 1), text);
    assert_eq!(area_rows(&frame), rows);
    assert_eq!(frame.height(), rows.end);
}

/// A block that leaves the menu fewer rows than it needs: the menu is
/// asked for the rows it needs, they are put below the cursor's row all
/// the same, and the viewport skips rows of the block for them.
#[test]
fn a_menu_keeps_its_minimum_rows_below_a_block_that_fills_the_screen() {
    let asked = Cell::new(0);
    let draw = |rows: u16, _columns: u16| {
        asked.set(rows);
        String::from("m1\nm2\nm3\nm4")
    };
    let frame = layout(&LayoutInput {
        menu: Some(MenuSlot {
            wanted: 4,
            min: 2,
            draw: &draw,
            columns: None,
        }),
        height: 5,
        ..input("1\n2\n3\n4\n5", "")
    });
    assert_eq!(asked.get(), 2);
    assert_eq!(area_rows(&frame), 5..7);
    assert_eq!(frame.viewport(5), 2..7);
}

/// A menu that needs more rows than it books keeps the ones it books. One
/// that says it needs more than half the screen, as the IDE menu does with
/// every row it has, is held to half: the rows above the cursor's are the
/// line being edited, and a menu does not get to push most of it off.
#[rstest]
#[case::more_than_it_books(8, (2, 5), 2)]
#[case::the_whole_screen(8, (9, 9), 4)]
#[case::half_of_an_odd_screen(5, (9, 9), 2)]
#[case::less_than_half_stays(8, (9, 3), 3)]
fn the_minimum_of_a_menu_is_cut_to_what_it_books_and_to_half_the_screen(
    #[case] height: u16,
    #[case] sizes: (u16, u16),
    #[case] expected: u16,
) {
    let frame = with_menu(
        LayoutInput {
            height,
            ..input("1\n2\n3\n4\n5\n6\n7\n8\n9", "")
        },
        sizes,
        "1\n2\n3\n4\n5\n6\n7\n8\n9",
    );
    let area = frame.menu_area().expect("a menu");
    assert_eq!((area.min, area.asked), (expected, expected));
    let shown = frame.viewport(height);
    assert_eq!(shown.end - shown.start, height);
    assert!(shown.contains(&frame.cursor.row));
    // The rows above the cursor's keep what the menu's share leaves them.
    assert_eq!(shown.start, frame.cursor.row + 1 + expected - height);
}

/// The menu is laid out by a builder of its own: a style the buffer or the
/// status line leaves on is not on its cells, and one it leaves on itself
/// runs through its own rows and no further.
#[test]
fn a_menu_starts_plain_and_keeps_its_styles_to_itself() {
    let frame = with_menu(
        LayoutInput {
            before: BufferText::Drawn("\x1b[31ma"),
            status: "\x1b[1ms",
            ..input("", "")
        },
        (2, 1),
        "m1 \x1b[7mm2\nm3\x1b[0m m4",
    );
    assert_eq!(
        frame.style_map(),
        region_map_of(
            "
             0 |> {31}a|
             1 |{1}s|
             2 |m1 {7}m2|
             3 |{7}m3{} m4|
            "
        )
    );
}

/// Every place in the area is the menu, also the blank end of a row and a
/// row the menu booked and drew nothing on. A click there is no place in
/// the buffer: the menu is asked which entry it is.
#[rstest]
#[case::a_cell_of_the_menu((0, 1), Some(Hit::On(Source::Menu)))]
#[case::past_the_end_of_its_row((9, 1), Some(Hit::On(Source::Menu)))]
#[case::a_row_it_drew_nothing_on((4, 2), Some(Hit::On(Source::Menu)))]
#[case::the_buffer_above_it((2, 0), Some(Hit::On(Source::Buffer(0))))]
// The painter asks for no column the screen does not have.
#[case::right_of_the_screen((10, 1), Some(Hit::After(Source::Menu)))]
#[case::below_it((0, 3), None)]
fn a_click_anywhere_in_the_area_of_a_menu_is_on_the_menu(
    #[case] (col, row): (u16, u16),
    #[case] expected: Option<Hit>,
) {
    let frame = with_menu(input("a", ""), (2, 1), "m1");
    let hit = frame.hit(Position { row, col });
    assert_eq!(hit, expected);
    if hit == Some(Hit::On(Source::Menu)) {
        assert_eq!(click_offset(Hit::On(Source::Menu), "a"), None);
    }
}

/// A frame laid out for one height and shown on another: the rows of the
/// menu past its minimum are cut from the bottom before the top of the
/// block goes, and the cursor's row stays whatever the screen has.
#[rstest]
#[case::all_of_it(8, 0..7)]
#[case::the_menu_is_cut(5, 0..5)]
#[case::down_to_its_minimum(4, 0..4)]
#[case::the_block_gives_its_top(3, 1..4)]
#[case::the_cursors_row_alone(1, 2..3)]
fn the_viewport_cuts_a_menu_to_its_minimum_before_the_block(
    #[case] screen_rows: u16,
    #[case] expected: std::ops::Range<u16>,
) {
    let frame = with_menu(input("1\n2\n3", ""), (4, 1), "m1\nm2\nm3\nm4");
    assert_eq!(frame.cursor.row, 2);
    assert_eq!(area_rows(&frame), 3..7);
    assert_eq!(frame.viewport(screen_rows), expected);
}

/// A menu that keeps to a rectangle moves nothing. Where it has more rows
/// than the buffer has lines below the cursor's, it is drawn over the
/// status line and the footer as it is over the buffer: they keep their
/// rows, and what they hold left and right of the rectangle stays.
#[test]
fn an_anchored_menu_is_drawn_over_the_status_line_and_the_footer() {
    let draw = |_rows: u16, _columns: u16| "    mmm\n    mmm\n    mmm".to_owned();
    let frame = layout(&LayoutInput {
        status: "statusline",
        footer: "footer",
        menu: Some(MenuSlot {
            wanted: 3,
            min: 1,
            draw: &draw,
            columns: Some((4, 3)),
        }),
        ..input("ab", "\ncd")
    });
    assert_eq!(frame.status, 2..3);
    assert_eq!(frame.footer, 3..4);
    assert_eq!(area_rows(&frame), 1..4);
    assert_eq!(
        frame.region_map(),
        region_map_of(
            "
             0 |> ab|
               |IIBB|
               |    B|
             1 |cd  mmm|
               |BB..NNN|
               |  $|
             2 |statmmmine|
               |SSSSNNNSSS|
             3 |footmmm|
               |FFFFNNN|
            "
        )
    );
}
