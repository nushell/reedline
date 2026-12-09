//! The frame painter against the streaming one through the whole engine:
//! the buffer highlighted, selected and rendered as `buffer_paint` renders
//! it, painted on a test screen. While the frame painter replaces the
//! streaming one, both must leave the same screen and put a click on the
//! same grapheme, so these assert on what the screen shows and where the
//! cursor goes, never on the bytes emitted.
//!
//! Where the streaming painter maps a click wrongly, the frame is pinned to
//! the right answer and the streaming painter to what it does, apart.

use super::*;
use crate::{ColumnarMenu, DefaultCompleter, Menu, MenuBuilder, StyledText};
use pretty_assertions::assert_eq;
use rstest::rstest;
use std::borrow::Cow;

/// A prompt of fixed strings: `> ` on the left, no indicator, and
/// `continuation` after each newline of the buffer.
struct Fixed {
    continuation: &'static str,
    right: &'static str,
    footer: &'static str,
}

/// [`Fixed`] with nothing after a newline, where the streaming painter maps
/// clicks on every line as the frame does.
const BARE: Fixed = Fixed {
    continuation: "",
    right: "",
    footer: "",
};

/// [`Fixed`] with `: ` after each newline.
const CONTINUED: Fixed = Fixed {
    continuation: ": ",
    ..BARE
};

/// [`BARE`] with a right prompt.
const WITH_RIGHT: Fixed = Fixed { right: "R", ..BARE };

/// [`BARE`] with a prompt footer.
const FOOTED: Fixed = Fixed {
    footer: "footer",
    ..BARE
};

/// A status line that reads `status` whatever the buffer holds.
struct FixedStatus;

impl StatusLine for FixedStatus {
    fn status(&mut self, _line: &str, _pos: usize, _columns: u16, _color: bool) -> String {
        "status".to_string()
    }
}

impl Prompt for Fixed {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        "> ".into()
    }

    fn render_prompt_right(&self) -> Cow<'_, str> {
        self.right.into()
    }

    fn render_prompt_indicator(&self, _prompt_mode: PromptEditMode) -> Cow<'_, str> {
        "".into()
    }

    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        self.continuation.into()
    }

    fn render_prompt_history_search_indicator(
        &self,
        _history_search: PromptHistorySearch,
    ) -> Cow<'_, str> {
        "? ".into()
    }

    fn render_prompt_footer(&self, _screen_width: u16) -> Cow<'_, str> {
        self.footer.into()
    }
}

