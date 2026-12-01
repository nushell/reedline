//! The frame painter against the streaming one through the whole engine:
//! the buffer highlighted, selected and rendered as `buffer_paint` renders
//! it, painted on a test screen. While the frame painter replaces the
//! streaming one, both must leave the same screen, so these assert on what
//! the screen shows, never on the bytes emitted.

use super::*;
use pretty_assertions::assert_eq;
use std::borrow::Cow;

/// A prompt of fixed strings: `> `, no indicator, and `: ` after each
/// newline of the buffer.
struct Fixed;

impl Prompt for Fixed {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        "> ".into()
    }

    fn render_prompt_right(&self) -> Cow<'_, str> {
        "".into()
    }

    fn render_prompt_indicator(&self, _prompt_mode: PromptEditMode) -> Cow<'_, str> {
        "".into()
    }

    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        ": ".into()
    }

    fn render_prompt_history_search_indicator(
        &self,
        _history_search: PromptHistorySearch,
    ) -> Cow<'_, str> {
        "? ".into()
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

/// Repaint and return what the screen shows: its rows and the cursor.
fn paint(rl: &mut Reedline) -> (Vec<String>, (u16, u16)) {
    rl.repaint(&Fixed).expect("repaint failed");
    (
        rl.painter.screen_rows_for_test(),
        rl.painter.screen_cursor_for_test(),
    )
}

/// A control character shows as its caret form through either painter, and
/// the cursor after it sits where the two columns of that form put it.
#[test]
fn a_control_character_draws_as_its_caret_form_through_both_painters() {
    let [streaming, frame] = both_painters((20, 6), |rl| {
        insert(rl, "a\x01b\n\x1b[2Kc");
        paint(rl)
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0[..2], ["> a^Ab", ": ^[[2Kc"]);
    assert_eq!(frame.1, (8, 1));
}

/// A selection over a newline shows on a blank at the end of the line. The
/// blank takes a column, which the cursor of a line that fills the screen
/// width tells: it pushes the row over.
#[rstest::rstest]
#[case::plain(false)]
#[case::colored(true)]
fn a_selected_newline_takes_its_blank_through_both_painters(#[case] colors: bool) {
    let [streaming, frame] = both_painters((6, 6), |rl| {
        rl.use_ansi_coloring = colors;
        insert(rl, "abcd\nef");
        rl.run_edit_commands(&[EditCommand::SelectAll]);
        paint(rl)
    });

    assert_eq!(frame, streaming);
}
