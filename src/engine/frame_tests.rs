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
use crate::{ColumnarMenu, DefaultCompleter, MenuBuilder, StyledText};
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

/// Open a completion menu on the buffer, which has to start with `wx`. The
/// frame cannot draw a menu yet, so the paints that follow fall back to the
/// streaming painter.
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

/// A paint the frame cannot draw goes through the streaming painter, and a
/// click after it has to map through that paint, not through the frame of
/// the one before. Under an open menu a click on the buffer does nothing,
/// where the frame before had the end of its first line.
#[test]
fn a_click_after_a_paint_that_fell_back_maps_through_the_streaming_layout() {
    let [streaming, frame] = both_painters((20, 6), |rl| {
        set_buffer(rl, "ab\ncd", 0);
        paint(rl, &BARE);
        set_buffer(rl, "wxyz", 0);
        open_menu(rl);
        paint(rl, &BARE);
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
        paint(rl, &BARE);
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
    paint(&mut rl, &BARE);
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
/// colored or not: see [`crate::painting::semantic_marks`].
fn marks_through_both(colors: bool, run: impl Fn(&mut Reedline)) -> [Vec<(String, String)>; 2] {
    both_painters((20, 6), |rl| {
        rl.use_ansi_coloring = colors;
        rl.painter
            .set_semantic_markers(Some(crate::Osc133Markers::boxed()));
        run(rl);
        assert_eq!(painted_a_frame(rl), rl.painter.paints_frames());
        crate::painting::semantic_marks(rl.painter.captured_for_test())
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
/// the screen, the cursor and the markers the streaming painter does.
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

    assert_eq!(frame.2, streaming.2);
    let full_starts = frame
        .2
        .iter()
        .filter(|(mark, _)| mark.starts_with("133;A;k=i"))
        .count();
    assert_eq!(full_starts, 1);
    assert_eq!(
        frame.2[frame.2.len() - 5..],
        marks(&[
            ("133;P;k=i", "> "),
            ("133;P;k=r", "R"),
            ("133;B", "ab"),
            ("133;A;k=s;click_events=1", ""),
            ("133;B", "cd"),
        ])[..]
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
/// screen, and the frame skips it with that row. The streaming painter
/// prints the whole line and lets the terminal scroll.
#[test]
fn only_the_streaming_painter_keeps_the_style_of_a_highlighted_line_that_starts_above_the_screen() {
    let line = "ab0123456789abcdefghijklmnopqrstuvwxy";
    let [streaming, frame] = styles_through_both((10, 3), &[2], line, line.len());

    assert_eq!(
        streaming,
        [
            "{blue on white}6789abcdef",
            "{blue on white}ghijklmnop",
            "{blue on white}qrstuvwxy"
        ]
    );
    assert_eq!(frame, ["6789abcdef", "ghijklmnop", "qrstuvwxy"]);
}