/// Hints `self.0` after whatever the buffer holds.
struct FixedHint(&'static str);

impl Hinter for FixedHint {
    fn handle(
        &mut self,
        _line: &str,
        _pos: usize,
        _history: &dyn History,
        _use_ansi_coloring: bool,
        _cwd: &str,
    ) -> String {
        self.0.to_string()
    }

    fn complete_hint(&self) -> String {
        self.0.to_string()
    }

    fn next_hint_token(&self) -> String {
        self.0.to_string()
    }
}

/// An engine on a `width` by `height` test screen, its prompt anchored on
/// the first row, with clicks on and the frame painter as `frames` says.
fn engine(frames: bool, (width, height): (u16, u16)) -> Reedline {
    let mut rl = Reedline::create()
        .with_ansi_colors(false)
        .with_mouse_click(MouseClickMode::Enabled);
    rl.painter = Painter::new(W::screen(width, height));
    rl.painter.pin_reflow_for_test(true);
    // Size first: `handle_resize` invalidates the anchor the next line pins.
    rl.painter.handle_resize(width, height);
    rl.painter.force_prompt_anchored_for_test(0);
    // After the painter is swapped in, which starts with the switch off.
    rl.with_frame_painter(frames)
}

/// `run` on an engine that paints through the streaming painter and on one
/// that paints frames, as `[streaming, frame]`.
fn both_painters<T>(size: (u16, u16), run: impl Fn(&mut Reedline) -> T) -> [T; 2] {
    [false, true].map(|frames| run(&mut engine(frames, size)))
}

/// Type `text` into the buffer, leaving the cursor after it.
fn insert(rl: &mut Reedline, text: &str) {
    rl.run_edit_commands(&[EditCommand::InsertString(text.into())]);
}

/// Make `text` the buffer with the cursor on byte `cursor`, away from where
/// a click is expected to put it.
fn set_buffer(rl: &mut Reedline, text: &str, cursor: usize) {
    rl.editor
        .set_buffer(text.to_string(), UndoBehavior::CreateUndoPoint);
    rl.editor.edit_buffer(
        |buffer| buffer.set_insertion_point(cursor),
        UndoBehavior::MoveCursor,
    );
}

/// Repaint under `prompt` and return what the screen shows: its rows and
/// the cursor.
fn paint(rl: &mut Reedline, prompt: &Fixed) -> (Vec<String>, (u16, u16)) {
    rl.repaint(prompt).expect("repaint failed");
    (
        rl.painter.screen_rows_for_test(),
        rl.painter.screen_cursor_for_test(),
    )
}

/// Left-click the screen cell `(column, row)` and return the byte the
/// cursor is on after it.
fn click(rl: &mut Reedline, (column, row): (u16, u16)) -> usize {
    rl.handle_event(
        &BARE,
        ReedlineEvent::Mouse {
            column,
            row,
            button: MouseButton::Left,
        },
    )
    .expect("the click failed");
    rl.editor.insertion_point()
}

/// Paint `text` under `prompt` with the cursor on byte `cursor`, click
/// `at`, and return where the cursor went, through each painter.
fn click_through_both(prompt: &Fixed, text: &str, cursor: usize, at: (u16, u16)) -> [usize; 2] {
    both_painters((20, 6), |rl| {
        set_buffer(rl, text, cursor);
        paint(rl, prompt);
        click(rl, at)
    })
}

/// A control character shows as its caret form through either painter, and
/// the cursor after it sits where the two columns of that form put it.
#[test]
fn a_control_character_draws_as_its_caret_form_through_both_painters() {
    let [streaming, frame] = both_painters((20, 6), |rl| {
        insert(rl, "a\x01b\n\x1b[2Kc");
        paint(rl, &CONTINUED)
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0[..2], ["> a^Ab", ": ^[[2Kc"]);
    assert_eq!(frame.1, (8, 1));
}

/// A selection over a newline shows on a blank at the end of the line. The
/// blank takes a column, which the cursor of a line that fills the screen
/// width tells: it pushes the row over.
#[rstest]
#[case::plain(false)]
#[case::colored(true)]
fn a_selected_newline_takes_its_blank_through_both_painters(#[case] colors: bool) {
    let [streaming, frame] = both_painters((6, 6), |rl| {
        rl.use_ansi_coloring = colors;
        insert(rl, "abcd\nef");
        rl.run_edit_commands(&[EditCommand::SelectAll]);
        paint(rl, &CONTINUED)
    });

    assert_eq!(frame, streaming);
}

/// Clicks both painters put on the same grapheme. Each buffer is drawn from
/// column 2, after `> `, and nothing follows a newline.
#[rstest]
#[case::the_second_line("ab\ncd\nef", (1, 1), 4)]
#[case::the_third_line("ab\ncd\nef", (0, 2), 6)]
#[case::the_left_half_of_a_caret_form("a\x01b\ncd", (3, 0), 1)]
#[case::the_right_half_of_a_caret_form("a\x01b\ncd", (4, 0), 1)]
#[case::after_a_control_character("a\x01b\ncd", (5, 0), 2)]
#[case::the_line_after_a_control_character("a\x01b\ncd", (1, 1), 5)]
#[case::the_left_half_of_a_wide_grapheme("aあb", (3, 0), 1)]
#[case::the_right_half_of_a_wide_grapheme("aあb", (4, 0), 1)]
#[case::after_a_wide_grapheme("aあb", (5, 0), 4)]
#[case::past_the_end_of_the_last_line("ab\ncd", (10, 1), 5)]
fn a_click_lands_on_the_same_grapheme_through_both_painters(
    #[case] text: &str,
    #[case] at: (u16, u16),
    #[case] expected: usize,
) {
    let [streaming, frame] = click_through_both(&BARE, text, 0, at);

    assert_eq!(frame, expected);
    assert_eq!(streaming, frame);
}

/// The prompt and the rows below the buffer are no place in it. A click
/// there leaves the cursor, parked on byte 1, where it is.
#[rstest]
#[case::the_prompt((0, 0))]
#[case::below_the_buffer((0, 3))]
#[case::below_the_screen((0, 40))]
#[case::right_of_the_screen((40, 0))]
fn a_click_outside_the_buffer_does_nothing_through_both_painters(#[case] at: (u16, u16)) {
    let [streaming, frame] = click_through_both(&BARE, "ab\ncd", 1, at);

    assert_eq!(frame, 1);
    assert_eq!(streaming, frame);
}

/// The streaming painter maps a click by walking the buffer as if nothing
/// were drawn after a newline, so under a continuation every line but the
/// first is off by its width. The frame knows which cells are the
/// continuation's.
#[rstest]
// `d` is on column 3. The streaming painter finds nothing there.
#[case::the_second_line("ab\ncd\nef", (3, 1), 4, 0)]
#[case::the_third_line("ab\ncd\nef", (2, 2), 6, 8)]
// The continuation itself is no place in the buffer. The streaming painter
// takes its first column for `c`.
#[case::the_continuation("ab\ncd", (0, 1), 0, 3)]
fn under_a_continuation_only_the_frame_finds_the_grapheme_clicked(
    #[case] text: &str,
    #[case] at: (u16, u16),
    #[case] expected: usize,
    #[case] streaming_lands_on: usize,
) {
    let [streaming, frame] = click_through_both(&CONTINUED, text, 0, at);

    assert_eq!(frame, expected);
    assert_eq!(streaming, streaming_lands_on);
}

/// A newline is a place in the buffer, the end of its line, and the frame
/// gives it a cell. The streaming painter walks past it, so a click there
/// does nothing, and the cursor stays on byte 0.
#[rstest]
#[case::past_the_end_of_a_line("ab\ncd", (10, 0), 2)]
#[case::on_an_empty_line("ab\n\ncd", (0, 1), 3)]
#[case::past_the_start_of_an_empty_line("ab\n\ncd", (7, 1), 3)]
fn only_the_frame_puts_a_click_at_the_end_of_a_line(
    #[case] text: &str,
    #[case] at: (u16, u16),
    #[case] expected: usize,
) {
    let [streaming, frame] = click_through_both(&BARE, text, 0, at);

    assert_eq!(frame, expected);
    assert_eq!(streaming, 0);
}

/// The blank a selected newline shows on is the newline: a click on it goes
/// to the end of that line, and one on the line below is not pushed along
/// by it. The streaming painter finds nothing on the blank.
#[test]
fn a_click_on_the_blank_of_a_selected_newline_goes_to_the_end_of_its_line() {
    let run = |at: (u16, u16)| {
        both_painters((20, 6), |rl| {
            set_buffer(rl, "ab\ncd", 0);
            rl.run_edit_commands(&[EditCommand::SelectAll]);
            paint(rl, &BARE);
            click(rl, at)
        })
    };

    let [streaming, frame] = run((4, 0));
    assert_eq!(frame, 2);
    assert_eq!(streaming, 5, "the cursor `SelectAll` left at the end");

    let [streaming, frame] = run((1, 1));
    assert_eq!(frame, 4);
    assert_eq!(streaming, frame);
}

/// A real space before a selected newline is a grapheme of its own, next to
/// the newline's blank.
#[test]
fn a_trailing_space_is_not_taken_for_the_blank_of_a_selected_newline() {
    let run = |at: (u16, u16)| {
        let [_, frame] = both_painters((20, 6), |rl| {
            set_buffer(rl, "ab \ncd", 0);
            rl.run_edit_commands(&[EditCommand::SelectAll]);
            paint(rl, &BARE);
            click(rl, at)
        });
        frame
    };

    assert_eq!(run((4, 0)), 2, "the space");
    assert_eq!(run((5, 0)), 3, "the newline's blank");
}

/// The hint is not in the buffer. A click on it means the end of the buffer.
#[test]
fn a_click_on_the_hint_goes_to_the_end_of_the_buffer() {
    let [streaming, frame] = both_painters((20, 6), |rl| {
        rl.hinter = Some(Box::new(FixedHint("cd")));
        set_buffer(rl, "ab", 0);
        let (rows, _) = paint(rl, &BARE);
        assert_eq!(rows[0], "> abcd");
        click(rl, (5, 0))
    });

    assert_eq!(frame, 2);
    assert_eq!(streaming, frame);
}

/// A buffer taller than the screen shows its last rows. A click maps
/// through the rows that are on screen, not the ones scrolled out.
#[rstest]
#[case::the_first_row_shown((0, 0), 4)]
#[case::the_row_below((0, 1), 6)]
fn a_click_after_the_buffer_scrolled_finds_the_row_on_screen(
    #[case] at: (u16, u16),
    #[case] expected: usize,
) {
    let [streaming, frame] = both_painters((20, 3), |rl| {
        set_buffer(rl, "1\n2\n3\n4\n5", 9);
        let (rows, _) = paint(rl, &BARE);
        assert_eq!(rows, ["3", "4", "5"]);
        // Away from the row clicked, without a repaint.
        rl.editor.edit_buffer(
            |buffer| buffer.set_insertion_point(0),
            UndoBehavior::MoveCursor,
        );
        click(rl, at)
    });

    assert_eq!(frame, expected);
    assert_eq!(streaming, frame);
}

/// Repaint through the streaming painter whatever the switch says, and
/// leave the switch as it was: what a host does that turns the frame
/// painter off between two paints.
fn paint_streaming(rl: &mut Reedline, prompt: &Fixed) -> (Vec<String>, (u16, u16)) {
    let frames = rl.painter.paints_frames();
    rl.painter.set_paints_frames(false);
    let painted = paint(rl, prompt);
    rl.painter.set_paints_frames(frames);
    painted
}

/// Open a completion menu on the buffer, which has to start with `wx`.
fn open_menu(rl: &mut Reedline) {
    rl.completer = Box::new(DefaultCompleter::new_with_wordlen(
        vec!["wxyz1".into(), "wxyz2".into()],
        1,
    ));
    rl.menus.push(ReedlineMenu::EngineCompleter(Box::new(
        ColumnarMenu::default().with_name("completion_menu"),
    )));
    rl.handle_event(&BARE, ReedlineEvent::Menu("completion_menu".into()))
        .expect("opening the menu failed");
    assert!(rl.menus.iter().any(|menu| menu.is_active()), "setup");
}

/// A paint by the streaming painter after one by the frame, as when the
/// switch is turned off: a click after it has to map through that paint,
/// not through the frame of the one before. Under an open menu a click on
/// the buffer does nothing, where the frame before had the end of its
/// first line.
#[test]
fn a_click_after_a_streaming_paint_maps_through_the_streaming_layout() {
    let [streaming, frame] = both_painters((20, 6), |rl| {
        set_buffer(rl, "ab\ncd", 0);
        paint(rl, &BARE);
        set_buffer(rl, "wxyz", 0);
        open_menu(rl);
        paint_streaming(rl, &BARE);
        (click(rl, (5, 0)), painted_a_frame(rl))
    });

    assert_eq!(frame, (0, false));
    assert_eq!(streaming, frame);
}

/// The reverse: after a frame paint the layout the streaming painter left
/// is no longer on screen. Mapped through it, the click on `b` would be
/// one under an open menu, which moves no cursor.
#[test]
fn a_click_after_a_frame_paint_does_not_map_through_an_older_streaming_layout() {
    let [streaming, frame] = both_painters((20, 6), |rl| {
        set_buffer(rl, "wxyz", 0);
        open_menu(rl);
        paint_streaming(rl, &BARE);
        rl.deactivate_menus();
        set_buffer(rl, "あb\ncd", 7);
        paint(rl, &BARE);
        click(rl, (4, 0))
    });

    assert_eq!(frame, 3);
    assert_eq!(streaming, frame);
}

/// The engine keeps a snapshot for the streaming painter's click mapping.
/// It has to go with the paint it was made from.
#[test]
fn a_frame_paint_drops_the_snapshot_of_the_streaming_paint_before_it() {
    let mut rl = engine(true, (20, 6));
    set_buffer(&mut rl, "wxyz", 0);

    open_menu(&mut rl);
    paint_streaming(&mut rl, &BARE);
    assert!(rl.last_render_snapshot.is_some());

    rl.deactivate_menus();
    paint(&mut rl, &BARE);
    assert!(rl.last_render_snapshot.is_none());
}

/// No position is too far out to click on, and wherever a click lands, the
/// cursor stays on a grapheme of the buffer.
#[rstest]
#[case::an_empty_buffer("")]
#[case::lines_and_an_empty_one("ab\n\ncd")]
#[case::wide_control_and_tab("aあ\x01\tb\r\nc")]
#[case::taller_than_the_screen("1\n2\n3\n4\n5\n6\n7\n8")]
fn a_click_anywhere_leaves_the_cursor_on_a_grapheme(#[case] text: &str) {
    let mut rl = engine(true, (10, 4));
    rl.hinter = Some(Box::new(FixedHint(" hint\nmore")));
    let far = [u16::MAX - 1, u16::MAX];
    for row in (0..8).chain(far) {
        for column in (0..14).chain(far) {
            set_buffer(&mut rl, text, text.len());
            paint(&mut rl, &CONTINUED);
            let cursor = click(&mut rl, (column, row));
            assert!(
                text.is_char_boundary(cursor) && cursor <= text.len(),
                "({column}, {row}) put the cursor on byte {cursor} of {text:?}"
            );
        }
    }
}

/// Styles the buffer in two runs that meet on byte `self.0`.
struct StyledInTwo(usize);

impl Highlighter for StyledInTwo {
    fn highlight(&self, line: &str, _cursor: usize) -> StyledText {
        let (first, second) = line.split_at(self.0);
        let mut styled = StyledText::new();
        styled.push((Style::new().bold(), first.to_string()));
        styled.push((Style::new().italic(), second.to_string()));
        styled
    }
}

/// A highlighter that changes style inside a grapheme hands the frame that
/// grapheme in two runs. It is still one to the editor, so a click on the
/// `b` after it has to land on `b`: counted twice, every index after it
/// would be one too high, and the click on the last grapheme would find
/// nothing there and go to the end of the buffer.
#[rstest]
#[case::between_a_carriage_return_and_its_newline("a\r\nb", 2, &["> a^M", "b"])]
#[case::between_the_code_points_of_a_flag("a🇩🇪\nb", 5, &["> a🇩🇪", "b"])]
fn a_click_after_a_grapheme_styled_in_two_runs_lands_on_the_grapheme_clicked(
    #[case] text: &str,
    #[case] style_changes_on: usize,
    #[case] rows: &[&str],
) {
    let [streaming, frame] = both_painters((20, 6), |rl| {
        rl.highlighter = Box::new(StyledInTwo(style_changes_on));
        set_buffer(rl, text, 0);
        let (drawn, _) = paint(rl, &BARE);
        (drawn, click(rl, (0, 1)))
    });

    assert_eq!(frame.0[..2], *rows);
    assert_eq!(frame.0, streaming.0);
    assert_eq!(frame.1, text.len() - 1);
}

/// Whether the screen shows a paint of the frame painter: only then does
/// the painter answer a click from a frame.
fn painted_a_frame(rl: &Reedline) -> bool {
    rl.painter.click_in_frame(0, 0, "").is_some()
}

/// The right prompt as the engine hands it over, with a buffer of two
/// lines and a hint. The frame draws it itself.
#[test]
fn a_right_prompt_draws_through_both_painters() {
    let [streaming, frame] = both_painters((20, 6), |rl| {
        rl.hinter = Some(Box::new(FixedHint("ef")));
        insert(rl, "ab\ncd");
        (paint(rl, &WITH_RIGHT), painted_a_frame(rl))
    });

    assert_eq!(frame.0, streaming.0);
    assert_eq!(frame.0 .0[..2], ["> ab               R", "cdef"]);
    assert_eq!((streaming.1, frame.1), (false, true));
}

/// A click on the right prompt leaves the cursor, parked on byte 1, where
/// it is. One on the gap before it is past the end of the buffer's line.
#[rstest]
#[case::the_right_prompt((19, 0), 1)]
#[case::the_gap_before_it((10, 0), 4)]
fn a_click_on_the_right_prompt_does_nothing_through_both_painters(
    #[case] at: (u16, u16),
    #[case] expected: usize,
) {
    let [streaming, frame] = both_painters((20, 6), |rl| {
        set_buffer(rl, "abcd", 1);
        paint(rl, &WITH_RIGHT);
        click(rl, at)
    });

    assert_eq!(frame, expected);
    assert_eq!(streaming, frame);
}

/// The status line and the prompt footer as the engine hands them over,
/// reserved before the paint. The frame draws them itself: a paint that
/// fell back would compare the streaming painter with itself.
#[test]
fn a_status_line_and_a_footer_draw_through_both_painters() {
    let [streaming, frame] = both_painters((20, 6), |rl| {
        rl.status_line = Some(Box::new(FixedStatus));
        insert(rl, "ab\ncd");
        (paint(rl, &FOOTED), painted_a_frame(rl))
    });

    assert_eq!(frame.0, streaming.0);
    assert_eq!(frame.0 .0[..5], ["> ab", "cd", "status", "footer", ""]);
    assert_eq!((streaming.1, frame.1), (false, true));
}

/// A click on the rows below the buffer leaves the cursor where it is,
/// through the frame as through the streaming layout.
#[rstest]
#[case::the_status_line((2, 2))]
#[case::the_footer((2, 3))]
fn a_click_on_the_status_line_or_the_footer_does_nothing(#[case] at: (u16, u16)) {
    let [streaming, frame] = both_painters((20, 6), |rl| {
        rl.status_line = Some(Box::new(FixedStatus));
        set_buffer(rl, "ab\ncd", 1);
        paint(rl, &FOOTED);
        click(rl, at)
    });

    assert_eq!(frame, 1);
    assert_eq!(streaming, frame);
}

/// History search paints its own lines and reserves no rows, so neither the
/// status line nor the footer is drawn, and none is left of the paint
/// before.
#[test]
fn history_search_draws_no_status_line_or_footer_through_both_painters() {
    let [streaming, frame] = both_painters((20, 6), |rl| {
        rl.status_line = Some(Box::new(FixedStatus));
        insert(rl, "ab");
        paint(rl, &FOOTED);
        rl.enter_history_search();
        (paint(rl, &FOOTED), painted_a_frame(rl))
    });

    assert_eq!(frame.0, streaming.0);
    assert_eq!(frame.0 .0[..2], ["> ?", ""]);
    assert_eq!((streaming.1, frame.1), (false, true));
}

/// History search hands its match over as finished text. Nothing follows
/// the newlines of a match of several lines: the continuation is the
/// buffer's, and the match is not in the buffer yet.
#[rstest]
#[case::plain(false)]
#[case::colored(true)]
fn a_history_match_of_several_lines_draws_no_continuation_through_both_painters(
    #[case] colors: bool,
) {
    let [streaming, frame] = both_painters((20, 6), |rl| {
        rl.use_ansi_coloring = colors;
        rl.history
            .save(HistoryItem::from_command_line("ab\ncd"))
            .expect("saving to the history failed");
        rl.enter_history_search();
        rl.run_history_commands(&[EditCommand::InsertChar('c')])
            .expect("typing the query failed");
        (paint(rl, &CONTINUED), painted_a_frame(rl))
    });

    assert_eq!(frame.0, streaming.0);
    assert_eq!(frame.0 .0[..2], ["> ? ab", "cd"]);
    assert_eq!((streaming.1, frame.1), (false, true));
}

/// Submitting hides the status line and the footer with the hint.
#[test]
fn a_paint_with_hints_hidden_draws_no_status_line_or_footer() {
    let [streaming, frame] = both_painters((20, 6), |rl| {
        rl.status_line = Some(Box::new(FixedStatus));
        insert(rl, "ab");
        paint(rl, &FOOTED);
        rl.hide_hints = true;
        paint(rl, &FOOTED)
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0[..2], ["> ab", ""]);
}

// The semantic markers through the whole engine, which is where the buffer
// gets its continuation: the streaming painter is handed it in the text,
// markers included, and the frame lays it out itself. The test screen drops
// OSC 133, so these read the bytes sent, as the markers in order with the
// text after each.

/// The markers each painter sends while `run` paints with OSC 133 on,
/// colored or not: see [`crate::painting::semantic_marks`]. The frame's
/// `redraw=0` is checked and taken off, see
/// [`crate::painting::without_redraw`].
fn marks_through_both(colors: bool, run: impl Fn(&mut Reedline)) -> [Vec<(String, String)>; 2] {
    both_painters((20, 6), |rl| {
        rl.use_ansi_coloring = colors;
        rl.painter
            .set_semantic_markers(Some(crate::Osc133Markers::boxed()));
        run(rl);
        assert_eq!(painted_a_frame(rl), rl.painter.paints_frames());
        let marks = crate::painting::semantic_marks(rl.painter.captured_for_test());
        crate::painting::without_redraw(marks, rl.painter.paints_frames())
    })
}

/// Markers and the text after each, as [`crate::painting::semantic_marks`]
/// returns them.
fn marks(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(mark, text)| ((*mark).to_owned(), (*text).to_owned()))
        .collect()
}

/// Every line of the buffer after the first starts with the marker of a
/// continuation prompt, then the multiline indicator, then the input start.
/// The cursor may be anywhere: the markers are the same.
#[rstest]
#[case::the_cursor_at_the_end(8)]
#[case::the_cursor_on_the_first_line(1)]
#[case::the_cursor_before_a_newline(2)]
#[case::the_cursor_after_a_newline(3)]
fn every_line_after_the_first_starts_with_a_continuation_marker(#[case] cursor: usize) {
    let [streaming, frame] = marks_through_both(true, |rl| {
        set_buffer(rl, "ab\ncd\nef", cursor);
        paint(rl, &CONTINUED);
    });

    assert_eq!(frame, streaming);
    assert_eq!(
        frame,
        marks(&[
            ("133;A;k=i", "> "),
            ("133;B", "ab"),
            ("133;A;k=s", ": "),
            ("133;B", "cd"),
            ("133;A;k=s", ": "),
            ("133;B", "ef"),
        ])
    );
}

/// A prompt without a multiline indicator still marks each line as one
/// that continues.
#[test]
fn a_continuation_is_marked_also_when_it_draws_nothing() {
    let [streaming, frame] = marks_through_both(true, |rl| {
        insert(rl, "ab\ncd");
        paint(rl, &BARE);
    });

    assert_eq!(frame, streaming);
    assert_eq!(
        frame,
        marks(&[
            ("133;A;k=i", "> "),
            ("133;B", "ab"),
            ("133;A;k=s", ""),
            ("133;B", "cd"),
        ])
    );
}

/// Where the markers of a buffer of two lines sit in the frame: the prompt
/// start before the prompt, the input start before the first grapheme of
/// each line, and the continuation's marker at the start of its row.
#[test]
fn the_markers_of_a_continuation_are_cells_around_it() {
    use crate::painting::region_map_of;
    let mut rl = engine(true, (20, 6));
    rl.painter
        .set_semantic_markers(Some(crate::Osc133Markers::boxed()));
    insert(&mut rl, "ab\ncd");

    paint(&mut rl, &CONTINUED);

    assert_eq!(
        rl.painter.frame_map_for_test(),
        Some(region_map_of(
            "
             0 |> ab|
               |PPBB|
               |M M B|
             1 |: cd|
               |CCBB|
               |M M $|
            "
        ))
    );
}

/// Without coloring the streaming painter strips every escape sequence
/// from the buffer it was handed, and the markers of the continuation with
/// them, while it still sends the ones it writes itself. The frame keeps
/// them: whether a line continues does not depend on colors.
#[test]
fn only_the_frame_marks_a_continuation_without_coloring() {
    let [streaming, frame] = marks_through_both(false, |rl| {
        insert(rl, "ab\ncd");
        paint(rl, &CONTINUED);
    });

    assert_eq!(
        streaming,
        marks(&[("133;A;k=i", "> "), ("133;B", "ab: cd")])
    );
    assert_eq!(
        frame,
        marks(&[
            ("133;A;k=i", "> "),
            ("133;B", "ab"),
            ("133;A;k=s", ": "),
            ("133;B", "cd"),
        ])
    );
}

/// A hint of several lines gets its continuation from the engine, markers
/// included, and both painters send what it holds.
#[test]
fn a_hint_of_several_lines_carries_its_markers_through_both_painters() {
    let [streaming, frame] = marks_through_both(true, |rl| {
        rl.hinter = Some(Box::new(FixedHint("c\nd")));
        insert(rl, "ab");
        paint(rl, &CONTINUED);
    });

    assert_eq!(frame, streaming);
    assert_eq!(
        frame,
        marks(&[
            ("133;A;k=i", "> "),
            ("133;B", "abc"),
            ("133;A;k=s", ": "),
            ("133;B", "d"),
        ])
    );
}

/// Only the frame painter asks OSC 133 terminals with `redraw=0` to reflow
/// a prompt on a resize, on every prompt start it sends: the primary, a
/// continuation of the buffer and one of a hint. The streaming painter
/// sends no `redraw=0` at all, so a host that turns the frame painter off
/// sends what it did before there was one.
#[rstest]
fn only_the_frame_painter_asks_for_no_redraw(
    #[values(crate::Osc133Markers::boxed, Osc133ClickEventsMarkers::boxed)] markers: fn() -> Box<
        dyn SemanticPromptMarkers,
    >,
) {
    let [streaming, frame] = both_painters((20, 6), |rl| {
        rl.use_ansi_coloring = true;
        rl.painter.set_semantic_markers(Some(markers()));
        rl.hinter = Some(Box::new(FixedHint("e\nf")));
        insert(rl, "ab\ncd");
        paint(rl, &CONTINUED);
        rl.painter.captured_for_test().to_vec()
    });
    let prompt_starts = |bytes: &[u8]| -> Vec<String> {
        crate::painting::semantic_marks(bytes)
            .into_iter()
            .map(|(mark, _)| mark)
            .filter(|mark| mark.starts_with("133;A"))
            .collect()
    };

    assert!(!String::from_utf8_lossy(&streaming).contains("redraw=0"));
    let streaming = prompt_starts(&streaming);
    assert_eq!(streaming.len(), 3, "{streaming:?}");
    assert!(streaming[0].starts_with("133;A;k=i"), "{streaming:?}");
    assert!(
        streaming[1..]
            .iter()
            .all(|mark| mark.starts_with("133;A;k=s")),
        "{streaming:?}"
    );
    let reflowed: Vec<String> = streaming
        .iter()
        .map(|mark| format!("{mark};redraw=0"))
        .collect();
    assert_eq!(prompt_starts(&frame), reflowed);
}

/// History search draws its match as it is: the prompt's markers, and none
/// for the lines of the match.
#[test]
fn a_history_match_brings_no_continuation_marker_through_both_painters() {
    let [streaming, frame] = marks_through_both(true, |rl| {
        rl.history
            .save(HistoryItem::from_command_line("ab\ncd"))
            .expect("saving to the history failed");
        rl.enter_history_search();
        rl.run_history_commands(&[EditCommand::InsertChar('c')])
            .expect("typing the query failed");
        paint(rl, &CONTINUED);
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame, marks(&[("133;A;k=i", "> ? "), ("133;B", "abcd")]));
}

/// What a shell like nushell paints on every keystroke: a right prompt,
/// colors, and OSC 133 with click events. All of it goes through the
/// frame, none of it falls back to the streaming painter, and it leaves
/// the screen and the cursor the streaming painter does.
///
/// The markers are the streaming painter's on the first paint, which
/// writes every row. After it the frame painter sends what was typed and
/// the hint moved by it, and a marker only with a row that is new, where
/// the streaming painter sends the prompt and all markers on every paint.
#[test]
fn a_paint_with_a_right_prompt_and_osc_133_is_a_frame_paint() {
    let [streaming, frame] = both_painters((20, 6), |rl| {
        rl.use_ansi_coloring = true;
        rl.painter
            .set_semantic_markers(Some(Osc133ClickEventsMarkers::boxed()));
        rl.hinter = Some(Box::new(FixedHint("d")));
        let (mut screens, mut frame_paints) = (Vec::new(), Vec::new());
        for typed in ["a", "b", "\n", "c"] {
            insert(rl, typed);
            screens.push(paint(rl, &WITH_RIGHT));
            frame_paints.push(painted_a_frame(rl));
        }
        let sent = crate::painting::semantic_marks(rl.painter.captured_for_test());
        (screens, frame_paints, sent)
    });

    assert_eq!(frame.1, [true; 4]);
    assert_eq!(streaming.1, [false; 4]);

    assert_eq!(frame.0, streaming.0);
    assert_eq!(
        frame.0[3],
        (
            vec![
                "> ab               R".to_owned(),
                "cd".into(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            ],
            (1, 1)
        )
    );

    let full_starts = frame
        .2
        .iter()
        .filter(|(mark, _)| mark.starts_with("133;A;k=i"))
        .count();
    assert_eq!(full_starts, 1);
    assert_eq!(
        streaming.2[streaming.2.len() - 5..],
        marks(&[
            ("133;P;k=i", "> "),
            ("133;P;k=r", "R"),
            ("133;B", "ab"),
            ("133;A;k=s;click_events=1", ""),
            ("133;B", "cd"),
        ])
    );
    assert_eq!(
        streaming.2[..2],
        crate::painting::without_redraw(frame.2[..2].to_vec(), true)
    );
    assert_eq!(
        frame.2,
        marks(&[
            ("133;A;k=i;click_events=1;redraw=0", "> "),
            ("133;P;k=r", "R"),
            ("133;B", "adbd"),
            ("133;A;k=s;click_events=1;redraw=0", ""),
            ("133;B", "dcd"),
        ])
    );
}

// Styles: the buffer as a highlighter colors it, through both painters.

/// Styles the buffer in runs that end on the bytes in `self.0`: bold red,
/// then blue on white, then underlined, and round again.
struct StyledInRuns(&'static [usize]);

impl Highlighter for StyledInRuns {
    fn highlight(&self, line: &str, _cursor: usize) -> StyledText {
        let styles = [
            Style::new().bold().fg(Color::Red),
            Style::new().fg(Color::Blue).on(Color::White),
            Style::new().underline(),
        ];
        let mut styled = StyledText::new();
        let mut start = 0;
        let ends = self.0.iter().copied().chain([line.len()]);
        for (end, style) in ends.zip(styles.into_iter().cycle()) {
            let end = end.min(line.len());
            styled.push((style, line[start..end].to_string()));
            start = end;
        }
        styled
    }
}

/// What the screen of each painter shows in color after `text` is typed
/// and highlighted in runs that end on `ends`, under [`CONTINUED`]: the
/// rows as `TestScreen::styled_rows` writes them, without the empty ones
/// at the end.
fn styles_through_both(
    size: (u16, u16),
    ends: &'static [usize],
    text: &str,
    cursor: usize,
) -> [Vec<String>; 2] {
    both_painters(size, |rl| {
        rl.use_ansi_coloring = true;
        rl.highlighter = Box::new(StyledInRuns(ends));
        set_buffer(rl, text, cursor);
        rl.repaint(&CONTINUED).expect("repaint failed");
        let mut rows = rl.painter.screen_styles_for_test();
        while rows.last().is_some_and(String::is_empty) {
            rows.pop();
        }
        rows
    })
}

/// Three runs on one line, wherever the cursor cuts them.
#[rstest]
#[case::the_cursor_at_the_end(8)]
#[case::the_cursor_inside_a_run(4)]
fn a_highlighted_line_shows_each_run_in_its_style_through_both_painters(#[case] cursor: usize) {
    let [streaming, frame] = styles_through_both((20, 6), &[2, 3, 5], "ab cd ef", cursor);

    assert_eq!(frame, streaming);
    assert_eq!(
        frame,
        ["{bright_green}> {bold red}ab{blue on white} {underline}cd{bold red} ef"]
    );
}

#[test]
fn a_highlighted_run_keeps_its_style_over_a_soft_wrap_through_both_painters() {
    let [streaming, frame] = styles_through_both((10, 6), &[2], "abcdefghijklmn", 14);

    assert_eq!(frame, streaming);
    assert_eq!(
        frame,
        [
            "{bright_green}> {bold red}ab{blue on white}cdefgh",
            "{blue on white}ijklmn"
        ]
    );
}

/// A run over a newline is styled on both lines and not on the
/// continuation between them, which has its own color. The blank at the
/// end of the first line is the newline's: a background shows on it.
#[rstest]
#[case::the_cursor_at_the_end(7)]
#[case::the_cursor_on_the_first_line(1)]
fn a_highlighted_run_over_a_newline_leaves_the_continuation_its_color(#[case] cursor: usize) {
    let [streaming, frame] = styles_through_both((20, 6), &[1], "abc\ndef", cursor);

    assert_eq!(frame, streaming);
    assert_eq!(
        frame,
        [
            "{bright_green}> {bold red}a{blue on white}bc ",
            "{bright_blue}: {blue on white}def"
        ]
    );
}

/// A buffer of more lines than the screen has rows. The streaming painter
/// cuts the lines above the screen out of the rendered text, and the color
/// of the first continuation it shows goes with them. The frame has it in
/// the row.
#[test]
fn only_the_frame_colors_the_first_continuation_of_a_buffer_taller_than_the_screen() {
    let [streaming, frame] = styles_through_both((10, 3), &[2], "ab\n2\n3\n4\n5", 10);

    let below = [
        "{bright_blue}: {blue on white}4 ",
        "{bright_blue}: {blue on white}5",
    ];
    assert_eq!(streaming[0], ": {blue on white}3 ");
    assert_eq!(frame[0], "{bright_blue}: {blue on white}3 ");
    assert_eq!(streaming[1..], below);
    assert_eq!(frame[1..], below);
}

/// One highlighted line that wraps onto more rows than the screen has. The
/// run's style is turned on where the run starts, on a row above the
/// screen. The streaming painter prints the whole line and lets the
/// terminal scroll. The frame draws the rows that fit, each cell in the
/// style it holds.
#[test]
fn a_highlighted_line_that_starts_above_the_screen_keeps_its_style_through_both_painters() {
    let line = "ab0123456789abcdefghijklmnopqrstuvwxy";
    let [streaming, frame] = styles_through_both((10, 3), &[2], line, line.len());

    assert_eq!(frame, streaming);
    assert_eq!(
        frame,
        [
            "{blue on white}6789abcdef",
            "{blue on white}ghijklmnop",
            "{blue on white}qrstuvwxy"
        ]
    );
}

// An open menu through the whole engine: the four menus as hosts use them,
// sized by their own `update_working_details`, opened and moved by events.

/// Suggests `self.0` values that start with what is typed before the
/// cursor, `wxa0`, `wxa1`, ... and every fourth one `wxb..`, each with a
/// description of two lines when `self.1`.
struct Words(usize, bool);

impl crate::Completer for Words {
    fn complete(&mut self, line: &str, pos: usize) -> crate::CompletionResult {
        let typed = line.get(..pos).unwrap_or(line);
        let word = typed.rsplit(char::is_whitespace).next().unwrap_or(typed);
        let values: Vec<crate::Suggestion> = (0..self.0)
            .map(|n| match n % 4 {
                3 => format!("wxb{n}"),
                _ => format!("wxa{n}"),
            })
            .filter(|value| value.starts_with(word))
            .map(|value| crate::Suggestion {
                description: self
                    .1
                    .then(|| format!("about {value}\nand a second line of it")),
                value,
                span: crate::Span {
                    start: pos.saturating_sub(word.len()),
                    end: pos,
                },
                ..Default::default()
            })
            .collect();
        crate::CompletionResult::fresh(values)
    }
}

/// The menus a host can open, as these tests configure them.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Columnar,
    List,
    Ide,
    IdeWithBorder,
    IdeWithDescription,
    Description,
}

impl Kind {
    /// The menu, named `completion_menu`.
    fn menu(self) -> ReedlineMenu {
        let name = "completion_menu";
        let menu: Box<dyn Menu> = match self {
            Kind::Columnar => Box::new(
                ColumnarMenu::default()
                    .with_name(name)
                    .with_columns(2)
                    .with_column_width(Some(6)),
            ),
            Kind::List => Box::new(crate::ListMenu::default().with_name(name).with_page_size(4)),
            Kind::Ide | Kind::IdeWithDescription => {
                Box::new(crate::IdeMenu::default().with_name(name))
            }
            Kind::IdeWithBorder => Box::new(
                crate::IdeMenu::default()
                    .with_name(name)
                    .with_default_border(),
            ),
            Kind::Description => Box::new(
                crate::DescriptionMenu::default()
                    .with_name(name)
                    .with_columns(2)
                    .with_selection_rows(2)
                    .with_description_rows(2),
            ),
        };
        ReedlineMenu::EngineCompleter(menu)
    }

    /// Whether the suggestions of this menu come with a description.
    fn described(self) -> bool {
        matches!(self, Kind::IdeWithDescription | Kind::Description)
    }
}

/// Send `event` to the engine, as a key bound to it would.
fn send(rl: &mut Reedline, event: ReedlineEvent) {
    rl.handle_event(&BARE, event).expect("the event failed");
}

/// Open a menu of `kind` over `count` suggestions for the word before the
/// cursor, which has to start with `wx`.
fn open(rl: &mut Reedline, kind: Kind, count: usize) {
    rl.completer = Box::new(Words(count, kind.described()));
    rl.menus.push(kind.menu());
    send(rl, ReedlineEvent::Menu("completion_menu".into()));
    assert!(rl.menus.iter().any(|menu| menu.is_active()), "setup");
}

/// As [`both_painters`], for paints the frame has to draw itself, a menu
/// included: the last paint of the frame engine must have been a frame
/// paint, or the test compares the streaming painter with itself.
fn through_both<T>(size: (u16, u16), run: impl Fn(&mut Reedline) -> T) -> [T; 2] {
    both_painters(size, |rl| {
        let out = run(rl);
        assert_eq!(painted_a_frame(rl), rl.painter.paints_frames());
        out
    })
}

/// Repaint under `prompt` and return the screen in color: its rows as
/// `TestScreen::styled_rows` writes them, without the empty ones at the
/// end, and the cursor.
fn paint_styled(rl: &mut Reedline, prompt: &Fixed) -> (Vec<String>, (u16, u16)) {
    rl.repaint(prompt).expect("repaint failed");
    let mut rows = rl.painter.screen_styles_for_test();
    while rows.last().is_some_and(String::is_empty) {
        rows.pop();
    }
    (rows, rl.painter.screen_cursor_for_test())
}

/// A screen with its cursor, as [`paint`] and [`paint_styled`] return it.
type Screen = (Vec<String>, (u16, u16));

/// The paint with a menu open, and the paint after each of `events`.
fn paints_after(
    rl: &mut Reedline,
    prompt: &Fixed,
    events: impl IntoIterator<Item = ReedlineEvent>,
) -> Vec<Screen> {
    let mut screens = vec![paint(rl, prompt)];
    for event in events {
        send(rl, event);
        screens.push(paint(rl, prompt));
    }
    screens
}

/// A paint with a menu open is a frame paint: nothing falls back to the
/// streaming painter any more but a paint with the switch off.
#[rstest]
fn a_paint_with_a_menu_open_is_a_frame_paint(
    #[values(
        Kind::Columnar,
        Kind::List,
        Kind::Ide,
        Kind::IdeWithBorder,
        Kind::IdeWithDescription,
        Kind::Description
    )]
    kind: Kind,
) {
    let [streaming, frame] = both_painters((30, 12), |rl| {
        insert(rl, "wx");
        open(rl, kind, 6);
        paint(rl, &BARE);
        (
            painted_a_frame(rl),
            rl.painter
                .frame_map_for_test()
                .is_some_and(|map| map.contains("|NN")),
        )
    });

    assert_eq!(streaming, (false, false));
    assert_eq!(frame, (true, true));
}

/// The columnar menu as it opens, and after the selection moved to its
/// last entry: the rows both painters draw, written out.
#[test]
fn a_columnar_menu_opens_below_the_buffer_through_both_painters() {
    let [streaming, frame] = through_both((30, 6), |rl| {
        insert(rl, "wx");
        open(rl, Kind::Columnar, 6);
        paints_after(rl, &BARE, [ReedlineEvent::MenuPrevious])
    });

    assert_eq!(frame, streaming);
    assert_eq!(
        frame[0].0[..5],
        ["> | wx", ">WXA0 wxa1", "wxa2  wxb3", "wxa4  wxa5", ""]
    );
    assert_eq!(
        frame[1].0[..5],
        ["> | wx", "wxa0  wxa1", "wxa2  wxb3", "wxa4  >WXA5", ""]
    );
    assert_eq!(frame[1].1, (6, 0));
}

/// Each menu as it opens and as the selection moves through it, with the
/// styles it draws its entries and the selected one in, and without
/// coloring, where a marker shows the selection.
#[rstest]
fn a_menu_and_its_selection_draw_the_same_through_both_painters(
    #[values(
        Kind::Columnar,
        Kind::List,
        Kind::Ide,
        Kind::IdeWithBorder,
        Kind::IdeWithDescription,
        Kind::Description
    )]
    kind: Kind,
    #[values(false, true)] colors: bool,
) {
    let [streaming, frame] = through_both((30, 12), |rl| {
        rl.use_ansi_coloring = colors;
        insert(rl, "wx");
        open(rl, kind, 6);
        let mut screens = vec![paint_styled(rl, &BARE)];
        for event in [
            ReedlineEvent::MenuNext,
            ReedlineEvent::MenuDown,
            ReedlineEvent::MenuRight,
            ReedlineEvent::MenuUp,
            ReedlineEvent::MenuLeft,
            ReedlineEvent::MenuPrevious,
        ] {
            send(rl, event);
            screens.push(paint_styled(rl, &BARE));
        }
        screens
    });

    assert_eq!(frame, streaming);
    // The selection shows, in a style or by its marker.
    let shown = frame[0].0[1..].concat();
    assert!(
        shown.contains(if colors { "inverse" } else { ">" }),
        "no selection in {shown:?}"
    );
}

/// The selected entry of a menu in the frame holds the style the menu
/// drew it in, and the entries beside it theirs.
#[test]
fn the_selected_entry_of_a_menu_keeps_its_style_in_the_frame() {
    let [streaming, frame] = through_both((30, 6), |rl| {
        rl.use_ansi_coloring = true;
        insert(rl, "wx");
        open(rl, Kind::Columnar, 4);
        paint_styled(rl, &BARE)
    });

    assert_eq!(frame, streaming);
    assert_eq!(
        frame.0[1..],
        [
            "{bold underline inverse green}wx{bold inverse green}a0{}  \
             {underline bright_black}wx{bright_black}a1",
            "{underline bright_black}wx{bright_black}a2{}  \
             {underline bright_black}wx{bright_black}b3",
        ]
    );
}

/// More entries than the screen has rows: the menu scrolls or pages as the
/// selection moves down, and both painters show the same part of it.
#[rstest]
fn a_long_menu_scrolls_the_same_through_both_painters(
    #[values(
        Kind::Columnar,
        Kind::List,
        Kind::Ide,
        Kind::IdeWithBorder,
        Kind::IdeWithDescription,
        Kind::Description
    )]
    kind: Kind,
) {
    let [streaming, frame] = through_both((30, 6), |rl| {
        insert(rl, "wx");
        open(rl, kind, 40);
        let down = std::iter::repeat_n(ReedlineEvent::MenuDown, 12);
        let pages = std::iter::repeat_n(ReedlineEvent::MenuPageNext, 3);
        paints_after(rl, &BARE, down.chain(pages))
    });

    assert_eq!(frame, streaming);
    assert!(
        frame.iter().any(|screen| screen != &frame[0]),
        "the menu did not move"
    );
    // The prompt stays on the top row and the menu within the screen.
    assert!(frame.iter().all(|(rows, _)| rows[0].ends_with("wx")));
}

/// A status line and a footer with a menu open: above the menu while it
/// leaves them their rows, the footer the first to give way and the status
/// line after it. Each menu sizes itself around them in its own way, and
/// both painters agree on what is left.
#[rstest]
fn a_status_line_and_a_footer_above_a_menu_draw_the_same_through_both_painters(
    #[values(
        Kind::Columnar,
        Kind::List,
        Kind::Ide,
        Kind::IdeWithBorder,
        Kind::IdeWithDescription,
        Kind::Description
    )]
    kind: Kind,
    #[values(14, 8, 5)] height: u16,
) {
    let [streaming, frame] = through_both((30, height), |rl| {
        rl.status_line = Some(Box::new(FixedStatus));
        insert(rl, "wx");
        open(rl, kind, 6);
        paints_after(rl, &FOOTED, [ReedlineEvent::MenuNext])
    });

    assert_eq!(frame, streaming);
    if height == 14 {
        assert_eq!(frame[0].0[1..3], ["status", "footer"]);
    }
}

/// The columnar menu shrinks to leave the status line its row, and the
/// footer gives its rows to the menu.
#[test]
fn the_footer_gives_way_to_a_columnar_menu_through_both_painters() {
    let [streaming, frame] = through_both((30, 6), |rl| {
        rl.status_line = Some(Box::new(FixedStatus));
        insert(rl, "wx");
        open(rl, Kind::Columnar, 6);
        paint(rl, &FOOTED)
    });

    assert_eq!(frame, streaming);
    assert_eq!(
        frame.0,
        [
            "> | wx",
            "status",
            ">WXA0 wxa1",
            "wxa2  wxb3",
            "wxa4  wxa5",
            ""
        ]
    );
}

/// A buffer of three lines with the cursor on the first: a menu that
/// takes whole rows opens below that line, over the other two.
#[rstest]
fn a_menu_under_the_first_line_of_a_buffer_covers_the_lines_below(
    #[values(Kind::Columnar, Kind::List, Kind::Description)] kind: Kind,
) {
    let [streaming, frame] = through_both((30, 12), |rl| {
        set_buffer(rl, "wx\nlower\nthird", 2);
        open(rl, kind, 6);
        paints_after(rl, &CONTINUED, [ReedlineEvent::MenuNext])
    });

    assert_eq!(frame, streaming);
    assert!(frame[0].0[0].ends_with("wx"));
    assert!(!frame[0].0.concat().contains("lower"));
    assert_eq!(frame[0].1 .1, 0);
}

/// The IDE menu keeps to its box, `MenuPlacement::Anchored`, so the frame
/// draws it over the lines below the cursor's and leaves what is beside
/// it. The streaming painter prints every menu on rows of its own.
#[test]
fn only_the_frame_draws_an_ide_menu_over_the_lines_below_the_cursor() {
    let [streaming, frame] = through_both((30, 12), |rl| {
        set_buffer(rl, "wx\nlower line of text\nbottom", 2);
        open(rl, Kind::Ide, 3);
        paints_after(rl, &CONTINUED, [ReedlineEvent::MenuNext])
    });

    // The box with the column of its marker, and the text beside both.
    assert_eq!(
        frame[1].0[..4],
        ["> | wx", ": low wxa0ne of text", ": bot>wxa1", "      wxa2"]
    );
    assert_eq!(
        streaming[1].0[..4],
        ["> | wx", "      wxa0", "     >wxa1", "      wxa2"]
    );
    assert_eq!(frame[1].1, streaming[1].1);
}

/// A click on an anchored menu selects the entry under it, and one
/// beside the box, on a line of the buffer, is no click on the menu.
#[test]
fn a_click_on_an_ide_menu_over_the_buffer_selects_the_entry_under_it() {
    let mut rl = engine(true, (30, 12));
    set_buffer(&mut rl, "wx\nlower line of text\nthird", 2);
    open(&mut rl, Kind::Ide, 3);
    paint(&mut rl, &CONTINUED);
    paint(&mut rl, &CONTINUED);

    // `wxa2` is on the third row below the cursor's, from column 6.
    click(&mut rl, (7, 3));
    assert!(selected(&rl).is_some_and(|buffer| buffer.starts_with("wxa2\n")));

    // `of` on the second line, right of the box.
    assert_eq!(click(&mut rl, (14, 1)), 2);
    assert!(selected(&rl).is_some_and(|buffer| buffer.starts_with("wxa2\n")));
}

/// Below the last line of the buffer there is nothing to draw the box
/// over, so the two painters draw the same.
#[rstest]
fn an_ide_menu_under_the_last_line_takes_rows_of_its_own(
    #[values(Kind::Ide, Kind::IdeWithBorder, Kind::IdeWithDescription)] kind: Kind,
) {
    let [streaming, frame] = through_both((30, 12), |rl| {
        rl.status_line = Some(Box::new(FixedStatus));
        set_buffer(rl, "upper\nwx", 8);
        open(rl, kind, 3);
        paints_after(rl, &CONTINUED, [ReedlineEvent::MenuNext])
    });

    assert_eq!(frame, streaming);
    assert!(frame[1].0.iter().any(|row| row == "status"));
}

/// The cursor on the last of three lines: the menu opens below the buffer.
#[rstest]
fn a_menu_under_the_last_line_of_a_buffer_draws_the_same_through_both_painters(
    #[values(
        Kind::Columnar,
        Kind::List,
        Kind::Ide,
        Kind::IdeWithBorder,
        Kind::IdeWithDescription,
        Kind::Description
    )]
    kind: Kind,
) {
    let [streaming, frame] = through_both((30, 12), |rl| {
        insert(rl, "first\nsecond\nwx");
        open(rl, kind, 6);
        paints_after(
            rl,
            &CONTINUED,
            std::iter::repeat_n(ReedlineEvent::MenuDown, 5),
        )
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame[0].0[1..3], [": second", ": wx"]);
    assert_eq!(frame[0].1, (4, 2));
}

/// An engine whose prompt is on the last of `height` rows, below what the
/// host printed.
fn at_the_bottom(rl: &mut Reedline, height: u16) {
    let rows = usize::from(height - 1);
    rl.painter
        .host_output_for_test("\r\n".repeat(rows).as_bytes());
    rl.painter.force_prompt_anchored_for_test(height - 1);
}

/// A menu opened with the prompt on the last row: the screen scrolls far
/// enough for the rows the menu needs, and painting again changes
/// nothing. The IDE menu used to move its box on the second paint, by the
/// width of the indicator it had not drawn when it placed the first: a
/// menu that turns visible in its update is told the cursor again, under
/// its own indicator.
///
/// The two painters draw the same but for the description menu, which
/// shows its description only in a frame paint here.
#[rstest]
fn a_menu_opened_on_the_last_row_scrolls_into_view_through_both_painters(
    #[values(
        Kind::Columnar,
        Kind::Ide,
        Kind::IdeWithBorder,
        Kind::IdeWithDescription,
        Kind::Description
    )]
    kind: Kind,
) {
    let [streaming, frame] = through_both((30, 8), |rl| {
        at_the_bottom(rl, 8);
        insert(rl, "wx");
        open(rl, kind, 6);
        [paint(rl, &BARE), paint(rl, &BARE)]
    });

    if matches!(kind, Kind::Description) {
        // The description menu gives its description the rows
        // `Painter::remaining_lines` has left. For the streaming painter
        // those are the rows below the prompt's, none on the last row. A
        // frame paint counts them from the top the prompt is scrolled to.
        assert_eq!(frame[0].0[..3], streaming[0].0[..3]);
        assert_eq!(streaming[0].0[3], "");
        assert_eq!(frame[0].0[3], "about wxa0");
    } else {
        assert_eq!(frame, streaming);
    }
    assert_eq!(frame[0], frame[1]);
    let (rows, cursor) = &frame[0];
    assert!(rows[usize::from(cursor.1)].ends_with("wx"));
    assert_ne!(rows[usize::from(cursor.1) + 1], "");
}

/// The banner of the list menu is wider than these 30 columns and wraps.
/// The menu books a row for it, the terminal uses two, and the streaming
/// painter, which printed the text and let the terminal wrap it, is a row
/// off from then on: the cursor sits a row below the buffer and the next
/// paint leaves a copy of the prompt row above. The frame wraps the row
/// itself and knows the rows it takes.
#[test]
fn only_the_frame_counts_the_rows_a_menu_wraps_onto() {
    let [streaming, frame] = both_painters((30, 8), |rl| {
        at_the_bottom(rl, 8);
        insert(rl, "wx");
        open(rl, Kind::List, 6);
        [paint(rl, &BARE), paint(rl, &BARE)]
    });

    let rows = [
        "",
        "> ? wx",
        "0: >WXA0",
        "1: wxa1",
        "2: wxa2",
        "3: wxb3",
        "Page 1: records 0 - 3  total:",
        "6",
    ];
    assert_eq!(frame[0], (rows.map(String::from).to_vec(), (6, 1)));
    assert_eq!(frame[1], frame[0]);

    assert_eq!(streaming[0].0, rows);
    assert_eq!(streaming[0].1, (6, 2));
    assert_eq!(streaming[1].0[..2], ["> ? wx", "> ? wx"]);
}

/// A buffer of more lines than the screen has rows, with the cursor on
/// its last line. The frame keeps the cursor's row on screen and the menu
/// below it. The streaming painter draws the menu over the cursor's line.
#[rstest]
fn only_the_frame_keeps_the_cursors_line_of_a_tall_buffer_above_a_menu(
    #[values(
        Kind::Columnar,
        Kind::List,
        Kind::Ide,
        Kind::IdeWithBorder,
        Kind::IdeWithDescription,
        Kind::Description
    )]
    kind: Kind,
) {
    let [streaming, frame] = both_painters((30, 5), |rl| {
        insert(rl, "1\n2\n3\n4\n5\n6\nwx");
        paint(rl, &BARE);
        open(rl, kind, 6);
        [paint(rl, &BARE), paint(rl, &BARE)]
    });

    let (rows, cursor) = &frame[0];
    assert_eq!(rows[usize::from(cursor.1)], "wx");
    assert_eq!(cursor.0, 2);
    assert_ne!(rows[usize::from(cursor.1) + 1], "", "no menu below");
    assert_eq!(frame[1], frame[0]);

    assert!(!streaming[0].0.iter().any(|row| row == "wx"));
}

/// Esc closes the menu, and the paint after it leaves none of its rows.
#[rstest]
fn a_closed_menu_leaves_nothing_on_screen_through_both_painters(
    #[values(
        Kind::Columnar,
        Kind::List,
        Kind::Ide,
        Kind::IdeWithBorder,
        Kind::IdeWithDescription,
        Kind::Description
    )]
    kind: Kind,
) {
    let [streaming, frame] = through_both((30, 12), |rl| {
        rl.status_line = Some(Box::new(FixedStatus));
        insert(rl, "wx");
        open(rl, kind, 6);
        paints_after(rl, &BARE, [ReedlineEvent::Esc])
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame[1].0[..3], ["> wx", "status", ""]);
    assert!(frame[1].0[2..].iter().all(String::is_empty));
}

/// Typing narrows the menu to fewer entries and a backspace widens it
/// again: nothing is left of the rows it gave up.
#[rstest]
fn a_menu_that_shrinks_and_grows_draws_the_same_through_both_painters(
    #[values(
        Kind::Columnar,
        Kind::List,
        Kind::Ide,
        Kind::IdeWithBorder,
        Kind::IdeWithDescription,
        Kind::Description
    )]
    kind: Kind,
) {
    let [streaming, frame] = through_both((30, 14), |rl| {
        insert(rl, "wx");
        open(rl, kind, 9);
        // The IDE menu places its box a paint late, see above.
        paint(rl, &BARE);
        paints_after(
            rl,
            &BARE,
            [
                ReedlineEvent::Edit(vec![EditCommand::InsertChar('b')]),
                ReedlineEvent::Edit(vec![EditCommand::Backspace]),
            ],
        )
    });

    assert_eq!(frame, streaming);
    assert!(frame[0].0.concat().contains("wxa0") || frame[0].0.concat().contains("WXA0"));
    assert!(!frame[1].0.concat().to_lowercase().contains("wxa"));
    assert_eq!(frame[2].0, frame[0].0);
}

/// With persistent menus a menu stays open over an emptied buffer.
#[rstest]
fn a_persistent_menu_stays_open_through_both_painters(
    #[values(
        Kind::Columnar,
        Kind::List,
        Kind::Ide,
        Kind::IdeWithBorder,
        Kind::IdeWithDescription,
        Kind::Description
    )]
    kind: Kind,
    #[values(false, true)] persistent: bool,
) {
    let [streaming, frame] = through_both((30, 12), |rl| {
        rl.persistent_menus = persistent;
        insert(rl, "wx");
        open(rl, kind, 6);
        let backspace = || ReedlineEvent::Edit(vec![EditCommand::Backspace]);
        paints_after(rl, &BARE, [backspace(), backspace()])
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame[2].0[1].is_empty(), !persistent);
}

/// A right prompt, colors and OSC 133 while a menu is open: the same
/// screen and the same markers, and the menu's rows follow the mark that
/// says the input started.
#[rstest]
fn a_menu_below_a_right_prompt_and_markers_draws_the_same_through_both_painters(
    #[values(
        Kind::Columnar,
        Kind::List,
        Kind::Ide,
        Kind::IdeWithBorder,
        Kind::IdeWithDescription,
        Kind::Description
    )]
    kind: Kind,
) {
    let [streaming, frame] = through_both((30, 12), |rl| {
        rl.use_ansi_coloring = true;
        rl.painter
            .set_semantic_markers(Some(crate::Osc133Markers::boxed()));
        insert(rl, "wx");
        open(rl, kind, 6);
        let screen = paint_styled(rl, &WITH_RIGHT);
        let marks = crate::painting::semantic_marks(rl.painter.captured_for_test());
        let marks: Vec<String> = crate::painting::without_redraw(marks, rl.painter.paints_frames())
            .into_iter()
            .map(|(mark, _)| mark)
            .collect();
        (screen, marks)
    });

    assert_eq!(frame, streaming);
    assert!(frame.0 .0[0].ends_with("{purple}R"));
    assert_eq!(frame.1, ["133;A;k=i", "133;P;k=r", "133;B"]);
}

/// Enter with a menu open takes the selected entry into the buffer and
/// closes the menu.
#[rstest]
fn accepting_an_entry_of_a_menu_completes_the_buffer_through_both_painters(
    #[values(
        Kind::Columnar,
        Kind::Ide,
        Kind::IdeWithBorder,
        Kind::IdeWithDescription
    )]
    kind: Kind,
) {
    let [streaming, frame] = through_both((30, 12), |rl| {
        insert(rl, "wx");
        open(rl, kind, 6);
        let screens = paints_after(rl, &BARE, [ReedlineEvent::MenuNext, ReedlineEvent::Enter]);
        (screens, rl.editor.get_buffer().to_owned())
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.1, "wxa1");
    assert_eq!(frame.0[2].0[..2], ["> wxa1", ""]);
}

// Clicks on a menu. Through the frame a click finds the menu's area, and
// the menu says which entry is on that row and column of it, as it does
// for the streaming painter's layout.

/// The value the open menu has selected.
fn selected(rl: &Reedline) -> Option<String> {
    let menu = rl.menus.iter().find(|menu| menu.is_active())?;
    // On a copy of the buffer: the entry replaces the word it completes.
    let mut editor = Editor::default();
    editor.set_buffer(
        rl.editor.get_buffer().to_owned(),
        UndoBehavior::CreateUndoPoint,
    );
    editor.edit_buffer(
        |buffer| buffer.set_insertion_point(rl.editor.insertion_point()),
        UndoBehavior::MoveCursor,
    );
    menu.replace_in_buffer(&mut editor);
    Some(editor.get_buffer().to_owned())
}

/// Open a menu of `kind` over six suggestions for `wx`, paint it, click
/// `at`, and return the value selected after the click with the byte the
/// cursor is on, through each painter.
fn click_on_menu(kind: Kind, size: (u16, u16), at: (u16, u16)) -> [(Option<String>, usize); 2] {
    through_both(size, |rl| {
        insert(rl, "wx");
        open(rl, kind, 6);
        // Twice, since the IDE menu places its box a paint late.
        paint(rl, &BARE);
        paint(rl, &BARE);
        let cursor = click(rl, at);
        (selected(rl), cursor)
    })
}

/// A click on an entry selects it, whichever painter drew the menu. Each
/// position is that of `wxa2` or `wxb3` as the menu draws it on 30 columns
/// below `> | wx`.
#[rstest]
#[case::columnar_second_row(Kind::Columnar, (1, 2), "wxa2")]
#[case::columnar_second_column(Kind::Columnar, (7, 2), "wxb3")]
#[case::list(Kind::List, (4, 3), "wxa2")]
#[case::ide(Kind::Ide, (7, 3), "wxa2")]
#[case::ide_with_a_border(Kind::IdeWithBorder, (7, 4), "wxa2")]
#[case::ide_with_a_description(Kind::IdeWithDescription, (7, 3), "wxa2")]
#[case::description(Kind::Description, (1, 2), "wxa2")]
fn a_click_on_an_entry_of_a_menu_selects_it_through_both_painters(
    #[case] kind: Kind,
    #[case] at: (u16, u16),
    #[case] expected: &str,
) {
    let [streaming, frame] = click_on_menu(kind, (30, 12), at);

    assert_eq!(frame, streaming);
    let (value, cursor) = frame;
    assert!(
        value
            .as_deref()
            .is_some_and(|value| value.ends_with(expected)),
        "selected {value:?}"
    );
    assert_eq!(cursor, 2, "the click moved the cursor");
}

/// A click on a part of a menu that is no entry leaves the selection on the
/// first one: the indentation before the IDE menu's box, its border, the
/// blank end of a row, the description, the banner of the list menu.
#[rstest]
#[case::the_indentation_of_the_ide_menu(Kind::Ide, (0, 2))]
#[case::right_of_the_ide_menu(Kind::Ide, (20, 2))]
#[case::the_top_border(Kind::IdeWithBorder, (7, 1))]
#[case::the_left_border(Kind::IdeWithBorder, (5, 3))]
#[case::the_bottom_border(Kind::IdeWithBorder, (7, 8))]
#[case::the_description_of_the_ide_menu(Kind::IdeWithDescription, (14, 2))]
#[case::right_of_the_columnar_menu(Kind::Columnar, (25, 2))]
#[case::the_description_of_the_description_menu(Kind::Description, (1, 3))]
#[case::the_banner_of_the_list_menu(Kind::List, (4, 5))]
fn a_click_on_the_padding_or_the_border_of_a_menu_selects_nothing(
    #[case] kind: Kind,
    #[case] at: (u16, u16),
) {
    let [streaming, frame] = click_on_menu(kind, (30, 12), at);

    assert_eq!(frame, streaming);
    let (value, cursor) = frame;
    assert!(
        value
            .as_deref()
            .is_some_and(|value| value.ends_with("wxa0")),
        "selected {value:?}"
    );
    assert_eq!(cursor, 2);
}

/// While a menu is open a click on the buffer, on the prompt or below the
/// menu moves no cursor and selects nothing.
#[rstest]
#[case::the_buffer((4, 0))]
#[case::past_the_end_of_the_buffer((20, 0))]
#[case::the_prompt((0, 0))]
#[case::below_the_menu((0, 9))]
fn a_click_beside_an_open_menu_does_nothing_through_both_painters(#[case] at: (u16, u16)) {
    let [streaming, frame] = click_on_menu(Kind::Columnar, (30, 12), at);

    assert_eq!(frame, streaming);
    assert_eq!(frame, (Some("wxa0".to_owned()), 2));
}

/// The row of a click counts from the first row of the menu, below the
/// status line and the footer drawn above it.
#[test]
fn a_click_on_a_menu_below_a_status_line_selects_the_entry_under_it() {
    let [streaming, frame] = through_both((30, 12), |rl| {
        rl.status_line = Some(Box::new(FixedStatus));
        insert(rl, "wx");
        open(rl, Kind::Columnar, 6);
        let (rows, _) = paint(rl, &FOOTED);
        assert_eq!(rows[1..4], ["status", "footer", ">WXA0 wxa1"]);
        click(rl, (7, 4));
        selected(rl)
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.as_deref(), Some("wxb3"));
}

/// A menu that scrolled answers for the entries it shows now.
#[test]
fn a_click_on_a_menu_that_scrolled_selects_the_entry_shown() {
    let [streaming, frame] = through_both((30, 6), |rl| {
        insert(rl, "wx");
        open(rl, Kind::Columnar, 40);
        // A menu takes an event with the paint after it, so one at a time.
        let screens = paints_after(rl, &BARE, std::iter::repeat_n(ReedlineEvent::MenuDown, 8));
        let rows = &screens[8].0;
        click(rl, (1, 1));
        (rows[1].clone(), selected(rl))
    });

    assert_eq!(frame, streaming);
    let (first_row, value) = frame;
    let value = value.expect("a selection");
    assert!(first_row.to_lowercase().starts_with(&value), "{first_row}");
}

/// A click after a frame paint with a menu must not go through a snapshot
/// the streaming painter left, and one after a streaming paint not through
/// the frame before it: the menu moved a row between the two paints, and
/// each click finds the entry that is under it now.
#[rstest]
#[case::a_frame_paint_after_a_streaming_one(false, true)]
#[case::a_streaming_paint_after_a_frame_one(true, false)]
fn a_click_on_a_menu_maps_through_the_paint_on_screen(#[case] first: bool, #[case] second: bool) {
    let mut rl = engine(first, (30, 12));
    insert(&mut rl, "wx");
    open(&mut rl, Kind::Columnar, 6);
    paint(&mut rl, &BARE);

    rl.painter.set_paints_frames(second);
    rl.status_line = Some(Box::new(FixedStatus));
    let (rows, _) = paint(&mut rl, &BARE);
    assert_eq!(rows[1..3], ["status", ">WXA0 wxa1"]);
    assert_eq!(painted_a_frame(&rl), second);
    assert_eq!(rl.last_render_snapshot.is_some(), !second);

    click(&mut rl, (7, 2));
    assert_eq!(selected(&rl).as_deref(), Some("wxa1"));
}

// The numbers a menu sizes itself from. Before a paint the engine tells the
// menu where the cursor is, and the menu asks the painter how many rows it
// has. With the frame painter on, both come from the frame of that paint,
// so the menu is told about the area it is then drawn in. The streaming
// painter answers from estimates, pinned here where they are off.

/// The column `text` starts on in the first row of `rows` that has it.
fn column_of(rows: &[String], text: &str) -> Option<usize> {
    rows.iter().find_map(|row| row.find(text))
}

/// A menu of 20 rows below a buffer of three lines, on eight rows of
/// screen: five are left for the menu. The streaming painter tells the
/// menu what is left below the prompt's one row, seven, so the menu does
/// not scroll until the selection is two rows past the last one drawn.
/// Told by the frame, it scrolls with the selection.
#[test]
fn only_the_frame_tells_a_menu_the_rows_left_below_a_buffer_of_several_lines() {
    let [streaming, frame] = through_both((30, 8), |rl| {
        insert(rl, "first\nsecond\nwx");
        open(rl, Kind::Columnar, 40);
        let mut screens = paints_after(rl, &BARE, std::iter::repeat_n(ReedlineEvent::MenuDown, 6));
        screens.remove(6).0
    });

    assert_eq!(
        frame,
        [
            "> | first",
            "second",
            "wx",
            "wxa4   wxa5",
            "wxa6   wxb7",
            "wxa8   wxa9",
            "wxa10  wxb11",
            ">WXA12 wxa13"
        ]
    );
    assert_eq!(streaming[..3], frame[..3]);
    assert_eq!(streaming[3], "wxa0   wxa1");
    assert!(!streaming.concat().contains(">WXA12"), "{streaming:?}");
}

/// The same below one line that wraps onto three rows.
#[test]
fn only_the_frame_tells_a_menu_the_rows_left_below_a_line_that_wraps() {
    let [streaming, frame] = through_both((10, 8), |rl| {
        insert(rl, "echo 123456789012345 wx");
        open(rl, Kind::Columnar, 40);
        let mut screens = paints_after(rl, &BARE, std::iter::repeat_n(ReedlineEvent::MenuDown, 5));
        screens.remove(5).0
    });

    assert_eq!(frame[..3], ["> | echo 1", "2345678901", "2345 wx"]);
    assert_eq!(frame[7], ">WXA5");
    assert_eq!(streaming[..3], frame[..3]);
    assert!(!streaming.concat().contains(">WXA5"), "{streaming:?}");
}

/// The IDE menu says it needs every row it has. Taken at its word, one
/// with more entries than the screen has rows would push the rows of a
/// wrapped line above the cursor off the screen while it is open. A menu's
/// say ends at half the screen, so the line stays and the menu takes the
/// rows below it, as through the streaming painter.
#[test]
fn a_long_ide_menu_leaves_the_wrapped_line_above_it_on_screen() {
    let [streaming, frame] = through_both((10, 8), |rl| {
        insert(rl, "echo 123456789012345 wx");
        open(rl, Kind::Ide, 40);
        paint(rl, &BARE);
        paint(rl, &BARE)
    });

    assert_eq!(
        frame.0[..4],
        ["> | echo 1", "2345678901", "2345 wx", "    >wxa0"]
    );
    assert_eq!(frame.1, (7, 2));
    assert_eq!(frame, streaming);
}

/// Only where the line being edited leaves a menu less than half the
/// screen do its top rows go, and then just enough of them.
#[test]
fn a_long_ide_menu_takes_half_the_screen_from_a_line_that_fills_it() {
    let [_, (rows, cursor)] = through_both((10, 8), |rl| {
        insert(rl, "echo 123456789012345678901234567890123456789012345 wx");
        open(rl, Kind::Ide, 40);
        paint(rl, &BARE);
        paint(rl, &BARE)
    });

    // Six rows of buffer, the cursor on the last: two go, four stay above
    // four rows of the menu.
    assert_eq!(
        rows[..5],
        [
            "2345678901",
            "2345678901",
            "2345678901",
            "2345 wx",
            "    >wxa0"
        ]
    );
    assert_eq!(cursor.1, 3);
    assert_eq!(rows.len(), 8);
    assert!(rows[7].trim_start().starts_with("wx"), "{rows:?}");
}

/// The IDE menu hangs its box under the cursor, from the column it is told
/// the cursor is on. A tab before the cursor: the streaming painter's
/// estimate gives the tab no width, and the box lands left of the word.
/// The frame's column is the one the cursor is drawn on.
#[test]
fn only_the_frame_tells_the_ide_menu_the_column_of_a_cursor_after_a_tab() {
    let [streaming, frame] = through_both((40, 8), |rl| {
        insert(rl, "a\twx");
        open(rl, Kind::Ide, 3);
        paint(rl, &BARE);
        paint(rl, &BARE)
    });

    let (rows, cursor) = &frame;
    assert_eq!(rows[0], "> | a   wx");
    assert_eq!(*cursor, (10, 0));
    assert_eq!(column_of(&rows[1..], "wxa0"), Some(10));

    // The test screen shows no cell for the columns a tab skipped.
    assert_eq!(streaming.0[0], "> | awx");
    assert_eq!(column_of(&streaming.0[1..], "wxa0"), Some(7));
}

/// A prompt whose last line is the indicator alone, after a newline: the
/// cursor's column is counted on that line by both.
#[test]
fn the_ide_menu_hangs_under_the_cursor_below_a_prompt_of_two_rows() {
    struct TwoRows;
    impl Prompt for TwoRows {
        fn render_prompt_left(&self) -> Cow<'_, str> {
            "~/some/dir\n".into()
        }
        fn render_prompt_right(&self) -> Cow<'_, str> {
            "".into()
        }
        fn render_prompt_indicator(&self, _prompt_mode: PromptEditMode) -> Cow<'_, str> {
            "> ".into()
        }
        fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
            "".into()
        }
        fn render_prompt_history_search_indicator(
            &self,
            _history_search: PromptHistorySearch,
        ) -> Cow<'_, str> {
            "".into()
        }
    }

    let [streaming, frame] = through_both((40, 8), |rl| {
        insert(rl, "ls wx");
        open(rl, Kind::Ide, 3);
        rl.repaint(&TwoRows).expect("repaint failed");
        rl.repaint(&TwoRows).expect("repaint failed");
        rl.painter.screen_rows_for_test()
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame[..2], ["~/some/dir", "| ls wx"]);
    assert_eq!(column_of(&frame[2..], "wxa0"), Some(7));
}

/// A status line with the cursor on the first of three lines. The menu
/// covers the two lines below, so the status line has room under the
/// cursor's row. The streaming painter measures the room with those lines
/// counted, finds none on six rows and draws no status line.
#[test]
fn only_the_frame_measures_the_room_for_a_status_line_without_the_lines_a_menu_covers() {
    let [streaming, frame] = through_both((30, 6), |rl| {
        rl.status_line = Some(Box::new(FixedStatus));
        set_buffer(rl, "wx\nlower\nthird", 2);
        open(rl, Kind::Columnar, 6);
        paint(rl, &BARE).0
    });

    assert_eq!(
        frame,
        [
            "> | wx",
            "status",
            ">WXA0 wxa1",
            "wxa2  wxb3",
            "wxa4  wxa5",
            ""
        ]
    );
    assert_eq!(
        streaming,
        ["> | wx", ">WXA0 wxa1", "wxa2  wxb3", "wxa4  wxa5", "", ""]
    );
}

/// A buffer that fills the screen leaves a menu the rows the layout keeps
/// for it: its minimum, up to half the screen. The menu is told that
/// number before it sizes itself, so the entries scroll when the
/// selection moves down, and the selected one stays on the rows drawn.
#[rstest]
fn the_selection_stays_on_the_rows_drawn_below_a_buffer_that_fills_the_screen(
    #[values(Kind::Columnar, Kind::Ide, Kind::IdeWithBorder)] kind: Kind,
) {
    let mut rl = engine(true, (30, 10));
    insert(&mut rl, "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\nwx");
    paint(&mut rl, &BARE);
    open(&mut rl, kind, 16);
    let next = std::iter::repeat_n(ReedlineEvent::MenuNext, 9);

    for (step, (rows, cursor)) in paints_after(&mut rl, &BARE, next).iter().enumerate() {
        let menu = &rows[usize::from(cursor.1) + 1..];
        assert!(
            menu.iter().any(|row| row.contains('>')),
            "no selection after {step} steps: {rows:#?}"
        );
    }
}
