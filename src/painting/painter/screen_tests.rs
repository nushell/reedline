//! Painter tests asserting on what reaches the screen, through
//! [`TestScreen`], rather than on the bytes the painter emits.

use super::frame::IDLE_BEFORE_SCREEN_CHECK;
use super::*;
use crate::painting::test_screen::TestScreen;
use crate::PromptHistorySearch;
use pretty_assertions::assert_eq;
use std::borrow::Cow;

/// A prompt drawing fixed strings. Lines are built through
/// [`PromptLines::new`] from it, as the engine builds them, so a new field on
/// `PromptLines` does not reach these tests.
#[derive(Default)]
struct FixedPrompt {
    left: &'static str,
    indicator: &'static str,
    right: &'static str,
    right_on_last_line: bool,
    multiline: &'static str,
}

impl FixedPrompt {
    fn new(left: &'static str, indicator: &'static str) -> Self {
        Self {
            left,
            indicator,
            ..Self::default()
        }
    }

    fn with_multiline(mut self, indicator: &'static str) -> Self {
        self.multiline = indicator;
        self
    }

    fn with_right(mut self, right: &'static str, on_last_line: bool) -> Self {
        self.right = right;
        self.right_on_last_line = on_last_line;
        self
    }
}

impl Prompt for FixedPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        self.left.into()
    }

    fn render_prompt_right(&self) -> Cow<'_, str> {
        self.right.into()
    }

    fn render_prompt_indicator(&self, _prompt_mode: PromptEditMode) -> Cow<'_, str> {
        self.indicator.into()
    }

    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        self.multiline.into()
    }

    fn render_prompt_history_search_indicator(
        &self,
        _history_search: PromptHistorySearch,
    ) -> Cow<'_, str> {
        "".into()
    }

    fn right_prompt_on_last_line(&self) -> bool {
        self.right_on_last_line
    }
}

/// A painter wired to a [`TestScreen`] of the same size, with its prompt
/// anchored on `anchor_row` as if `initialize_prompt_position` had measured it.
///
/// `screen` shows everything the painter emitted. The painter's cursor
/// queries are answered by the [`W::screen`] writer, which has seen only what
/// was flushed, as a real terminal would have.
struct Session {
    painter: Painter,
    screen: TestScreen,
}

impl Session {
    fn new(width: u16, height: u16, anchor_row: u16) -> Self {
        let mut painter = Painter::new(W::screen(width, height));
        painter.terminal_size = (width, height);
        // Pinned rather than read from `TERM`, which differs between a
        // developer's shell and CI, as is whether it reflows.
        painter.term_is_dumb = false;
        painter.term_reflows = true;
        painter.prompt_start_row.mark_verified(anchor_row);
        Self {
            painter,
            screen: TestScreen::new(width, height),
        }
    }

    /// As [`Session::new`], with `output` already on screen above the anchor,
    /// left there by the host before the prompt.
    fn after_output(width: u16, height: u16, output: &[&str]) -> Self {
        let rows = u16::try_from(output.len()).expect("a test prints a few rows");
        let mut session = Self::new(width, height, rows);
        for line in output {
            session.host_output(line.as_bytes());
            session.host_output(b"\r\n");
        }
        session
    }

    /// Bytes the host writes to the terminal itself, past the painter, as an
    /// idle callback or a command run between prompts does.
    fn host_output(&mut self, bytes: &[u8]) {
        self.screen.feed(bytes);
        self.painter.stdout.terminal_screen().feed(bytes);
    }

    /// Paint `prompt` with the cursor between `before` and `after`.
    fn paint(&mut self, prompt: &FixedPrompt, before: &str, after: &str) {
        let lines = Self::lines(prompt, before, after);
        self.painter
            .repaint_buffer(prompt, &lines, PromptEditMode::Default, None, false, &None)
            .expect("repaint_buffer failed");
        self.screen.sync(self.painter.stdout.captured());
    }

    /// As [`Session::paint`], with a hint, a status line and a menu.
    fn paint_with(
        &mut self,
        prompt: &FixedPrompt,
        before: &str,
        hint: &str,
        status: &str,
        menu: Option<&ReedlineMenu>,
    ) {
        self.paint_with_footer(prompt, before, hint, status, "", menu, false);
    }

    /// As [`Session::paint_with`], with a prompt footer below the status line,
    /// and SGR kept and emitted while `use_ansi_coloring`.
    #[allow(clippy::too_many_arguments)]
    fn paint_with_footer(
        &mut self,
        prompt: &FixedPrompt,
        before: &str,
        hint: &str,
        status: &str,
        footer: &str,
        menu: Option<&ReedlineMenu>,
        use_ansi_coloring: bool,
    ) {
        let lines = PromptLines::new(prompt, PromptEditMode::Default, None, before, "", hint)
            .with_status(status, use_ansi_coloring)
            .with_footer(footer, use_ansi_coloring);
        super::tests::reserve_status(&mut self.painter, &lines);
        self.painter
            .repaint_buffer(
                prompt,
                &lines,
                PromptEditMode::Default,
                menu,
                use_ansi_coloring,
                &None,
            )
            .expect("repaint_buffer failed");
        self.screen.sync(self.painter.stdout.captured());
    }

    /// The lines [`Session::paint`] paints for the same arguments.
    fn lines<'p>(prompt: &'p FixedPrompt, before: &'p str, after: &'p str) -> PromptLines<'p> {
        PromptLines::new(prompt, PromptEditMode::Default, None, before, after, "")
    }

    /// The buffer offset the painter maps a click on `(column, row)` to, from
    /// the layout of the last paint, which must have had the same arguments.
    fn click(
        &self,
        prompt: &FixedPrompt,
        before: &str,
        after: &str,
        column: u16,
        row: u16,
    ) -> Option<usize> {
        let lines = Self::lines(prompt, before, after);
        let layout = self.painter.last_layout.as_ref().expect("painted before");
        let snapshot = self
            .painter
            .render_snapshot(&lines, None, before, after, layout);
        self.painter.screen_to_buffer_offset(&snapshot, column, row)
    }

    /// Commit `messages` above the prompt block, as the external printer
    /// does. The engine repaints right after; a test does that with
    /// [`Session::paint`].
    fn commit(&mut self, messages: &[&str]) {
        self.painter
            .print_external_message(messages.iter().map(|m| (*m).to_owned()).collect())
            .expect("print_external_message failed");
        self.screen.sync(self.painter.stdout.captured());
    }

    /// Visible rows and scrollback together, oldest first, trailing blank
    /// rows dropped: everything the user can still scroll back to.
    fn history(&mut self) -> Vec<String> {
        let mut rows = self.screen.scrollback_rows();
        rows.extend(self.screen.rows());
        while rows.last().is_some_and(String::is_empty) {
            rows.pop();
        }
        rows
    }
}

#[test]
fn paints_below_the_host_output_without_touching_it() {
    let mut session = Session::after_output(20, 6, &["out1", "out2"]);

    session.paint(&FixedPrompt::new("> ", ""), "hello", "");

    assert_eq!(session.screen.row(0), "out1");
    assert_eq!(session.screen.row(1), "out2");
    assert_eq!(session.screen.row(2), "> hello");
    assert_eq!(session.screen.cursor(), (7, 2));
    assert!(session.screen.cursor_visible());
    assert_eq!(session.screen.scrolled(), 0);
}

#[test]
fn cursor_sits_between_the_text_before_and_after_it() {
    let mut session = Session::new(20, 6, 1);

    session.paint(&FixedPrompt::new("> ", ""), "hel", "lo");

    assert_eq!(session.screen.row(1), "> hello");
    assert_eq!(session.screen.cursor(), (5, 1));
}

#[test]
fn repaint_draws_over_the_previous_frame() {
    let mut session = Session::new(20, 6, 1);
    let prompt = FixedPrompt::new("> ", "");

    session.paint(&prompt, "a longer line", "");
    session.paint(&prompt, "short", "");

    assert_eq!(session.screen.row(1), "> short");
    assert_eq!(session.screen.row(2), "");
    assert_eq!(session.screen.scrolled(), 0);
}

// #1141: text ending exactly on the margin leaves the terminal's wrap pending,
// and terminals disagree about restoring that state. The cursor belongs on the
// next row's home column, placed there absolutely.
#[test]
fn text_filling_the_width_puts_the_cursor_on_the_next_row() {
    let mut session = Session::new(10, 6, 1);

    session.paint(&FixedPrompt::new("> ", ""), "abcdefgh", "");

    assert_eq!(session.screen.row(1), "> abcdefgh");
    assert_eq!(session.screen.cursor(), (0, 2));
}

#[test]
fn right_prompt_on_last_line_of_a_multiline_prompt() {
    let mut session = Session::new(20, 6, 1);
    let prompt = FixedPrompt::new("abc\n", "> ").with_right("R", true);

    session.paint(&prompt, "hi", "");

    assert_eq!(session.screen.row(1), "abc");
    assert_eq!(session.screen.row(2), format!("> hi{}R", " ".repeat(15)));
    assert_eq!(session.screen.cursor(), (4, 2));
}

// The commit starts where the painter says the block starts, erases from
// there, and prints the messages in its place, so nothing of the old block
// survives under them.
#[test]
fn external_messages_replace_the_block_at_the_anchor() {
    let mut session = Session::new(20, 10, 5);

    session.paint(&FixedPrompt::new("> ", ""), "old", "");
    session.commit(&["one", "two"]);

    assert_eq!(session.screen.rows()[4..8], ["", "one", "two", ""]);
    assert_eq!(
        session.painter.prompt_start_row,
        PromptStartRow::Verified(7)
    );
}

// The case from a real terminal: a left prompt long enough that the first row
// wraps, and a message landing mid-edit. The old path moved up from the cursor
// by a byte count and left a copy of the prompt row above each batch. The
// message commits above the block, and exactly one prompt is drawn under it.
#[test]
fn external_messages_commit_above_the_prompt_and_leave_nothing_behind() {
    let mut session = Session::new(20, 6, 0);
    let prompt = FixedPrompt::new("~/project>", "");

    session.paint(&prompt, "some things!", "");
    session.commit(&["msg"]);
    session.paint(&prompt, "some things!", "");

    // The prompt and buffer wrap at 20 columns onto a second row.
    assert_eq!(
        session.screen.rows()[..4],
        ["msg", "~/project>some thing", "s!", ""]
    );
    assert_eq!(
        session.painter.prompt_start_row,
        PromptStartRow::Verified(1)
    );
}

// An idle callback had the tty and scrolled the prompt up, leaving the cursor
// on its new row. Messages arriving next start where the repaint will find
// the block, so the scrolled copy is replaced, not left above them.
#[test]
fn external_messages_after_an_idle_callback_scrolled_the_prompt() {
    let mut session = Session::new(20, 10, 5);
    let prompt = FixedPrompt::new("> ", "");
    session.paint(&prompt, "abc", "");

    // Three rows up, the cursor on the prompt's row 2.
    session.host_output(b"\x1b[3S\x1b[3;1H");
    // What the engine does after every idle callback.
    session.painter.invalidate_prompt_start_row();
    session.commit(&["msg"]);
    session.paint(&prompt, "abc", "");

    assert_eq!(session.screen.rows()[..5], ["", "", "msg", "> abc", ""]);
    assert_eq!(
        session.painter.prompt_start_row,
        PromptStartRow::Verified(3)
    );
}

// A message wider than the screen takes the rows it wraps onto, and the
// prompt goes below all of them.
#[test]
fn a_wrapped_external_message_pushes_the_prompt_below_its_rows() {
    let mut session = Session::new(20, 6, 2);
    let prompt = FixedPrompt::new("> ", "");

    session.paint(&prompt, "", "");
    session.commit(&[&"x".repeat(30)]);
    session.paint(&prompt, "", "");

    assert_eq!(session.screen.row(2), "x".repeat(20));
    assert_eq!(session.screen.row(3), "x".repeat(10));
    assert_eq!(session.screen.row(4), ">");
    assert_eq!(
        session.painter.prompt_start_row,
        PromptStartRow::Verified(4)
    );
}

// A message holding newlines, as a custom `ExternalOutput` may hand over,
// prints one row per line from the left edge, with no extra row for a
// trailing newline or a `\r` left in the text.
#[test]
fn a_multi_line_external_message_prints_each_line_from_the_left() {
    let mut session = Session::new(20, 8, 1);
    let prompt = FixedPrompt::new("> ", "");

    session.paint(&prompt, "", "");
    session.commit(&["aaa\nbbb", "ccc\r\nddd\n"]);
    session.paint(&prompt, "", "");

    assert_eq!(
        session.screen.rows()[1..6],
        ["aaa", "bbb", "ccc", "ddd", ">"]
    );
    assert_eq!(
        session.painter.prompt_start_row,
        PromptStartRow::Verified(5)
    );
}

// Messages arriving at the bottom of the screen scroll the earlier ones into
// history in order, and the prompt never does.
#[test]
fn external_messages_at_the_bottom_scroll_into_history_in_order() {
    let mut session = Session::new(20, 4, 1);
    session.painter.bottom_confirmed_at = Some(4);
    let prompt = FixedPrompt::new("> ", "");

    session.paint(&prompt, "", "");
    for msg in ["m1", "m2", "m3", "m4", "m5"] {
        session.commit(&[msg]);
        session.paint(&prompt, "", "");
    }

    assert_eq!(session.history(), ["", "m1", "m2", "m3", "m4", "m5", ">"]);
}

// As above with the indicator folded into the left prompt. The row math
// counts rows with `str::lines()`, which yields no row after a trailing
// newline, so the prompt reads as one row: the right prompt lands a row too
// high, and the cursor column and buffer start the painter derives (used for
// menu placement and click mapping) are measured from `abc`, not the empty
// row the buffer is on.
#[test]
#[ignore = "row math reads a trailing newline as no row"]
fn right_prompt_on_last_line_after_a_prompt_ending_in_newline() {
    let mut session = Session::new(20, 6, 1);
    let prompt = FixedPrompt::new("abc\n", "").with_right("R", true);

    session.paint(&prompt, "hi", "");

    assert_eq!(session.screen.row(1), "abc");
    assert_eq!(session.screen.row(2), format!("hi{}R", " ".repeat(17)));
    assert_eq!(session.screen.cursor(), (2, 2));
    let painter_column = Session::lines(&prompt, "hi", "").cursor_pos(20).0;
    assert_eq!(painter_column, session.screen.cursor().0);
    // The `i` on screen.
    assert_eq!(session.click(&prompt, "hi", "", 1, 2), Some(1));
}

// A large buffer is cut at the newline it ends with, and the cursor goes to
// the start of the row the cut is on. That is the column of the empty line
// the cursor is really on, a row further down, and it is what was drawn while
// the buffer still came with a `\r` before each of its newlines.
#[rstest::rstest]
#[case::ends_in_a_newline("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\n")]
#[case::ends_in_a_crlf("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\r\n")]
fn large_buffer_ending_in_a_line_break_leaves_the_cursor_at_column_zero(#[case] buffer: &str) {
    let mut session = Session::new(20, 5, 0);
    let prompt = FixedPrompt::new("> ", "");

    session.paint(&prompt, buffer, "");

    assert!(session.painter.large_buffer);
    assert_eq!(session.screen.cursor().0, 0);
}

// A buffer taller than the screen is drawn as a viewport onto its tail. Which
// rows scroll off is decided by `compute_layout` counting `str::lines()`, so a
// single line wrapping past the bottom reads as fitting: the paint emits one
// row too many and the terminal scrolls, on every paint.
#[test]
#[ignore = "compute_layout counts logical lines, not wrapped rows"]
fn large_buffer_of_one_wrapped_line_stays_on_screen() {
    let mut session = Session::new(80, 5, 0);
    let prompt = FixedPrompt::new("> ", "");
    let buffer = "x".repeat(400);

    session.paint(&prompt, &buffer, "");
    let scrolled_by_first_paint = session.screen.scrolled();
    session.paint(&prompt, &buffer, "");

    // The first paint may scroll to make room; a repaint of the same buffer
    // has nothing new to make room for.
    assert_eq!(session.screen.scrolled(), scrolled_by_first_paint);
    for row in 0..4 {
        assert_eq!(session.screen.row(row), "x".repeat(80));
    }
    assert_eq!(session.screen.row(4), "xx");
    assert_eq!(session.screen.cursor(), (2, 4));
}

// An empty indicator still shares the prompt's last row with the buffer's
// first line. Counted as no row at all, the viewport started one row early:
// the paint emitted a row too many and the terminal scrolled, on every paint.
#[rstest::rstest]
#[case::no_indicator("> ", "")]
#[case::an_indicator("", "> ")]
fn large_buffer_stays_on_screen_whatever_the_indicator(
    #[case] left: &'static str,
    #[case] indicator: &'static str,
) {
    let mut session = Session::new(10, 3, 0);
    let prompt = FixedPrompt::new(left, indicator);

    session.paint(&prompt, "1\n2\n3\n4\n5", "");
    let scrolled_by_first_paint = session.screen.scrolled();
    session.paint(&prompt, "1\n2\n3\n4\n5", "");

    assert_eq!(session.screen.scrolled(), scrolled_by_first_paint);
    assert_eq!(session.screen.rows(), ["3", "4", "5"]);
    assert_eq!(session.screen.cursor(), (1, 2));
}

#[test]
fn status_line_draws_below_the_buffer() {
    let mut session = Session::new(20, 6, 1);

    session.paint_with(&FixedPrompt::new("> ", ""), "pwd", "", "status", None);

    assert_eq!(session.screen.rows()[1..4], ["> pwd", "status", ""]);
    assert_eq!(session.screen.cursor(), (5, 1));
}

#[test]
fn status_line_follows_the_hint_and_a_wrapped_buffer() {
    let mut session = Session::new(10, 6, 0);

    session.paint_with(
        &FixedPrompt::new("> ", ""),
        "abcdefgh",
        "ij",
        "status",
        None,
    );

    assert_eq!(
        session.screen.rows()[..4],
        ["> abcdefgh", "ij", "status", ""]
    );
    assert_eq!(session.screen.cursor(), (0, 1));
}

// A hint running onto more lines gets the multiline indicator on each, as the
// buffer's own lines do, and leaves the cursor where the buffer ends (#530).
#[test]
fn a_multi_line_hint_gets_the_multiline_indicator() {
    let prompt = FixedPrompt::new("> ", "").with_multiline("::: ");
    let hint = nu_ansi_term::Style::new()
        .dimmed()
        .paint("\n  foo: S,\n}")
        .to_string();
    let hint = crate::painting::continue_hint_lines(hint, &prompt, true, None, false);
    let mut session = Session::new(20, 6, 0);

    session.paint_with(&prompt, "struct E {", &hint, "", None);

    assert_eq!(
        session.screen.rows()[..4],
        ["> struct E {", ":::   foo: S,", "::: }", ""]
    );
    assert_eq!(session.screen.cursor(), (12, 0));
}

// The rows are reserved like any others, so a prompt on the last row scrolls
// up far enough for a wrapped status line to land on screen.
#[test]
fn status_line_at_the_bottom_scrolls_into_view() {
    let mut session = Session::after_output(10, 4, &["o1", "o2", "o3"]);

    session.paint_with(&FixedPrompt::new("> ", ""), "pwd", "", "0123456789ab", None);

    assert_eq!(session.screen.rows(), ["o3", "> pwd", "0123456789", "ab"]);
    assert_eq!(session.screen.cursor(), (5, 1));
}

#[test]
fn repaint_without_a_status_line_erases_it() {
    let mut session = Session::new(20, 6, 1);
    let prompt = FixedPrompt::new("> ", "");

    session.paint_with(&prompt, "pwd", "", "status", None);
    session.paint_with(&prompt, "pwd", "", "", None);

    assert_eq!(session.screen.rows()[1..3], ["> pwd", ""]);
}

// A menu opens below the cursor's row. The status line takes that row and the
// menu moves down past it, so both stay visible.
#[test]
fn status_line_sits_between_the_buffer_and_a_menu() {
    let mut session = Session::new(20, 8, 1);
    let menu = ReedlineMenu::EngineCompleter(Box::new(super::tests::TestMenu::new("m1\r\nm2")));

    session.paint_with(
        &FixedPrompt::new("> ", ""),
        "pwd",
        "",
        "status",
        Some(&menu),
    );

    assert_eq!(
        session.screen.rows()[1..6],
        ["> pwd", "status", "m1", "m2", ""]
    );
    assert_eq!(session.screen.cursor(), (5, 1));
    assert_eq!(
        session
            .painter
            .last_layout
            .as_ref()
            .map(|l| l.menu_start_row),
        Some(Some(3))
    );
}

// The status line gives way to the buffer: a block that only fits on the
// screen without it is drawn without it, rather than as a large buffer.
#[test]
fn buffer_too_tall_for_the_status_line_draws_without_it() {
    let mut session = Session::new(20, 3, 0);

    session.paint_with(&FixedPrompt::new("> ", ""), "a\r\nb", "", "status", None);

    assert_eq!(session.screen.rows(), ["> a", "b", ""]);
    assert!(!session.painter.large_buffer);
    assert_eq!(session.screen.scrolled(), 0);
}

// Every menu sizes itself from one of the two, so none draws over the rows.
#[test]
fn menus_size_themselves_around_the_reserved_status_rows() {
    let mut session = Session::new(20, 10, 2);
    session.painter.prompt_height = 1;
    let real = session.painter.remaining_lines_real();
    let remaining = session.painter.remaining_lines();

    session.painter.reserve_status_rows(2, 2);

    assert_eq!(session.painter.remaining_lines_real(), real - 2);
    assert_eq!(session.painter.remaining_lines(), remaining - 2);
    assert_eq!(session.painter.reserved_status_rows(), 2);
}

#[test]
fn status_line_without_room_reserves_no_rows() {
    let mut session = Session::new(20, 10, 2);

    session.painter.reserve_status_rows(3, 2);

    assert_eq!(session.painter.reserved_status_rows(), 0);
}

// A reservation is for the paint after it. History search paints without
// making one, and must not lay out the rows of the status line before it.
#[test]
fn a_paint_that_reserves_nothing_draws_no_status_rows() {
    let mut session = Session::new(20, 6, 1);
    let prompt = FixedPrompt::new("> ", "");
    session.paint_with(&prompt, "pwd", "", "status", None);

    session.paint(&prompt, "pwd", "");

    assert_eq!(session.screen.rows()[1..3], ["> pwd", ""]);
    let layout = session.painter.last_layout.as_ref().expect("painted");
    assert_eq!(layout.status_start_row, None);
    assert_eq!(session.painter.last_required_lines, 1);
}

// The rows are set aside before the menu sizes itself. A menu that cannot
// shrink to leave them free takes them back, rather than push the block onto
// the large-buffer path.
#[test]
fn a_menu_too_tall_for_the_status_line_draws_without_it() {
    let mut session = Session::new(20, 5, 0);
    let menu =
        ReedlineMenu::EngineCompleter(Box::new(super::tests::TestMenu::new("m1\r\nm2\r\nm3")));

    session.paint_with(
        &FixedPrompt::new("> ", ""),
        "pwd",
        "",
        "status",
        Some(&menu),
    );

    assert_eq!(session.screen.rows(), ["> pwd", "m1", "m2", "m3", ""]);
    assert!(!session.painter.large_buffer);
}

// A status ending in a line break would print it after the last row it was
// given, scrolling the screen when that row is the bottom one and leaving the
// prompt below the row the painter believes it is on.
#[test]
fn status_line_ending_in_a_newline_at_the_bottom_scrolls_once() {
    let mut session = Session::after_output(10, 4, &["o1", "o2", "o3"]);
    let prompt = FixedPrompt::new("> ", "");

    session.paint_with(&prompt, "pwd", "", "error: x\n", None);
    session.paint_with(&prompt, "pwd", "", "error: x\n", None);

    assert_eq!(session.screen.rows(), ["o2", "o3", "> pwd", "error: x"]);
    assert_eq!(session.screen.cursor(), (5, 2));
}

// With a menu open, the status line takes the row where the text after the
// cursor would continue, and that text is erased. A click there lands nowhere.
#[test]
fn click_on_the_status_line_above_a_menu_lands_nowhere() {
    let mut session = Session::new(20, 8, 1);
    let prompt = FixedPrompt::new("> ", "");
    let menu = ReedlineMenu::EngineCompleter(Box::new(super::tests::TestMenu::new("m1")));
    let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, "a", "\r\nb", "")
        .with_status("status", false);
    super::tests::reserve_status(&mut session.painter, &lines);
    session
        .painter
        .repaint_buffer(
            &prompt,
            &lines,
            PromptEditMode::Default,
            Some(&menu),
            false,
            &None,
        )
        .expect("repaint_buffer failed");
    session.screen.sync(session.painter.stdout.captured());
    let layout = session.painter.last_layout.as_ref().expect("painted");
    let snapshot = session
        .painter
        .render_snapshot(&lines, Some(&menu), "a", "\nb", layout);

    assert_eq!(session.screen.row(2), "status");
    assert_eq!(
        session.painter.screen_to_buffer_offset(&snapshot, 0, 2),
        None
    );
}

/// One paint, for the tests that draw one over another.
type Paint<'a> = &'a dyn Fn(&mut Session);

/// Drawing `second` over `first` must leave what `second` leaves on a blank
/// screen: a paint that no longer erases first has to remove whatever of the
/// old one it does not cover, or it stays for good.
fn assert_nothing_left_over(size: (u16, u16), first: Paint, second: Paint) {
    let mut over = Session::new(size.0, size.1, 1);
    first(&mut over);
    second(&mut over);
    let mut blank = Session::new(size.0, size.1, 1);
    second(&mut blank);

    assert_eq!(over.screen.rows(), blank.screen.rows());
    assert_eq!(over.screen.cursor(), blank.screen.cursor());
    assert!(over.screen.cursor_visible());
}

/// A terminal may draw after any byte of a paint (#1302). Whenever it does,
/// every cell must hold what it held before `second` or what it holds after:
/// cut anywhere, the screen shows text that was there or is about to be,
/// never a blank where both had some.
///
/// The cursor is not part of this. It is hidden for the length of a paint, so
/// a screen drawn halfway still lacks it.
fn assert_no_tear(size: (u16, u16), first: Paint, second: Paint) {
    let mut session = Session::new(size.0, size.1, 1);
    first(&mut session);
    let old = session.screen.cells();
    let start = session.painter.stdout.captured().len();
    second(&mut session);
    let new = session.screen.cells();
    let captured = session.painter.stdout.captured().to_vec();

    let mut replay = TestScreen::new(size.0, size.1);
    replay.feed(&captured[..start]);
    for end in start..captured.len() {
        replay.feed(&captured[end..=end]);
        for (row, cells) in replay.cells().iter().enumerate() {
            for (col, cell) in cells.iter().enumerate() {
                assert!(
                    *cell == old[row][col] || *cell == new[row][col],
                    "after {:?} cell ({col}, {row}) holds {cell:?}, was {:?}, becomes {:?}",
                    String::from_utf8_lossy(&captured[start..=end]),
                    old[row][col],
                    new[row][col],
                );
            }
        }
    }
}

/// Both of the above, for a pair of paints the painter draws in place.
fn assert_drawn_in_place(size: (u16, u16), first: Paint, second: Paint) {
    assert_nothing_left_over(size, first, second);
    assert_no_tear(size, first, second);
}

#[test]
fn typing_draws_in_place() {
    let prompt = FixedPrompt::new("> ", "");
    assert_drawn_in_place((20, 6), &|s| s.paint(&prompt, "ab", ""), &|s| {
        s.paint(&prompt, "abc", "")
    });
}

// The prompt of the recording in #1302: two rows, the buffer on the second.
#[test]
fn typing_under_a_two_row_prompt_draws_in_place() {
    let prompt = FixedPrompt::new("⬢ ~\n", "$ ");
    assert_drawn_in_place((20, 6), &|s| s.paint(&prompt, "jfa", ""), &|s| {
        s.paint(&prompt, "jfav", "")
    });
}

#[test]
fn a_shorter_line_draws_in_place() {
    let prompt = FixedPrompt::new("> ", "");
    assert_drawn_in_place((20, 6), &|s| s.paint(&prompt, "a longer line", ""), &|s| {
        s.paint(&prompt, "short", "")
    });
}

#[test]
fn fewer_lines_draw_in_place() {
    let prompt = FixedPrompt::new("> ", "").with_multiline("::: ");
    assert_drawn_in_place(
        (20, 8),
        &|s| s.paint(&prompt, "first\nsecond line\nthird", ""),
        &|s| s.paint(&prompt, "one", "\ntwo"),
    );
}

#[test]
fn a_hint_going_away_draws_in_place() {
    let prompt = FixedPrompt::new("> ", "");
    assert_drawn_in_place(
        (20, 6),
        &|s| s.paint_with(&prompt, "gi", "t status\n--short", "", None),
        &|s| s.paint_with(&prompt, "gix", "", "", None),
    );
}

#[test]
fn a_closed_menu_draws_in_place() {
    let prompt = FixedPrompt::new("> ", "");
    let menu = ReedlineMenu::EngineCompleter(Box::new(super::tests::TestMenu::new("m1\r\nm2")));
    assert_drawn_in_place(
        (20, 8),
        &|s| s.paint_with(&prompt, "pw", "", "", Some(&menu)),
        &|s| s.paint_with(&prompt, "pwd", "", "", None),
    );
}

#[rstest::rstest]
#[case::on_the_first_row(false)]
#[case::on_the_last_row(true)]
fn a_right_prompt_draws_in_place(#[case] on_last_line: bool) {
    let prompt = FixedPrompt::new("abc\n", "> ").with_right("RIGHT", on_last_line);
    assert_drawn_in_place((20, 6), &|s| s.paint(&prompt, "longer", ""), &|s| {
        s.paint(&prompt, "hi", "")
    });
}

// The buffer reaching the right prompt hides it, and a shorter one brings it
// back: its cells change hands between the two.
#[rstest::rstest]
#[case::hidden("hi", "0123456789abcd")]
#[case::shown_again("0123456789abcd", "hi")]
fn a_right_prompt_hidden_and_shown_draws_in_place(#[case] first: &str, #[case] second: &str) {
    let prompt = FixedPrompt::new("> ", "").with_right("RIGHT", false);
    assert_drawn_in_place((20, 6), &|s| s.paint(&prompt, first, ""), &|s| {
        s.paint(&prompt, second, "")
    });
}

// The status line and the footer follow the buffer directly without a menu,
// so they are drawn over in place with it, the footer on its own too, and
// rows they no longer take are erased.
#[rstest::rstest]
#[case::typing_under_a_status_line(("ab", "status", ""), ("abc", "status", ""))]
#[case::a_status_line_changing(("ls", "error: a longer one", ""), ("ls", "ok", ""))]
#[case::a_status_line_appearing(("ls", "", ""), ("ls", "status", ""))]
#[case::a_status_line_going_away(("ls", "status", ""), ("ls", "", ""))]
#[case::typing_above_a_footer(("ab", "status", "f1\nf2"), ("abc", "status", "f1\nf2"))]
#[case::a_footer_without_a_status_line(("ab", "", "f1"), ("abc", "", "f1"))]
#[case::a_footer_going_away(("ls", "status", "f1\nf2"), ("ls", "status", ""))]
#[case::a_footer_line_less(("ls", "status", "f1\nf2"), ("ls", "status", "f1"))]
#[case::a_status_line_appearing_above_a_footer(("ls", "", "f1\nf2"), ("ls", "status", "f1\nf2"))]
#[case::a_status_line_going_away_above_a_footer(("ls", "status", "f1\nf2"), ("ls", "", "f1\nf2"))]
#[case::a_styled_status_line(
    ("ls", "\x1b[31merror\x1b[0m: x\nhelp: y", "f1"),
    ("lsx", "\x1b[32mok\x1b[0m", "f1")
)]
fn status_line_and_footer_draw_in_place(
    #[case] first: (&str, &str, &str),
    #[case] second: (&str, &str, &str),
    #[values(false, true)] use_ansi_coloring: bool,
) {
    let prompt = FixedPrompt::new("> ", "");
    let (buffer, status, footer) = first;
    let first: Paint =
        &|s| s.paint_with_footer(&prompt, buffer, "", status, footer, None, use_ansi_coloring);
    let (buffer, status, footer) = second;
    let second: Paint =
        &|s| s.paint_with_footer(&prompt, buffer, "", status, footer, None, use_ansi_coloring);
    assert_drawn_in_place((20, 8), first, second);
}

// A wrapping status line or footer has no certain width, so the paint erases
// first, and still leaves nothing behind.
#[rstest::rstest]
#[case::a_wrapping_status_line("0123456789abcdefghijklmn", "")]
#[case::a_wrapping_footer("status", "0123456789abcdefghijklmn")]
fn a_wrapping_status_line_or_footer_erases_first(#[case] status: &str, #[case] footer: &str) {
    let prompt = FixedPrompt::new("> ", "");
    let first: Paint = &|s| s.paint_with_footer(&prompt, "ls", "", "status", "", None, false);
    let second: Paint = &|s| s.paint_with_footer(&prompt, "lsx", "", status, footer, None, false);
    assert_nothing_left_over((20, 8), first, second);

    let mut session = Session::new(20, 8, 1);
    first(&mut session);
    let start = session.painter.stdout.captured().len();
    second(&mut session);
    let paint = String::from_utf8_lossy(&session.painter.stdout.captured()[start..]).into_owned();
    assert!(paint.contains("\x1b[2;1H\x1b[J"), "{paint:?}");
}

// Not drawn in place, since the painter cannot be sure where the text ends:
// a line reaching the right margin leaves the wrap pending, where an erase
// takes the last cell on some terminals, and terminals disagree on how wide
// an ambiguous-width character is. The right prompt counts too: it is placed
// by its width and nothing is erased behind it. Such a paint erases first as
// before, and still has to leave nothing behind.
#[rstest::rstest]
#[case::a_line_reaching_the_margin("", "abcdefgh")]
#[case::an_ambiguous_width("", "\u{a7} 1")]
#[case::an_uncertain_right_prompt("\u{e0a0}", "hi")]
fn a_paint_that_erases_first_leaves_nothing_behind(
    #[case] right: &'static str,
    #[case] second: &str,
) {
    let prompt = FixedPrompt::new("> ", "").with_right(right, false);
    let first: Paint = &|s| s.paint(&prompt, "one\ntwo\nthree", "");
    let second: Paint = &|s| s.paint(&prompt, second, "");
    assert_nothing_left_over((10, 6), first, second);

    // Erasing first is the streaming painter's way there. The frame writes
    // each row whole and clears what is left of the old one after it.
    let mut session = Session::new(10, 6, 1);
    session.painter.set_paints_frames(false);
    first(&mut session);
    let start = session.painter.stdout.captured().len();
    second(&mut session);
    let paint = String::from_utf8_lossy(&session.painter.stdout.captured()[start..]).into_owned();
    assert!(paint.contains("\x1b[2;1H\x1b[J"), "{paint:?}");
}

// The frame painter. While it replaces the streaming painter, the streaming
// one is the oracle: a paint through either must leave the same screen.

/// `paint` through the streaming painter and through the frame, each from
/// the same screen, and what each left: rows with scrollback, and cursor.
fn both_painters(
    output: &[&str],
    (width, height): (u16, u16),
    paint: &dyn Fn(&mut Session),
) -> [(Vec<String>, (u16, u16)); 2] {
    [false, true].map(|frames| {
        let mut session = Session::after_output(width, height, output);
        session.painter.set_paints_frames(frames);
        paint(&mut session);
        (session.history(), session.screen.cursor())
    })
}

#[rstest::rstest]
#[case::a_typed_line("> ", "", "hello", "")]
#[case::the_cursor_mid_line("> ", "", "hel", "lo")]
#[case::a_prompt_over_two_rows("~/dir\n", "> ", "ls", "")]
#[case::a_line_that_wraps("> ", "", "abcdefghijklmn", "")]
#[case::a_line_that_fills_the_width("> ", "", "abcdefgh", "")]
#[case::a_buffer_over_two_rows("> ", "", "ab\ncd", "")]
fn the_frame_leaves_the_screen_the_streaming_painter_does(
    #[case] left: &'static str,
    #[case] indicator: &'static str,
    #[case] before: &str,
    #[case] after: &str,
) {
    let prompt = FixedPrompt::new(left, indicator);
    let [streaming, frame] = both_painters(&["out"], (10, 6), &|s| s.paint(&prompt, before, after));
    assert_eq!(frame, streaming);
}

/// A line that wraps is one line to the terminal after either painter: it
/// wrapped off each row of the line itself. No row of the screen shows
/// that, so [`both_painters`] cannot see a painter that starts each row
/// with a move, as the frame did. Such a line is not joined again when the
/// window gets wider, and is copied with a break at every margin.
#[rstest::rstest]
#[case::a_line_that_wraps("> ", "abcdefghijklmn", "", 1)]
#[case::a_line_over_three_rows("> ", "abcdefghijklmnopqrstuvwxyz", "", 2)]
#[case::the_cursor_before_the_wrap("> ", "abc", "defghijklmn", 1)]
#[case::a_prompt_that_wraps("a/long/prompt> ", "ls", "", 1)]
#[case::a_line_that_fills_the_width("> ", "abcdefgh", "", 0)]
#[case::a_buffer_over_two_rows("> ", "ab\ncd", "", 0)]
fn the_terminal_takes_a_wrapped_line_for_one_after_either_painter(
    #[case] left: &'static str,
    #[case] before: &str,
    #[case] after: &str,
    #[case] wraps: usize,
    #[values(false, true)] frames: bool,
) {
    let prompt = FixedPrompt::new(left, "");
    let mut session = Session::after_output(10, 6, &["out"]);
    session.painter.set_paints_frames(frames);
    session.paint(&prompt, before, after);
    // A second paint, as every keystroke is one: the rows are written over
    // themselves and have to stay one line.
    session.paint(&prompt, before, after);

    let wrapped = session.screen.wrapped_rows();
    let expected: Vec<bool> = (0..6).map(|row| (1..=wraps).contains(&row)).collect();
    assert_eq!(wrapped, expected);
}

/// The continuation follows the newlines of the editor's own text, which
/// the engine hands over in runs. Text handed over drawn gets none, as a
/// history search match.
#[test]
fn the_frame_draws_the_continuation_after_each_buffer_newline() {
    let mut session = Session::after_output(20, 6, &["out"]);
    session.painter.set_paints_frames(true);
    let prompt = FixedPrompt::new("> ", "").with_multiline("::: ");
    let buffer = [crate::painting::frame::Span {
        text: "ab\ncd".into(),
        ..Default::default()
    }];

    let lines = Session::lines(&prompt, "ab\n::: cd", "").with_bare_buffer(&buffer, &[]);
    session
        .painter
        .repaint_buffer(&prompt, &lines, PromptEditMode::Default, None, false, &None)
        .expect("repaint_buffer failed");
    session.screen.sync(session.painter.stdout.captured());

    assert_eq!(session.screen.rows(), ["out", "> ab", "::: cd", "", "", ""]);
    assert_eq!(session.screen.cursor(), (6, 2));
}

#[test]
fn a_frame_growing_past_the_last_row_scrolls_by_what_it_lacks() {
    let mut session = Session::after_output(10, 4, &["a", "b", "c"]);
    session.painter.set_paints_frames(true);
    let prompt = FixedPrompt::new("> ", "");

    session.paint(&prompt, "x", "");
    session.paint(&prompt, "x\ny", "");

    assert_eq!(session.screen.rows(), ["b", "c", "> x", "y"]);
    assert_eq!(session.screen.cursor(), (1, 3));
    assert_eq!(session.history(), ["a", "b", "c", "> x", "y"]);
}

#[test]
fn a_frame_taller_than_the_screen_shows_its_bottom_from_the_top_row() {
    let mut session = Session::after_output(10, 3, &["out"]);
    session.painter.set_paints_frames(true);

    session.paint(&FixedPrompt::new("> ", ""), "1\n2\n3\n4\n5", "");

    assert_eq!(session.screen.rows(), ["3", "4", "5"]);
    assert_eq!(session.screen.cursor(), (1, 2));
}

/// A frame painter on a screen 3 rows tall, its prompt below one row of
/// output, on a row it knows or drawn from the cursor.
fn short_screen_session(anchored: bool) -> Session {
    if anchored {
        let mut session = Session::after_output(10, 3, &["out"]);
        session.painter.set_paints_frames(true);
        session
    } else {
        from_the_cursor(10, 3, &["out"], "")
    }
}

// #948: the rows of a frame taller than the screen above the ones it shows
// reach scrollback, each of them once, or scrolling back skips from the
// output before the prompt to the last screenful of a paste.
#[rstest::rstest]
// A paste taller than the screen lands in one paint.
#[case::a_paste(&["x", "1\n2\n3\n4\n5"], &["3", "4", "5"], &["out", "> 1", "2", "3", "4", "5"])]
// More rows above the ones shown than the screen has go up a screenful at a
// time.
#[case::many_screens(
    &["x", "1\n2\n3\n4\n5\n6\n7\n8\n9\n10"],
    &["8", "9", "10"],
    &["out", "> 1", "2", "3", "4", "5", "6", "7", "8", "9", "10"],
)]
// A repaint of the same tall frame, as every key typed at its end is, adds
// nothing to scrollback.
#[case::repaints(
    &["x", "1\n2\n3\n4\n5", "1\n2\n3\n4\n5", "1\n2\n3\n4\n5x"],
    &["3", "4", "5x"],
    &["out", "> 1", "2", "3", "4", "5x"],
)]
// A frame that gets shorter shows none of the rows in scrollback again: it
// starts below them, with blank rows under it.
#[case::shrunk(&["x", "1\n2\n3\n4\n5", "1\n2\n3\n4"], &["3", "4", ""], &["out", "> 1", "2", "3", "4"])]
// Short enough to fit the screen, it still starts below them.
#[case::shrunk_to_fit(&["x", "1\n2\n3\n4\n5", "1\n2\n3"], &["3", "", ""], &["out", "> 1", "2", "3"])]
// Shrunk until its cursor is among the rows in scrollback, it has to show
// them. Grown past them again, it sends only the rows below them.
#[case::shrunk_and_grown_again(
    &["x", "1\n2\n3\n4\n5", "1\n2", "1\n2\n3\n4\n5\n6"],
    &["4", "5", "6"],
    &["out", "> 1", "2", "3", "4", "5", "6"],
)]
// A frame typed past the bottom one row at a time scrolls its first rows off
// as it grows, so scrollback already holds them.
#[case::row_by_row(
    &["1", "1\n2", "1\n2\n3", "1\n2\n3\n4", "1\n2\n3\n4\n5"],
    &["3", "4", "5"],
    &["out", "> 1", "2", "3", "4", "5"],
)]
fn a_tall_frame_leaves_its_top_in_scrollback(
    #[case] buffers: &[&str],
    #[case] rows: &[&str],
    #[case] history: &[&str],
    #[values(false, true)] anchored: bool,
) {
    let mut session = short_screen_session(anchored);
    let prompt = FixedPrompt::new("> ", "");

    for buffer in buffers {
        session.paint(&prompt, buffer, "");
    }

    assert_eq!(session.screen.rows(), rows);
    // At the end of the buffer, on the last row the frame has
    let last = rows.iter().rposition(|row| !row.is_empty()).unwrap();
    assert_eq!(
        session.screen.cursor(),
        (rows[last].len() as u16, last as u16)
    );
    assert_eq!(session.history(), history);
}

/// A frame that fills the screen and grows by a row scrolls the rows it
/// showed up with the screen, so only the new row is written.
#[rstest::rstest]
fn a_tall_frame_grown_by_a_row_writes_only_that_row(#[values(false, true)] anchored: bool) {
    let mut session = short_screen_session(anchored);
    let prompt = FixedPrompt::new("> ", "");
    session.paint(&prompt, "aa\nbb\ncc", "");

    let sent = sent_by(&mut session, |s| s.paint(&prompt, "aa\nbb\ncc\ndd", ""));

    assert!(!sent.contains("bb") && !sent.contains("cc"), "{sent:?}");
    assert_eq!(session.screen.rows(), ["bb", "cc", "dd"]);
    assert_eq!(session.screen.cursor(), (2, 2));
    assert_eq!(session.history(), ["out", "> aa", "bb", "cc", "dd"]);
}

/// The prompt is the last thing to go: while the cursor's row fits below the
/// top of the frame, the rows that do not fit are cut from the bottom.
#[test]
fn a_frame_taller_than_the_screen_keeps_its_top_while_the_cursor_row_fits() {
    let prompt = FixedPrompt::new("", "> ");

    let [streaming, frame] =
        both_painters(&[], (10, 3), &|s| s.paint(&prompt, "1\n2", "\n3\n4\n5"));

    assert_eq!(frame, streaming);
    assert_eq!(frame, (vec!["> 1".into(), "2".into(), "3".into()], (1, 1)));
}

/// After a resize the terminal has reflowed the block and reports only the
/// row its cursor is on. The prompt starts as many rows above it as the frame
/// lays out before the cursor at the new width, so the paint lands on the
/// block the terminal shows and leaves no second copy of it.
///
/// `reflowed` is that block as the terminal left it, cursor included: the
/// test screen cannot reflow, so the test starts after it.
#[rstest::rstest]
#[case::a_line_the_terminal_wrapped(
    ("> ", ""),
    ("abcdefghijklmn", ""),
    "> abcdefghijklmn",
    &["> abcdefgh", "ijklmn"]
)]
#[case::the_cursor_above_the_last_row(
    ("> ", ""),
    ("ab", "\ncd"),
    "> ab\r\ncd\x1b[2;5H",
    &["> ab", "cd"]
)]
#[case::a_prompt_over_two_rows(
    ("~/dir\n", "> "),
    ("ls", ""),
    "~/dir\r\n> ls",
    &["~/dir", "> ls"]
)]
fn after_a_resize_the_frame_draws_over_the_block_the_terminal_reflowed(
    #[case] (left, indicator): (&'static str, &'static str),
    #[case] (before, after): (&str, &str),
    #[case] reflowed: &str,
    #[case] block: &[&str],
) {
    let prompt = FixedPrompt::new(left, indicator);

    let [streaming, frame] = both_painters(&["out"], (10, 6), &|s| {
        s.host_output(reflowed.as_bytes());
        s.painter.handle_resize(10, 6);
        s.paint(&prompt, before, after);
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0, [&["out"], block].concat());
}

/// A shrink can leave the top of the block in scrollback. The frame then
/// shows its bottom from the top row, as it does without a resize, and
/// scrolls nothing more out.
#[test]
fn after_a_resize_a_frame_taller_than_the_screen_scrolls_nothing() {
    let prompt = FixedPrompt::new("> ", "");

    let [streaming, frame] = both_painters(&[], (10, 3), &|s| {
        s.host_output(b"out\r\n> 1\r\n2\r\n3\r\n4\r\n5");
        s.painter.handle_resize(10, 3);
        s.paint(&prompt, "1\n2\n3\n4\n5", "");
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0, ["out", "> 1", "2", "3", "4", "5"]);
    assert_eq!(frame.1, (1, 2));
}

/// A window that is dragged is ahead of its events: the terminal has 10
/// columns here while the event read first still says 12. The block is
/// laid out for the terminal's width, not the event's. Drawn for 12 it
/// would leave the cursor on the second row, the event for 10 would take
/// that for the third row of its own layout, and the block would be drawn
/// a row up, over the output.
#[test]
fn a_resize_event_behind_the_terminal_does_not_move_the_block() {
    let prompt = FixedPrompt::new("> ", "");
    let text = "abcdefghijklmnopqrst";

    let [streaming, frame] = both_painters(&["out"], (10, 6), &|s| {
        // As the terminal reflowed it for 10 columns.
        s.host_output(b"> abcdefghijklmnopqrst");
        s.painter.stdout.terminal_is_now((10, 6));
        s.painter.handle_resize(12, 6);
        s.paint(&prompt, text, "");
        s.painter.handle_resize(10, 6);
        s.paint(&prompt, text, "");
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0, ["out", "> abcdefgh", "ijklmnopqr", "st"]);
    assert_eq!(frame.1, (2, 3));
}

/// A paint may come before any event of a resize is read. The painter
/// then takes the terminal's width itself, and anchors by the cursor as
/// after an event. A terminal that gives no size changes nothing.
#[test]
fn a_paint_catches_up_with_a_terminal_whose_width_changed() {
    let mut s = Session::after_output(12, 6, &["out"]);
    assert!(!s.painter.catch_up_with_terminal());

    s.painter.stdout.terminal_is_now((12, 6));
    assert!(!s.painter.catch_up_with_terminal());

    s.painter.stdout.terminal_is_now((10, 6));
    assert!(s.painter.catch_up_with_terminal());
    assert_eq!(s.painter.screen_width(), 10);
    assert!(matches!(
        s.painter.prompt_start_row,
        PromptStartRow::Resized { cursor_row: 1 }
    ));
}

/// `A` starts a fresh line, so it goes out once per prompt: through ConPTY it
/// can reach the terminal before the move to column 0, and on the bottom row
/// the fresh line scrolls. Repaints mark the prompt with `P`, which does not
/// move the cursor. A new prompt, a resize, an external message or a
/// re-anchor to another row sends `A` again, for the row the prompt is on now.
///
/// Through either painter: both choose the marker with
/// `Painter::primary_prompt_marker`.
#[rstest::rstest]
fn the_full_prompt_start_goes_out_once_per_prompt(#[values(false, true)] frames: bool) {
    let mut session = Session::new(20, 10, 3);
    session.painter.set_paints_frames(frames);
    session
        .painter
        .set_semantic_markers(Some(crate::Osc133Markers::boxed()));
    let prompt = FixedPrompt::new("> ", "");
    let full_starts_in = |session: &mut Session, step: &dyn Fn(&mut Session)| {
        let before = session.painter.stdout.captured().len();
        step(session);
        let emitted = String::from_utf8_lossy(&session.painter.stdout.captured()[before..]);
        emitted.matches("133;A").count()
    };

    assert_eq!(
        full_starts_in(&mut session, &|s| s.paint(&prompt, "a", "")),
        1
    );
    // Keystrokes, and an idle callback that leaves the anchor to re-check.
    let keystrokes = full_starts_in(&mut session, &|s| {
        s.paint(&prompt, "ab", "");
        s.painter.invalidate_prompt_start_row();
        s.paint(&prompt, "abc", "");
    });
    assert_eq!(keystrokes, 0);
    // An idle callback that scrolled: the prompt redraws on another row.
    let after_scroll = full_starts_in(&mut session, &|s| {
        s.host_output(b"\x1b[2S\x1b[2;1H");
        s.painter.invalidate_prompt_start_row();
        s.paint(&prompt, "abc", "");
    });
    assert_eq!(after_scroll, 1);
    assert_eq!(
        session.painter.prompt_start_row,
        PromptStartRow::Verified(1)
    );
    let after_message = full_starts_in(&mut session, &|s| {
        s.commit(&["message"]);
        s.paint(&prompt, "abc", "");
    });
    assert_eq!(after_message, 1);
    let after_resize = full_starts_in(&mut session, &|s| {
        s.painter.handle_resize(20, 10);
        s.paint(&prompt, "abc", "");
    });
    assert_eq!(after_resize, 1);
    let next_prompt = full_starts_in(&mut session, &|s| {
        s.painter
            .initialize_prompt_position_with_size((20, 10), None)
            .expect("anchoring the next prompt failed");
        s.paint(&prompt, "", "");
    });
    assert_eq!(next_prompt, 1);
    assert_eq!(session.painter.painted_frame.is_some(), frames);
}

// Tabs. A terminal moves its cursor to the next stop for a tab and draws
// nothing, so the frame lays a tab out as the blanks up to that stop.

/// Text after a tab starts on the tab's stop, counted on the screen row, and
/// the cursor is placed by the same count.
#[rstest::rstest]
#[case::in_the_buffer(30, ("> ", ""), ("a\tb", "c"), &["> a     bc"], (9, 0))]
#[case::first_in_the_buffer(30, ("> ", ""), ("\ta", ""), &[">       a"], (9, 0))]
#[case::on_a_stop(30, ("", ""), ("abcdefgh\ti", ""), &["abcdefgh        i"], (17, 0))]
#[case::in_the_left_prompt(30, ("~\t", "> "), ("ls", ""), &["~       > ls"], (12, 0))]
#[case::before_a_wrap(10, ("", ""), ("abcd\tefgh", ""), &["abcd    ef", "gh"], (2, 1))]
#[case::on_a_wrapped_row(
    10,
    ("", ""),
    ("abcdefghijkl\tm", ""),
    &["abcdefghij", "kl      m"],
    (9, 1)
)]
fn text_after_a_tab_starts_on_the_tabs_stop(
    #[case] width: u16,
    #[case] (left, indicator): (&'static str, &'static str),
    #[case] (before, after): (&str, &str),
    #[case] rows: &[&str],
    #[case] cursor: (u16, u16),
) {
    let prompt = FixedPrompt::new(left, indicator);

    let [streaming, frame] = both_painters(&[], (width, 6), &|s| s.paint(&prompt, before, after));

    assert_eq!(frame, streaming);
    assert_eq!(frame.0, rows);
    assert_eq!(frame.1, cursor);
}

/// A row that now starts with a tab must lose what the paint before had
/// there: the multiline indicators of a pasted block, once the transient
/// prompt repaints it without them.
#[test]
fn a_tab_leaves_nothing_of_the_paint_before_under_it() {
    let prompt = FixedPrompt::new("> ", "");

    let [streaming, frame] = both_painters(&[], (30, 6), &|s| {
        s.paint(&prompt, "def a [] {\n. \techo\n. }", "");
        s.paint(&prompt, "def a [] {\n\techo\n}", "");
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0, ["> def a [] {", "        echo", "}"]);
    assert_eq!(frame.1, (1, 2));
}

/// Where the next stop lies past the right margin the two painters differ,
/// and each is pinned as it is. The streaming painter sends the tab, which a
/// terminal stops on the last column, so the tab takes no column there and
/// the text after it runs on. The frame wraps the tab's blanks like text.
#[test]
fn a_tab_whose_stop_is_past_the_margin_wraps_in_the_frame_only() {
    let prompt = FixedPrompt::new("", "");

    let [streaming, frame] = both_painters(&[], (10, 6), &|s| s.paint(&prompt, "abcdefghi\tj", ""));

    assert_eq!(streaming, (vec!["abcdefghij".into()], (0, 1)));
    assert_eq!(frame, (vec!["abcdefghi".into(), "      j".into()], (7, 1)));
}

// Clicks through the frame. The painter keeps the frame of the last paint
// with the anchor and the screen size it was drawn for, and answers from it
// only while it still holds both.

/// A session that paints frames, with `> ab` and `cd` painted below one row
/// of host output.
fn frame_session() -> Session {
    let mut session = Session::after_output(20, 6, &["out"]);
    session.painter.set_paints_frames(true);
    session.paint(&FixedPrompt::new("> ", ""), "ab\ncd", "");
    session
}

#[test]
fn a_screen_cell_maps_to_the_frame_cell_drawn_on_it() {
    use crate::painting::frame::{Hit, Source};
    let session = frame_session();

    // The frame starts on the anchor row, below the host's output.
    assert_eq!(session.painter.frame_hit(2, 0), None);
    assert_eq!(
        session.painter.frame_hit(2, 1),
        Some(Hit::On(Source::Buffer(0)))
    );
    assert_eq!(
        session.painter.frame_hit(1, 2),
        Some(Hit::On(Source::Buffer(4)))
    );
    assert_eq!(session.painter.frame_hit(0, 3), None);
    assert_eq!(session.painter.frame_hit(20, 1), None);
    assert_eq!(session.painter.frame_hit(0, 6), None);
}

/// A frame taller than the screen is drawn from its row `top`, so the first
/// screen row is not the frame's first.
#[test]
fn a_screen_cell_maps_through_the_first_frame_row_shown() {
    use crate::painting::frame::{Hit, Source};
    let mut session = Session::new(10, 3, 0);
    session.painter.set_paints_frames(true);

    session.paint(&FixedPrompt::new("> ", ""), "1\n2\n3\n4\n5", "");

    assert_eq!(session.screen.rows(), ["3", "4", "5"]);
    assert_eq!(
        session.painter.frame_hit(0, 0),
        Some(Hit::On(Source::Buffer(4)))
    );
    assert_eq!(session.painter.frame_hit(0, 3), None);
}

/// Whatever draws outside a paint moves or invalidates the anchor, and a
/// paint replaces the frame, so none of them has to say that the frame it
/// left behind is stale.
#[rstest::rstest]
#[case::external_output(|s: &mut Session| s.commit(&["message"]))]
#[case::a_resize(|s: &mut Session| s.painter.handle_resize(20, 6))]
#[case::a_resize_the_terminal_does_not_report_where(|s: &mut Session| {
    s.painter.handle_resize(30, 6);
    s.painter.prompt_start_row = PromptStartRow::Stale(1);
})]
#[case::a_new_prompt_on_another_row(|s: &mut Session| {
    s.host_output(b"\r\n\r\n\r\n");
    s.painter
        .initialize_prompt_position_with_size((20, 6), None)
        .expect("no anchor");
})]
#[case::a_paint_by_the_streaming_painter(|s: &mut Session| {
    s.painter.set_paints_frames(false);
    s.paint(&FixedPrompt::new("> ", ""), "ab\ncd", "");
})]
fn the_frame_of_a_paint_is_not_asked_once_something_else_drew(#[case] then: fn(&mut Session)) {
    let mut session = frame_session();
    assert!(session.painter.frame_hit(2, 1).is_some());

    then(&mut session);

    assert_eq!(session.painter.frame_hit(2, 1), None);
    assert_eq!(session.painter.click_in_frame(2, 1, "ab\ncd"), None);
}

/// An idle callback leaves the anchor stale on every poll. The row is the
/// same and the screen still shows the frame, so clicks keep working.
#[test]
fn an_anchor_that_is_only_stale_keeps_the_frame() {
    let mut session = frame_session();

    session.painter.invalidate_prompt_start_row();

    assert_eq!(
        session.painter.click_in_frame(3, 1, "ab\ncd"),
        Some(FrameClick::Buffer(1))
    );
    assert_eq!(
        session.painter.click_in_frame(0, 1, "ab\ncd"),
        Some(FrameClick::Nothing)
    );
}

/// The region map of the frame on screen says what each of its cells is. It
/// goes with the frame: a paint by the streaming painter leaves none.
#[test]
fn the_painter_hands_out_the_map_of_the_frame_on_screen() {
    let mut session = frame_session();

    assert_eq!(
        session.painter.frame_map_for_test(),
        Some(crate::painting::frame::region_map_of(
            "
             0 |> ab|
               |PPBB|
               |    B|
             1 |cd|
               |BB|
               |  $|
            "
        ))
    );

    session.painter.set_paints_frames(false);
    session.paint(&FixedPrompt::new("> ", ""), "ab", "");
    assert_eq!(session.painter.frame_map_for_test(), None);
}

// The status line and the prompt footer as rows of the frame.

/// As [`both_painters`], for a paint the frame has to draw itself. A paint
/// that fell back to the streaming painter would compare it with itself and
/// pass for nothing, so the last paint of the frame session must have left
/// a frame.
fn both_painters_through_the_frame(
    output: &[&str],
    (width, height): (u16, u16),
    paint: &dyn Fn(&mut Session),
) -> [(Vec<String>, (u16, u16)); 2] {
    [false, true].map(|frames| {
        let mut session = Session::after_output(width, height, output);
        session.painter.set_paints_frames(frames);
        paint(&mut session);
        assert_eq!(
            session.painter.painted_frame.is_some(),
            frames,
            "the frame painter did not draw the paint it was asked for"
        );
        (session.history(), session.screen.cursor())
    })
}

/// A wrapping line in each, and one that fills the width exactly, which
/// wraps onto no row of its own.
#[rstest::rstest]
#[case::a_status_line("status", "")]
#[case::a_footer("", "footer")]
#[case::both("status", "footer")]
#[case::lines_in_each("error: x\nhelp: y", "f1\nf2")]
#[case::a_status_line_that_wraps("0123456789abcdefghijklmn", "f")]
#[case::a_footer_that_wraps("status", "0123456789abcdefghijklmn")]
#[case::both_wrapping("0123456789abcdefghijklmn", "0123456789abcdefghijklmnopqrstuvwxyz")]
#[case::a_status_line_that_fills_the_width("0123456789abcdefghij", "f")]
#[case::a_wide_grapheme_at_the_margin("0123456789abcdefghiあ", "")]
#[case::a_styled_status_line("\x1b[31merror\x1b[0m: x", "\x1b[2mf\x1b[0m")]
fn the_frame_draws_the_status_line_and_the_footer_where_the_streaming_painter_does(
    #[case] status: &str,
    #[case] footer: &str,
    #[values(false, true)] use_ansi_coloring: bool,
) {
    let prompt = FixedPrompt::new("> ", "");

    let [streaming, frame] = both_painters_through_the_frame(&["out"], (20, 9), &|s| {
        s.paint_with_footer(
            &prompt,
            "ls",
            " -l",
            status,
            footer,
            None,
            use_ansi_coloring,
        );
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.1, (4, 1));
}

#[test]
fn the_frame_puts_the_status_line_below_the_buffer_and_the_footer_below_it() {
    let prompt = FixedPrompt::new("> ", "");

    let [streaming, frame] = both_painters_through_the_frame(&["out"], (10, 8), &|s| {
        s.paint_with_footer(&prompt, "abcdefghij", "", "status", "f1\nf2", None, false);
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0, ["out", "> abcdefgh", "ij", "status", "f1", "f2"]);
    assert_eq!(frame.1, (2, 2));
}

/// What a buffer of `lines` lines keeps of a one-row status line and a
/// two-row footer on six rows. The status line and the footer are shown
/// only with a row to spare below them. The footer is the first to go, then
/// the status line, and only then rows of the buffer.
#[rstest::rstest]
#[case::room_for_both(2, &["> 1", "2", "status", "f1", "f2"])]
#[case::the_footer_gives_way(3, &["> 1", "2", "3", "status"])]
#[case::the_status_line_still_fits(4, &["> 1", "2", "3", "4", "status"])]
#[case::the_status_line_gives_way(5, &["> 1", "2", "3", "4", "5"])]
#[case::the_buffer_fills_the_screen(6, &["> 1", "2", "3", "4", "5", "6"])]
fn rows_are_given_up_from_the_footer_to_the_status_line_to_the_buffer(
    #[case] lines: usize,
    #[case] rows: &[&str],
) {
    let prompt = FixedPrompt::new("> ", "");
    let buffer = (1..=lines)
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");

    let [streaming, frame] = both_painters_through_the_frame(&[], (20, 6), &|s| {
        s.paint_with_footer(&prompt, &buffer, "", "status", "f1\nf2", None, false);
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0, rows);
}

/// A buffer taller than the screen shows neither, and its last rows as it
/// does without them.
#[test]
fn a_buffer_taller_than_the_screen_shows_no_status_line_or_footer() {
    let prompt = FixedPrompt::new("> ", "");

    let [streaming, frame] = both_painters_through_the_frame(&[], (20, 4), &|s| {
        s.paint_with_footer(&prompt, "1\n2\n3\n4\n5\n6", "", "status", "f", None, false);
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0, ["3", "4", "5", "6"]);
    assert_eq!(frame.1, (1, 3));
}

/// The rows are part of what the paint makes room for, so a prompt on the
/// last row scrolls up once for them, and typing after that moves nothing.
#[test]
fn typing_under_a_status_line_and_a_footer_moves_neither() {
    let prompt = FixedPrompt::new("> ", "");
    let typed = |buffer: &'static str| {
        both_painters_through_the_frame(&["o1", "o2", "o3"], (20, 4), &|s| {
            for end in 1..=buffer.len() {
                s.paint_with_footer(&prompt, &buffer[..end], "", "status", "footer", None, false);
            }
        })
    };

    let [streaming, frame] = typed("abc");

    assert_eq!(frame, streaming);
    assert_eq!(frame.0, ["o1", "o2", "o3", "> abc", "status", "footer"]);
    assert_eq!(typed("a")[1].0[4..], frame.0[4..]);
}

#[test]
fn a_status_line_that_goes_away_leaves_no_rows_behind() {
    let prompt = FixedPrompt::new("> ", "");

    let [streaming, frame] = both_painters_through_the_frame(&["out"], (20, 6), &|s| {
        s.paint_with_footer(
            &prompt,
            "ls",
            "",
            "error: x\nhelp: y",
            "footer",
            None,
            false,
        );
        s.paint_with_footer(&prompt, "ls", "", "", "", None, false);
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0, ["out", "> ls"]);
}

/// A reservation is for the paint after it. History search paints without
/// making one and draws neither, whatever the lines hold.
#[rstest::rstest]
#[case::lines_without_a_status_line("", "")]
#[case::lines_that_still_carry_one("status", "footer")]
fn a_paint_that_reserves_no_rows_draws_no_status_line_or_footer(
    #[case] status: &str,
    #[case] footer: &str,
) {
    let prompt = FixedPrompt::new("> ", "");

    let [streaming, frame] = both_painters_through_the_frame(&["out"], (20, 6), &|s| {
        s.paint_with_footer(&prompt, "pwd", "", "status", "footer", None, false);
        let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, "pwd", "", "")
            .with_status(status, false)
            .with_footer(footer, false);
        s.painter
            .repaint_buffer(&prompt, &lines, PromptEditMode::Default, None, false, &None)
            .expect("repaint_buffer failed");
        s.screen.sync(s.painter.stdout.captured());
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0, ["out", "> pwd"]);
}

/// The exit path erases what is below the cursor, the status line and the
/// footer with it, and puts back the text after the cursor.
#[test]
fn the_exit_paint_takes_the_status_line_and_the_footer_away() {
    let prompt = FixedPrompt::new("> ", "");

    let [streaming, frame] = both_painters_through_the_frame(&["out"], (20, 8), &|s| {
        let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, "a", "b\nc", "")
            .with_status("status", false)
            .with_footer("footer", false);
        super::tests::reserve_status(&mut s.painter, &lines);
        s.painter
            .repaint_buffer(&prompt, &lines, PromptEditMode::Default, None, false, &None)
            .expect("repaint_buffer failed");
        s.painter.move_cursor_to_end().expect("the exit failed");
        s.screen.sync(s.painter.stdout.captured());
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0, ["out", "> ab", "c"]);
    assert_eq!(frame.1, (0, 3));
}

/// A buffer whose last line is empty, with the cursor above it. The
/// streaming painter counts the rows of the block with `lines`, which drops
/// that line, and draws the status line on its row. The frame keeps the row
/// the buffer has and starts the status line below it, as both do once the
/// cursor is on that line.
#[test]
fn only_the_frame_keeps_an_empty_last_line_above_the_status_line() {
    let prompt = FixedPrompt::new("> ", "");

    let [streaming, frame] = both_painters_through_the_frame(&[], (20, 8), &|s| {
        let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, "a", "\nb\n", "")
            .with_status("status", false);
        super::tests::reserve_status(&mut s.painter, &lines);
        s.painter
            .repaint_buffer(&prompt, &lines, PromptEditMode::Default, None, false, &None)
            .expect("repaint_buffer failed");
        s.screen.sync(s.painter.stdout.captured());
    });

    assert_eq!(streaming.0, ["> a", "b", "status"]);
    assert_eq!(frame.0, ["> a", "b", "", "status"]);
    assert_eq!(frame.1, streaming.1);
}

#[test]
fn a_click_on_the_status_line_or_the_footer_lands_nowhere() {
    let mut session = Session::new(20, 8, 0);
    session.painter.set_paints_frames(true);
    session.paint_with_footer(
        &FixedPrompt::new("> ", ""),
        "ab",
        "",
        "status",
        "footer",
        None,
        false,
    );

    assert_eq!(
        session.painter.click_in_frame(3, 0, "ab"),
        Some(FrameClick::Buffer(1))
    );
    for (column, row) in [(0, 1), (9, 1), (0, 2), (9, 2), (0, 3)] {
        assert_eq!(
            session.painter.click_in_frame(column, row, "ab"),
            Some(FrameClick::Nothing),
            "({column}, {row})"
        );
    }
}

// The right prompt as cells of the frame, on 20 columns below one row of
// host output.

/// The screen each painter leaves after `paint`, which the frame has to
/// draw itself.
fn right_prompt_through_both(paint: &dyn Fn(&mut Session)) -> [(Vec<String>, (u16, u16)); 2] {
    both_painters_through_the_frame(&["out"], (20, 6), paint)
}

/// `text` then `right`, which ends on the last of 20 columns.
fn flush_right(text: &str, right: &str) -> String {
    format!("{text:<width$}{right}", width = 20 - right.len())
}

/// On the prompt's first row, or on its last when the prompt asks for
/// that, which is the row the buffer starts on.
#[rstest::rstest]
#[case::a_prompt_of_one_row(("> ", ""), false, &[("> hi", true)])]
#[case::its_last_row_is_its_first(("> ", ""), true, &[("> hi", true)])]
#[case::on_the_first_of_two_rows(("abc\n", "> "), false, &[("abc", true), ("> hi", false)])]
#[case::on_the_last_of_two_rows(("abc\n", "> "), true, &[("abc", false), ("> hi", true)])]
#[case::on_the_first_of_three_rows(
    ("a\nb\n", "> "),
    false,
    &[("a", true), ("b", false), ("> hi", false)]
)]
#[case::on_the_last_of_three_rows(
    ("a\nb\n", "> "),
    true,
    &[("a", false), ("b", false), ("> hi", true)]
)]
fn the_right_prompt_is_on_the_row_the_prompt_asks_for(
    #[case] (left, indicator): (&'static str, &'static str),
    #[case] on_last_line: bool,
    #[case] block: &[(&str, bool)],
) {
    let prompt = FixedPrompt::new(left, indicator).with_right("RIGHT", on_last_line);

    let [streaming, frame] = right_prompt_through_both(&|s| s.paint(&prompt, "hi", ""));

    assert_eq!(frame, streaming);
    let rows: Vec<String> = block
        .iter()
        .map(|(text, has_right)| match has_right {
            true => flush_right(text, "RIGHT"),
            false => (*text).to_owned(),
        })
        .collect();
    assert_eq!(frame.0[1..=rows.len()], rows);
    let last = u16::try_from(block.len()).expect("a few rows");
    assert_eq!(frame.1, (4, last));
}

/// The right prompt is hidden when the text on its row reaches into its
/// columns, and only then: the two may touch. The hint counts, the cursor
/// does not, and a line of the buffer below that row hides nothing.
#[rstest::rstest]
#[case::room_to_spare(("ls", ""), "", &["> ls           RIGHT"])]
#[case::the_buffer_touches_it(("0123456789abc", ""), "", &["> 0123456789abcRIGHT"])]
#[case::the_buffer_reaches_into_it(("0123456789abcd", ""), "", &["> 0123456789abcd"])]
#[case::the_hint_touches_it(("0123456789", ""), "abc", &["> 0123456789abcRIGHT"])]
#[case::the_hint_reaches_into_it(("0123456789", ""), "abcd", &["> 0123456789abcd"])]
#[case::a_line_that_fills_the_width(("0123456789abcdefgh", ""), "", &["> 0123456789abcdefgh"])]
#[case::a_line_that_wraps(
    ("0123456789abcdefghijklmn", ""),
    "",
    &["> 0123456789abcdefgh", "ijklmn"]
)]
#[case::a_long_line_below_its_row(
    ("ab\n0123456789abcdefg", ""),
    "",
    &["> ab           RIGHT", "0123456789abcdefg"]
)]
#[case::a_wrapping_line_below_its_row(
    ("ab\n0123456789abcdefghijklmn", ""),
    "",
    &["> ab           RIGHT", "0123456789abcdefghij", "klmn"]
)]
fn the_right_prompt_is_hidden_while_its_row_reaches_into_it(
    #[case] (before, after): (&str, &str),
    #[case] hint: &str,
    #[case] block: &[&str],
) {
    let prompt = FixedPrompt::new("> ", "").with_right("RIGHT", false);

    let [streaming, frame] = right_prompt_through_both(&|s| {
        let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, before, after, hint);
        s.painter
            .repaint_buffer(&prompt, &lines, PromptEditMode::Default, None, false, &None)
            .expect("repaint_buffer failed");
        s.screen.sync(s.painter.stdout.captured());
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0[1..], *block);
}

/// With the cursor inside the buffer the text after it counts as well.
#[test]
fn the_text_after_the_cursor_reaches_the_right_prompt_too() {
    let prompt = FixedPrompt::new("> ", "").with_right("RIGHT", false);

    for (after, row) in [
        ("56789abc", "> 0123456789abcRIGHT"),
        ("56789abcd", "> 0123456789abcd"),
    ] {
        let [streaming, frame] = right_prompt_through_both(&|s| s.paint(&prompt, "01234", after));

        assert_eq!(frame, streaming);
        assert_eq!(frame.0[1], row);
        assert_eq!(frame.1, (7, 1));
    }
}

/// A right prompt that was hidden comes back when its row is short again,
/// and one that is hidden leaves nothing of itself behind.
#[rstest::rstest]
#[case::hidden("hi", "0123456789abcd", "> 0123456789abcd")]
#[case::shown_again("0123456789abcd", "hi", "> hi           RIGHT")]
#[case::moved_by_nothing("hi", "hello", "> hello        RIGHT")]
fn the_right_prompt_goes_and_comes_back_with_the_room_for_it(
    #[case] first: &str,
    #[case] second: &str,
    #[case] row: &str,
) {
    let prompt = FixedPrompt::new("> ", "").with_right("RIGHT", false);

    let [streaming, frame] = right_prompt_through_both(&|s| {
        s.paint(&prompt, first, "");
        s.paint(&prompt, second, "");
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0, ["out", row]);
}

/// The region map of a frame with a right prompt: its cells are its own,
/// the gap before it is no cell, and the rows it is not on have none.
#[test]
fn the_right_prompt_has_cells_of_its_own_in_the_frame() {
    use crate::painting::frame::region_map_of;
    let mut session = Session::new(20, 6, 0);
    session.painter.set_paints_frames(true);
    let prompt = FixedPrompt::new("abc\n", "> ").with_right("RIGHT", true);

    session.paint(&prompt, "hi\nyou", "");

    assert_eq!(
        session.painter.frame_map_for_test(),
        Some(region_map_of(
            "
             0 |abc|
               |PPP|
             1 |> hi           RIGHT|
               |IIBB...........RRRRR|
               |    B|
             2 |you|
               |BBB|
               |   $|
            "
        ))
    );
}

/// Colors and wide graphemes in the right prompt: it is as wide as what it
/// draws. Colored or not, the escapes the prompt wrote itself go out.
#[rstest::rstest]
#[case::colored("\x1b[31mRIGHT\x1b[0m", "> hi           RIGHT")]
#[case::wide_graphemes("あい", "> hi            あい")]
#[case::colored_wide_graphemes("\x1b[1mあ\x1b[0m!", "> hi             あ!")]
fn the_right_prompt_is_as_wide_as_what_it_draws(
    #[case] right: &'static str,
    #[case] row: &str,
    #[values(false, true)] use_ansi_coloring: bool,
) {
    let prompt = FixedPrompt::new("> ", "").with_right(right, false);

    let [streaming, frame] = right_prompt_through_both(&|s| {
        s.paint_with_footer(&prompt, "hi", "", "", "", None, use_ansi_coloring);
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0[1], row);
    assert_eq!(frame.1, (4, 1));
}

/// A tab in the right prompt. The frame draws it as the blanks to the next
/// stop, counted from the right prompt's first column, and the whole of it
/// ends on the margin. The streaming painter gives the tab no width, starts
/// the right prompt that much too far right, and the terminal's own tab
/// runs it into the margin.
#[test]
fn only_the_frame_draws_a_tab_in_the_right_prompt_as_blanks() {
    let prompt = FixedPrompt::new("> ", "").with_right("a\tb", false);

    let [streaming, frame] = right_prompt_through_both(&|s| s.paint(&prompt, "hi", ""));

    assert_eq!(frame.0[1], "> hi       a       b");
    assert_eq!(frame.1, (4, 1));
    assert_eq!(streaming.0[1], "> hi              ab");
}

/// A wide grapheme that wraps leaves the last column of its row free. The
/// line goes on below, so neither painter puts a right prompt there.
#[test]
fn a_column_a_wrap_left_free_takes_no_right_prompt() {
    let prompt = FixedPrompt::new("> ", "").with_right("R", false);

    let [streaming, frame] =
        both_painters_through_the_frame(&[], (10, 4), &|s| s.paint(&prompt, "1234567あ", ""));

    assert_eq!(frame, streaming);
    assert_eq!(frame.0, ["> 1234567", "あ"]);
}

// Where the painters differ on the right prompt. The streaming painter
// measures whole lines of the text where the frame looks at the row, and
// each of these is the frame's to get right.

/// A left prompt that wraps, with the right prompt asked for on its last
/// row. That row has room. The streaming painter measures the whole line
/// of the prompt, finds it wider than the screen and hides the right
/// prompt.
#[test]
fn only_the_frame_finds_room_on_the_last_row_of_a_prompt_that_wraps() {
    let prompt = FixedPrompt::new("0123456789abcdefghijkl", "> ").with_right("RIGHT", true);

    let [streaming, frame] =
        both_painters_through_the_frame(&[], (20, 6), &|s| s.paint(&prompt, "hi", ""));

    assert_eq!(streaming.0, ["0123456789abcdefghij", "kl> hi"]);
    assert_eq!(frame.0, ["0123456789abcdefghij", "kl> hi         RIGHT"]);
    assert_eq!(frame.1, streaming.1);
}

/// A prompt ending in a newline, without an indicator: its last row is the
/// one the buffer starts on. The streaming painter counts the newline as
/// no row and draws the right prompt a row up, which is what
/// `right_prompt_on_last_line_after_a_prompt_ending_in_newline` is ignored
/// for.
#[test]
fn only_the_frame_puts_the_right_prompt_on_the_row_a_newline_opened() {
    let prompt = FixedPrompt::new("abc\n", "").with_right("RIGHT", true);

    let [streaming, frame] =
        both_painters_through_the_frame(&[], (20, 6), &|s| s.paint(&prompt, "hi", ""));

    assert_eq!(streaming.0, ["abc            RIGHT", "hi"]);
    assert_eq!(frame.0, ["abc", "hi             RIGHT"]);
    assert_eq!(frame.1, streaming.1);
}

/// A right prompt wider than the screen has nowhere to go. The streaming
/// painter still prints it on an empty row, from column 0, and it wraps.
#[test]
fn only_the_frame_hides_a_right_prompt_wider_than_the_screen() {
    let prompt = FixedPrompt::new("", "").with_right("12345", false);

    let [streaming, frame] =
        both_painters_through_the_frame(&[], (4, 4), &|s| s.paint(&prompt, "", ""));

    assert_eq!(streaming.0, ["1234", "5"]);
    assert_eq!(frame.0, [""; 0]);
    assert_eq!(frame.1, streaming.1);
}

/// A buffer taller than the screen, under a prompt of two rows whose first
/// scrolled out. The right prompt is on the second, which is still shown.
/// The streaming painter drops it with the first row of the prompt.
#[test]
fn only_the_frame_keeps_the_right_prompt_of_a_row_still_on_screen() {
    let prompt = FixedPrompt::new("abc\n", "> ").with_right("RIGHT", true);

    let [streaming, frame] =
        both_painters_through_the_frame(&[], (20, 3), &|s| s.paint(&prompt, "1\n2\n3", ""));

    assert_eq!(streaming.0, ["> 1", "2", "3"]);
    assert_eq!(frame.0, ["> 1            RIGHT", "2", "3"]);
    assert_eq!(frame.1, streaming.1);
}

/// A tab of the buffer that carries the row into the right prompt hides
/// it. The streaming painter gives the tab no width, draws the right
/// prompt, and the buffer is printed over it.
#[test]
fn only_the_frame_counts_a_tab_of_the_buffer_against_the_right_prompt() {
    let prompt = FixedPrompt::new("> ", "").with_right("RIGHT", false);

    let [streaming, frame] =
        both_painters_through_the_frame(&[], (20, 4), &|s| s.paint(&prompt, "abcdef\tb", ""));

    assert_eq!(streaming.0, ["> abcdef       RbGHT"]);
    assert_eq!(frame.0, ["> abcdef        b"]);
    assert_eq!(frame.1, streaming.1);
}

/// A right prompt of two lines. The frame draws the first, up against the
/// margin. The streaming painter measures both as one line and prints the
/// line break.
#[test]
fn only_the_frame_draws_a_right_prompt_of_two_lines_as_its_first() {
    let prompt = FixedPrompt::new("> ", "").with_right("one\ntwo", false);

    let [streaming, frame] =
        both_painters_through_the_frame(&[], (20, 4), &|s| s.paint(&prompt, "hi", ""));

    assert_eq!(streaming.0, ["> hi         one", "two"]);
    assert_eq!(frame.0, ["> hi             one"]);
    assert_eq!(frame.1, streaming.1);
}

/// What stays on screen after Enter: the exit path erases from the cursor
/// down, puts back the text after the cursor, and the right prompt with
/// it, on the row it was on.
#[rstest::rstest]
#[case::on_the_first_row(false, ("ab", ""), &["abc            RIGHT", "> ab"])]
#[case::on_the_last_row(true, ("ab", ""), &["abc", "> ab           RIGHT"])]
#[case::the_cursor_inside_the_buffer(true, ("a", "b\ncd"), &["abc", "> ab           RIGHT", "cd"])]
fn the_exit_paint_keeps_the_right_prompt(
    #[case] on_last_line: bool,
    #[case] (before, after): (&str, &str),
    #[case] block: &[&str],
) {
    let prompt = FixedPrompt::new("abc\n", "> ").with_right("RIGHT", on_last_line);

    let [streaming, frame] = right_prompt_through_both(&|s| {
        s.paint(&prompt, before, after);
        s.painter.move_cursor_to_end().expect("the exit failed");
        s.screen.sync(s.painter.stdout.captured());
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0[1..], *block);
}

/// A right prompt the last paint had no room for is not put back on exit.
#[test]
fn the_exit_paint_leaves_a_hidden_right_prompt_hidden() {
    let prompt = FixedPrompt::new("> ", "").with_right("RIGHT", false);

    let [streaming, frame] = right_prompt_through_both(&|s| {
        s.paint(&prompt, "0123456", "789abcd");
        s.painter.move_cursor_to_end().expect("the exit failed");
        s.screen.sync(s.painter.stdout.captured());
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0[1..], ["> 0123456789abcd"]);
}

/// A transient prompt without a right prompt takes the one of the paint
/// before away, and the exit after it puts none back.
#[test]
fn a_repaint_without_a_right_prompt_takes_it_away() {
    let prompt = FixedPrompt::new("> ", "").with_right("RIGHT", false);
    let transient = FixedPrompt::new("! ", "");

    let [streaming, frame] = right_prompt_through_both(&|s| {
        s.paint(&prompt, "ab", "");
        s.paint(&transient, "ab", "");
        s.painter.move_cursor_to_end().expect("the exit failed");
        s.screen.sync(s.painter.stdout.captured());
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0[1..], ["! ab"]);
}

/// A screen too narrow for the right prompt next to the prompt shows none.
#[rstest::rstest]
#[case::narrower_than_the_right_prompt(4)]
#[case::as_wide_as_the_right_prompt(5)]
#[case::no_room_beside_the_prompt(6)]
fn a_screen_too_narrow_shows_no_right_prompt(#[case] width: u16) {
    let prompt = FixedPrompt::new("> ", "").with_right("RIGHT", false);

    let [streaming, frame] =
        both_painters_through_the_frame(&[], (width, 4), &|s| s.paint(&prompt, "", ""));

    assert_eq!(frame, streaming);
    assert_eq!(frame.0, [">"]);
    assert_eq!(frame.1, (2, 0));
}

/// The right prompt is no place in the buffer, so a click on it does
/// nothing. The gap before it is past the end of the line.
#[test]
fn a_click_on_the_right_prompt_lands_nowhere() {
    let mut session = Session::new(20, 6, 0);
    session.painter.set_paints_frames(true);
    session.paint(
        &FixedPrompt::new("> ", "").with_right("RIGHT", false),
        "hi",
        "",
    );

    assert_eq!(
        session.painter.click_in_frame(3, 0, "hi"),
        Some(FrameClick::Buffer(1))
    );
    for column in [4, 14] {
        assert_eq!(
            session.painter.click_in_frame(column, 0, "hi"),
            Some(FrameClick::Buffer(2)),
            "column {column}"
        );
    }
    for column in [15, 17, 19] {
        assert_eq!(
            session.painter.click_in_frame(column, 0, "hi"),
            Some(FrameClick::Nothing),
            "column {column}"
        );
    }
}

// The semantic markers as cells of the frame. `vt100` drops OSC 133, so no
// screen shows where they went: these read the bytes each painter sends, as
// the markers in order with the text after each.

/// The markers each painter sends for `paint`, with the text between them:
/// see [`crate::painting::semantic_marks`]. The frame has to draw the last
/// paint itself. The frame's `redraw=0` is checked and taken off, see
/// [`crate::painting::without_redraw`].
fn marks_through_both(
    markers: fn() -> Box<dyn SemanticPromptMarkers>,
    (width, height): (u16, u16),
    paint: &dyn Fn(&mut Session),
) -> [Vec<(String, String)>; 2] {
    [false, true].map(|frames| {
        let mut session = Session::new(width, height, 0);
        session.painter.set_semantic_markers(Some(markers()));
        session.painter.set_paints_frames(frames);
        paint(&mut session);
        assert_eq!(
            session.painter.painted_frame.is_some(),
            frames,
            "the frame painter did not draw the paint it was asked for"
        );
        let marks = crate::painting::semantic_marks(session.painter.stdout.captured());
        crate::painting::without_redraw(marks, frames)
    })
}

/// [`marks_through_both`] with OSC 133 on 20 columns.
fn osc133_through_both(paint: &dyn Fn(&mut Session)) -> [Vec<(String, String)>; 2] {
    marks_through_both(crate::Osc133Markers::boxed, (20, 6), paint)
}

/// Markers and the text after each, as [`crate::painting::semantic_marks`]
/// returns them.
fn marks(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(mark, text)| ((*mark).to_owned(), (*text).to_owned()))
        .collect()
}

const PROMPT_START: &str = "133;A;k=i";
const PROMPT_AGAIN: &str = "133;P;k=i";
const RIGHT_START: &str = "133;P;k=r";
const INPUT_START: &str = "133;B";

/// One paint of a new prompt: the full prompt start first, the right
/// prompt's marker directly before the right prompt, and the input start
/// after the whole prompt and directly before the buffer.
#[rstest::rstest]
#[case::a_prompt_and_a_buffer(
    ("> ", ""), None, ("hi", ""), "",
    &[(PROMPT_START, "> "), (INPUT_START, "hi")]
)]
#[case::an_indicator_and_a_hint(
    ("~ ", "> "), None, ("hi", ""), " there",
    &[(PROMPT_START, "~ > "), (INPUT_START, "hi there")]
)]
#[case::an_empty_buffer(
    ("> ", ""), None, ("", ""), "",
    &[(PROMPT_START, "> "), (INPUT_START, "")]
)]
#[case::the_cursor_inside_the_buffer(
    ("> ", ""), None, ("h", "i"), "",
    &[(PROMPT_START, "> "), (INPUT_START, "hi")]
)]
#[case::a_right_prompt(
    ("> ", ""), Some(false), ("hi", ""), "",
    &[(PROMPT_START, "> "), (RIGHT_START, "RIGHT"), (INPUT_START, "hi")]
)]
#[case::a_right_prompt_on_the_last_row(
    ("abc\n", "> "), Some(true), ("hi", ""), "",
    &[(PROMPT_START, "abc> "), (RIGHT_START, "RIGHT"), (INPUT_START, "hi")]
)]
#[case::a_right_prompt_without_room(
    ("> ", ""), Some(false), ("0123456789abcd", ""), "",
    &[(PROMPT_START, "> "), (INPUT_START, "0123456789abcd")]
)]
#[case::a_buffer_of_two_lines_handed_over_drawn(
    ("> ", ""), None, ("ab\ncd", ""), "",
    &[(PROMPT_START, "> "), (INPUT_START, "abcd")]
)]
fn the_frame_sends_the_markers_the_streaming_painter_does(
    #[case] (left, indicator): (&'static str, &'static str),
    #[case] right_on_last_line: Option<bool>,
    #[case] (before, after): (&str, &str),
    #[case] hint: &str,
    #[case] expected: &[(&str, &str)],
) {
    let prompt = match right_on_last_line {
        Some(on_last_line) => FixedPrompt::new(left, indicator).with_right("RIGHT", on_last_line),
        None => FixedPrompt::new(left, indicator),
    };

    let [streaming, frame] = osc133_through_both(&|s| {
        let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, before, after, hint);
        s.painter
            .repaint_buffer(&prompt, &lines, PromptEditMode::Default, None, false, &None)
            .expect("repaint_buffer failed");
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame, marks(expected));
}

/// A prompt of two rows with the right prompt on the first. Both painters
/// send the same markers in the same order, and the right prompt's marker
/// directly before the right prompt. The streaming painter prints the whole
/// left prompt first and jumps back up for the right prompt. The frame
/// writes row by row, so the second row of the prompt follows the right
/// prompt, and is written while the right prompt's marker is the last one.
#[test]
fn a_right_prompt_above_the_last_prompt_row_is_written_in_row_order_by_the_frame() {
    let prompt = FixedPrompt::new("abc\n", "> ").with_right("RIGHT", false);

    let [streaming, frame] = osc133_through_both(&|s| s.paint(&prompt, "hi", ""));

    assert_eq!(
        streaming,
        marks(&[
            (PROMPT_START, "abc> "),
            (RIGHT_START, "RIGHT"),
            (INPUT_START, "hi")
        ])
    );
    assert_eq!(
        frame,
        marks(&[
            (PROMPT_START, "abc"),
            (RIGHT_START, "RIGHT> "),
            (INPUT_START, "hi")
        ])
    );
}

/// Keystrokes repaint a prompt that is marked already: the full start goes
/// out once, and a prompt written again sends the repaint marker in its
/// place. The streaming painter writes it on every paint. The frame
/// painter writes what was typed, which is input as the last marker said,
/// and the prompt only when it changed. The input after it is on screen,
/// and is written again all the same, from its marker: without it the
/// terminal would take the next grapheme typed for more of the prompt.
#[test]
fn a_prompt_written_again_sends_the_repaint_marker_through_both_painters() {
    let prompt = FixedPrompt::new("> ", "").with_right("RIGHT", false);
    let other = FixedPrompt::new("$ ", "").with_right("RIGHT", false);

    let [streaming, frame] = osc133_through_both(&|s| {
        s.paint(&prompt, "a", "");
        s.paint(&prompt, "ab", "");
        s.paint(&other, "ab", "");
        s.paint(&other, "abc", "");
    });

    assert_eq!(
        streaming,
        marks(&[
            (PROMPT_START, "> "),
            (RIGHT_START, "RIGHT"),
            (INPUT_START, "a"),
            (PROMPT_AGAIN, "> "),
            (RIGHT_START, "RIGHT"),
            (INPUT_START, "ab"),
            (PROMPT_AGAIN, "$ "),
            (RIGHT_START, "RIGHT"),
            (INPUT_START, "ab"),
            (PROMPT_AGAIN, "$ "),
            (RIGHT_START, "RIGHT"),
            (INPUT_START, "abc"),
        ])
    );
    assert_eq!(
        frame,
        marks(&[
            (PROMPT_START, "> "),
            (RIGHT_START, "RIGHT"),
            (INPUT_START, "ab"),
            (PROMPT_AGAIN, "$ "),
            (INPUT_START, "abc"),
        ])
    );
}

/// OSC 633 has no repaint marker of its own, so its prompt start goes out
/// whenever the prompt is written: on every paint of the streaming
/// painter, and through the frame when all rows are written.
#[test]
fn markers_without_a_repaint_marker_send_their_prompt_start_with_every_prompt_written() {
    let prompt = FixedPrompt::new("> ", "");

    let [streaming, frame] = marks_through_both(crate::Osc633Markers::boxed, (20, 6), &|s| {
        s.paint(&prompt, "a", "");
        s.paint(&prompt, "ab", "");
        s.painter.handle_resize(20, 6);
        s.paint(&prompt, "abc", "");
    });

    assert_eq!(
        streaming,
        marks(&[
            ("633;A;k=i", "> "),
            ("633;B", "a"),
            ("633;A;k=i", "> "),
            ("633;B", "ab"),
            ("633;A;k=i", "> "),
            ("633;B", "abc"),
        ])
    );
    assert_eq!(
        frame,
        marks(&[
            ("633;A;k=i", "> "),
            ("633;B", "ab"),
            ("633;A;k=i", "> "),
            ("633;B", "abc"),
        ])
    );
}

/// The status line and the footer are rows below the buffer and bring no
/// marker of their own.
#[test]
fn the_status_line_and_the_footer_bring_no_marker() {
    let prompt = FixedPrompt::new("> ", "");

    let [streaming, frame] = osc133_through_both(&|s| {
        s.paint_with_footer(&prompt, "hi", "", "status", "footer", None, false);
    });

    assert_eq!(frame, streaming);
    assert_eq!(
        frame,
        marks(&[(PROMPT_START, "> "), (INPUT_START, "histatusfooter")])
    );
}

/// A buffer taller than the screen, drawn from below the prompt: the row
/// with the prompt's marker is not written, so no prompt start goes out,
/// and it stays due. The input start does go out, ahead of the rows that
/// are written, since those are input. Once the first row is on screen it
/// gets the full prompt start, for the first time and thus not the repaint
/// marker.
///
/// The frame painter writes only what changed, where the streaming
/// painter writes all rows. What it writes is input, as the last marker
/// it sent said, so it sends none ahead of it.
#[test]
fn a_prompt_above_the_screen_keeps_its_prompt_start_for_when_it_is_drawn() {
    let prompt = FixedPrompt::new("> ", "");

    let [streaming, frame] = marks_through_both(crate::Osc133Markers::boxed, (20, 3), &|s| {
        s.paint(&prompt, "1\n2\n3\n4\n5", "");
        s.paint(&prompt, "1\n2\n3\n4\n5x", "");
        s.paint(&prompt, "1", "\n2\n3\n4\n5x");
        s.paint(&prompt, "1y", "\n2\n3\n4\n5x");
    });

    assert_eq!(
        streaming,
        marks(&[
            (INPUT_START, "345"),
            (INPUT_START, "345x"),
            (PROMPT_START, "> "),
            (INPUT_START, "123"),
            (PROMPT_AGAIN, "> "),
            (INPUT_START, "1y23"),
        ])
    );
    assert_eq!(
        frame,
        marks(&[
            (INPUT_START, "345x"),
            (PROMPT_START, "> "),
            (INPUT_START, "123y"),
        ])
    );
}

/// Markers are cells of no width: with them on, the screen and the cursor
/// are what they are without, and a click finds the same grapheme.
#[rstest::rstest]
#[case::a_right_prompt(("> ", ""), ("hi", ""))]
#[case::a_prompt_of_two_rows(("abc\n", "> "), ("hi", ""))]
#[case::a_line_that_fills_the_width(("> ", ""), ("0123456789abcdefgh", ""))]
#[case::a_line_that_wraps(("> ", ""), ("0123456789abcdefghijkl", "mn"))]
#[case::a_prompt_that_fills_the_width(("0123456789abcdefgh", "> "), ("hi", ""))]
fn markers_move_nothing_on_screen(
    #[case] (left, indicator): (&'static str, &'static str),
    #[case] (before, after): (&str, &str),
) {
    let prompt = FixedPrompt::new(left, indicator).with_right("RIGHT", true);
    let buffer = [before, after].concat();
    let painted = |markers: bool| {
        let mut session = Session::new(20, 6, 0);
        session.painter.set_paints_frames(true);
        if markers {
            session
                .painter
                .set_semantic_markers(Some(crate::Osc133Markers::boxed()));
        }
        session.paint(&prompt, before, after);
        assert!(session.painter.painted_frame.is_some());
        let clicks: Vec<_> = (0..4)
            .flat_map(|row| (0..20).map(move |column| (column, row)))
            .map(|(column, row)| session.painter.click_in_frame(column, row, &buffer))
            .collect();
        (session.screen.rows(), session.screen.cursor(), clicks)
    };

    assert_eq!(painted(true), painted(false));
}

/// The region map of a marked frame: where each marker sits. Which marker
/// an `M` is, its place tells and the bytes confirm.
#[test]
fn the_markers_are_cells_of_the_frame_before_what_they_mark() {
    use crate::painting::frame::region_map_of;
    let mut session = Session::new(20, 6, 0);
    session.painter.set_paints_frames(true);
    session
        .painter
        .set_semantic_markers(Some(crate::Osc133Markers::boxed()));
    let prompt = FixedPrompt::new("~ ", "> ").with_right("RIGHT", false);

    session.paint(&prompt, "hi", "");

    assert_eq!(
        session.painter.frame_map_for_test(),
        Some(region_map_of(
            "
             0 |~ > hi         RIGHT|
               |PPIIBB.........RRRRR|
               |M   M $        M|
            "
        ))
    );
    assert_eq!(
        crate::painting::semantic_marks(session.painter.stdout.captured()),
        marks(&[
            ("133;A;k=i;redraw=0", "~ > "),
            (RIGHT_START, "RIGHT"),
            (INPUT_START, "hi")
        ])
    );
}

/// The input start reaches the terminal with the cursor on the buffer's
/// first column, also on the row that has the right prompt: OSC 633 takes
/// where the command starts from it. So the frame moves back from the
/// right prompt before it sends the marker, as the streaming painter
/// restores the cursor.
#[test]
fn the_input_start_is_sent_from_the_buffers_first_column() {
    let prompt = FixedPrompt::new("> ", "").with_right("RIGHT", false);

    for frames in [false, true] {
        let mut session = Session::new(20, 6, 0);
        session.painter.set_paints_frames(frames);
        session
            .painter
            .set_semantic_markers(Some(crate::Osc133Markers::boxed()));
        session.paint(&prompt, "hi", "");
        assert_eq!(session.painter.painted_frame.is_some(), frames);

        let sent = session.painter.stdout.captured();
        let marker = b"\x1b]133;B\x1b\\";
        let at = sent
            .windows(marker.len())
            .position(|bytes| bytes == marker)
            .expect("an input start");
        let mut screen = TestScreen::new(20, 6);
        screen.feed(&sent[..at]);
        assert_eq!(screen.cursor(), (2, 0), "frames: {frames}");
        assert_eq!(screen.row(0), "> ".to_owned() + &" ".repeat(13) + "RIGHT");
    }
}

/// One line that wraps onto more rows than the screen has, so the row of
/// the prompt is above it. The frame draws the rows that fit and sends no
/// prompt start, as both painters do for a buffer of many lines. The
/// streaming painter counts lines and not rows, takes the prompt to be on
/// screen, prints all of it from the top and lets the terminal scroll, with
/// the prompt start on a row that is gone by the end of the paint.
#[test]
fn only_the_frame_holds_back_the_prompt_start_of_a_wrapped_line_taller_than_the_screen() {
    let prompt = FixedPrompt::new("> ", "");
    let line = "0123456789abcdefghijklmnopqrstuvwxyz";

    let [streaming, frame] = marks_through_both(crate::Osc133Markers::boxed, (10, 3), &|s| {
        s.paint(&prompt, line, "");
    });

    assert_eq!(
        streaming,
        marks(&[(PROMPT_START, "> "), (INPUT_START, line)])
    );
    assert_eq!(frame, marks(&[(INPUT_START, &line[8..])]));
}

// Styles: what each painter leaves on screen in color.

/// What a paint in color holds besides the prompt.
#[derive(Clone, Copy, Default)]
struct Colored<'a> {
    before: &'a str,
    after: &'a str,
    hint: &'a str,
    status: &'a str,
    footer: &'a str,
}

impl Session {
    /// Paint `prompt` and what `paint` holds with coloring on: the prompt
    /// in its colors, and the styles in the other strings kept.
    fn paint_colored(&mut self, prompt: &FixedPrompt, paint: Colored<'_>) {
        let lines = PromptLines::new(
            prompt,
            PromptEditMode::Default,
            None,
            paint.before,
            paint.after,
            paint.hint,
        )
        .with_status(paint.status, true)
        .with_footer(paint.footer, true);
        super::tests::reserve_status(&mut self.painter, &lines);
        self.painter
            .repaint_buffer(prompt, &lines, PromptEditMode::Default, None, true, &None)
            .expect("repaint_buffer failed");
        self.screen.sync(self.painter.stdout.captured());
    }
}

/// As [`both_painters_through_the_frame`], for what the screen shows in
/// color: its rows as [`TestScreen::styled_rows`] writes them, without the
/// empty ones at the end.
fn styles_of_both_painters(
    output: &[&str],
    (width, height): (u16, u16),
    paint: &dyn Fn(&mut Session),
) -> [Vec<String>; 2] {
    [false, true].map(|frames| {
        let mut session = Session::after_output(width, height, output);
        session.painter.set_paints_frames(frames);
        paint(&mut session);
        assert_eq!(
            session.painter.painted_frame.is_some(),
            frames,
            "the frame painter did not draw the paint it was asked for"
        );
        let mut rows = session.screen.styled_rows();
        while rows.last().is_some_and(String::is_empty) {
            rows.pop();
        }
        rows
    })
}

/// The styled rows each painter leaves after one paint of `prompt` and
/// `paint` on an empty screen of `size`.
fn styles_of_a_paint(
    size: (u16, u16),
    prompt: &FixedPrompt,
    paint: Colored<'_>,
) -> [Vec<String>; 2] {
    styles_of_both_painters(&[], size, &|s| s.paint_colored(prompt, paint))
}

#[test]
fn the_prompt_and_the_indicator_show_in_their_colors_and_the_buffer_in_none() {
    let prompt = FixedPrompt::new("~ ", "> ");
    let paint = Colored {
        before: "l",
        after: "s",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((20, 6), &prompt, paint);

    assert_eq!(frame, streaming);
    assert_eq!(frame, ["{bright_green}~ {bright_cyan}> {}ls"]);
}

/// The left prompt brings a background and does not end it. The indicator
/// is drawn on it, the buffer is not, and nothing of it is left on the
/// rest of the row.
#[test]
fn a_style_the_left_prompt_leaves_open_reaches_the_indicator_and_ends_before_the_buffer() {
    let prompt = FixedPrompt::new("\x1b[44m~ ", "> ");
    let paint = Colored {
        before: "ls",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((20, 6), &prompt, paint);

    assert_eq!(frame, streaming);
    assert_eq!(
        frame,
        ["{bright_green on blue}~ {bright_cyan on blue}> {}ls"]
    );
}

/// A color the first row of the prompt opens holds on the second until the
/// prompt ends it, the prompt's own color with it.
#[rstest::rstest]
#[case::left_open("\x1b[31mdir\nmore ", "{red}more {bright_cyan}> {}ls")]
#[case::ended_on_the_first_row("\x1b[31mdir\x1b[0m\nmore ", "more {bright_cyan}> {}ls")]
fn a_color_of_the_first_prompt_row_holds_on_the_second_until_it_is_ended(
    #[case] left: &'static str,
    #[case] second_row: &str,
) {
    let prompt = FixedPrompt::new(left, "> ");
    let paint = Colored {
        before: "ls",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((20, 6), &prompt, paint);

    assert_eq!(frame, streaming);
    assert_eq!(frame, ["{red}dir", second_row]);
}

/// A background still open where a row of the prompt ends. The streaming
/// painter goes to the next row with a line break, which colors nothing.
/// The frame clears the rest of the row, and has the style off by then.
#[test]
fn a_background_open_at_the_end_of_a_prompt_row_stays_off_the_rest_of_the_row() {
    let prompt = FixedPrompt::new("\x1b[44mdir\nmore ", "> ");
    let paint = Colored {
        before: "ls",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((20, 6), &prompt, paint);

    assert_eq!(frame, streaming);
    assert_eq!(
        frame,
        [
            "{bright_green on blue}dir",
            "{bright_green on blue}more {bright_cyan on blue}> {}ls"
        ]
    );
}

/// Several styles on one line of a buffer that arrives drawn, as a history
/// search match does, with the cursor between two of them.
#[test]
fn a_drawn_buffer_shows_each_of_its_styles() {
    let prompt = FixedPrompt::new("", "> ");
    let paint = Colored {
        before: "\x1b[31mab\x1b[0m \x1b[1;34mcd\x1b[0m",
        after: "\x1b[4mef\x1b[0m",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((20, 6), &prompt, paint);

    assert_eq!(frame, streaming);
    assert_eq!(
        frame,
        ["{bright_cyan}> {red}ab{} {bold blue}cd{underline}ef"]
    );
}

#[test]
fn a_style_of_a_drawn_buffer_runs_on_over_a_soft_wrap() {
    let prompt = FixedPrompt::new("", "> ");
    let paint = Colored {
        before: "\x1b[41mabcdefghijkl\x1b[0m",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((10, 6), &prompt, paint);

    assert_eq!(frame, streaming);
    assert_eq!(frame, ["{bright_cyan}> {on red}abcdefgh", "{on red}ijkl"]);
}

#[test]
fn a_hint_shows_in_its_own_style() {
    let prompt = FixedPrompt::new("~ ", "> ");
    let paint = Colored {
        before: "ls",
        hint: "\x1b[2m -l\x1b[0m",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((20, 6), &prompt, paint);

    assert_eq!(frame, streaming);
    assert_eq!(frame, ["{bright_green}~ {bright_cyan}> {}ls{dim} -l"]);
}

/// Nothing ends a style between the buffer and the hint, so one the buffer
/// leaves open is the hint's too.
#[test]
fn a_style_the_buffer_leaves_open_reaches_the_hint_through_both_painters() {
    let prompt = FixedPrompt::new("", "> ");
    let paint = Colored {
        before: "\x1b[31mls",
        hint: " -l",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((20, 6), &prompt, paint);

    assert_eq!(frame, streaming);
    assert_eq!(frame, ["{bright_cyan}> {red}ls -l"]);
}

/// A background the last text of the block leaves open. The streaming
/// painter clears nothing after it. The frame clears the rest of the row
/// and the rows below, in no style: the screen is not filled with it.
#[rstest::rstest]
#[case::by_the_buffer("\x1b[41mab", "", "{bright_cyan}> {on red}ab")]
#[case::by_the_hint("ab", "\x1b[41m -l", "{bright_cyan}> {}ab{on red} -l")]
fn a_background_left_open_by_the_last_text_stays_off_the_screen_below(
    #[case] before: &str,
    #[case] hint: &str,
    #[case] row: &str,
) {
    let prompt = FixedPrompt::new("", "> ");
    let paint = Colored {
        before,
        hint,
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((10, 3), &prompt, paint);

    assert_eq!(frame, streaming);
    assert_eq!(frame, [row]);
}

#[test]
fn the_status_line_and_the_footer_show_in_their_own_styles() {
    let prompt = FixedPrompt::new("", "> ");
    let paint = Colored {
        before: "ls",
        status: "\x1b[31merror\x1b[0m: x",
        footer: "\x1b[2mf\x1b[0m",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((20, 6), &prompt, paint);

    assert_eq!(frame, streaming);
    assert_eq!(frame, ["{bright_cyan}> {}ls", "{red}error{}: x", "{dim}f"]);
}

/// The streaming painter ends no style between the hint and the status
/// line, so a hint that leaves one open colors the status line. The frame
/// starts the status line plain.
#[test]
fn only_the_streaming_painter_takes_a_style_the_hint_leaves_open_into_the_status_line() {
    let prompt = FixedPrompt::new("", "> ");
    let paint = Colored {
        before: "ls",
        hint: "\x1b[31m -l",
        status: "status",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((20, 6), &prompt, paint);

    assert_eq!(streaming, ["{bright_cyan}> {}ls{red} -l", "{red}status"]);
    assert_eq!(frame, ["{bright_cyan}> {}ls{red} -l", "status"]);
}

/// The streaming painter sends one reset after the status line and the
/// footer together, so a style the status line leaves open colors the
/// footer. The frame ends it after the status line.
#[test]
fn only_the_streaming_painter_takes_a_style_the_status_line_leaves_open_into_the_footer() {
    let prompt = FixedPrompt::new("", "> ");
    let paint = Colored {
        before: "ls",
        status: "\x1b[31merror",
        footer: "plain",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((20, 6), &prompt, paint);

    assert_eq!(
        streaming,
        ["{bright_cyan}> {}ls", "{red}error", "{red}plain"]
    );
    assert_eq!(frame, ["{bright_cyan}> {}ls", "{red}error", "plain"]);
}

/// A status line of two lines with a background open over its line break:
/// on the text of both rows and on the rest of neither.
#[test]
fn a_background_open_over_the_line_break_of_a_status_line_stays_off_the_rest_of_the_row() {
    let prompt = FixedPrompt::new("", "> ");
    let paint = Colored {
        before: "ls",
        status: "\x1b[41merror\nhelp",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((10, 6), &prompt, paint);

    assert_eq!(frame, streaming);
    assert_eq!(
        frame,
        ["{bright_cyan}> {}ls", "{on red}error", "{on red}help"]
    );
}

/// The right prompt in its color, and in what it brings itself, which
/// ends with it.
#[rstest::rstest]
#[case::plain("RIGHT", "{purple}RIGHT")]
#[case::with_a_background_of_its_own("\x1b[44mRIGHT", "{purple on blue}RIGHT")]
fn the_right_prompt_shows_in_its_color(#[case] right: &'static str, #[case] drawn: &str) {
    let prompt = FixedPrompt::new("~ ", "> ").with_right(right, false);
    let paint = Colored {
        before: "l",
        after: "s",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((20, 6), &prompt, paint);

    assert_eq!(frame, streaming);
    assert_eq!(
        frame,
        [format!(
            "{{bright_green}}~ {{bright_cyan}}> {{}}ls         {drawn}"
        )]
    );
}

/// The streaming painter prints the right prompt before it resets the
/// style of the left one, so whatever the left prompt leaves open besides
/// its foreground shows on the right prompt. In the frame the right prompt
/// has cells of its own, in its own color alone.
#[rstest::rstest]
#[case::bold("\x1b[1m~ ", "bold ", "bold ", "")]
#[case::a_background("\x1b[44m~ ", "", "", " on blue")]
fn only_the_streaming_painter_draws_the_right_prompt_in_what_the_left_prompt_leaves_open(
    #[case] left: &'static str,
    #[case] bold: &str,
    #[case] right_bold: &str,
    #[case] on: &str,
) {
    let prompt = FixedPrompt::new(left, "> ").with_right("RIGHT", false);
    let paint = Colored {
        before: "ls",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((20, 6), &prompt, paint);

    let text = format!("{{{bold}bright_green{on}}}~ {{{bold}bright_cyan{on}}}> {{}}ls         ");
    assert_eq!(
        streaming,
        [format!("{text}{{{right_bold}purple{on}}}RIGHT")]
    );
    assert_eq!(frame, [format!("{text}{{purple}}RIGHT")]);
}

/// The same on the last of two prompt rows.
#[test]
fn only_the_streaming_painter_draws_a_right_prompt_on_the_last_row_in_the_left_prompts_style() {
    let prompt = FixedPrompt::new("\x1b[1mdir\n", "> ").with_right("RIGHT", true);
    let paint = Colored {
        before: "ls",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((20, 6), &prompt, paint);

    assert_eq!(
        streaming,
        [
            "{bold bright_green}dir",
            "{bold bright_cyan}> {}ls           {bold purple}RIGHT"
        ]
    );
    assert_eq!(
        frame,
        [
            "{bold bright_green}dir",
            "{bold bright_cyan}> {}ls           {purple}RIGHT"
        ]
    );
}

/// The right prompt on the first of two prompt rows, which the frame
/// writes between the two rows of the left prompt. It is beside styled
/// text and neither takes the other's style: the right prompt is not bold,
/// and the second row of the prompt still is.
#[test]
fn a_right_prompt_above_the_last_prompt_row_leaves_the_left_prompt_its_style() {
    let prompt = FixedPrompt::new("\x1b[1mdir\n", "> ").with_right("RIGHT", false);
    let paint = Colored {
        before: "ls",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((20, 6), &prompt, paint);

    let second_row = "{bold bright_cyan}> {}ls";
    assert_eq!(
        streaming,
        [
            "{bold bright_green}dir{}            {bold purple}RIGHT",
            second_row
        ]
    );
    assert_eq!(
        frame,
        [
            "{bold bright_green}dir{}            {purple}RIGHT",
            second_row
        ]
    );
}

/// A prompt of three rows on a screen of three, so its first row, where
/// the prompt's color is turned on, is above the screen. The streaming
/// painter sends the color ahead of the rows it does print. The frame has
/// it in the cells of every row.
#[test]
fn a_color_the_prompt_opened_above_the_screen_is_on_the_rows_shown() {
    let prompt = FixedPrompt::new("a\nb\n", "> ");
    let paint = Colored {
        before: "1\n2",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((10, 3), &prompt, paint);

    assert_eq!(frame, streaming);
    assert_eq!(frame, ["{bright_green}b", "{bright_cyan}> {}1", "2"]);
}

/// One styled line that wraps onto more rows than the screen has. Its
/// style is turned on at its start, on a row above the screen.
#[test]
fn a_wrapped_line_that_starts_above_the_screen_keeps_its_style() {
    let prompt = FixedPrompt::new("", "> ");
    let paint = Colored {
        before: "\x1b[31m0123456789abcdefghijklmnopqrstuvwxyz\x1b[0m",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((10, 3), &prompt, paint);

    assert_eq!(frame, streaming);
    assert_eq!(
        frame,
        ["{red}89abcdefgh", "{red}ijklmnopqr", "{red}stuvwxyz"]
    );
}

/// A style turned on in a line above the screen and still on in the lines
/// shown, in a buffer that arrives drawn. The streaming painter cuts the
/// lines above the screen out of the text, the escape with them. The
/// frame has the style in the cells.
#[test]
fn only_the_frame_keeps_a_style_a_drawn_buffer_opened_in_a_line_above_the_screen() {
    let prompt = FixedPrompt::new("", "> ");
    let paint = Colored {
        before: "\x1b[31m1\n2\n3\n4\n5\x1b[0m",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_a_paint((10, 3), &prompt, paint);

    assert_eq!(streaming, ["3", "4", "5"]);
    assert_eq!(frame, ["{red}3", "{red}4", "{red}5"]);
}

/// The exit path prints the text after the cursor again and puts the right
/// prompt back, each in its style, and takes the status line away.
#[test]
fn the_exit_paint_keeps_the_styles_of_what_it_leaves() {
    let prompt = FixedPrompt::new("~ ", "> ").with_right("RIGHT", false);
    let paint = Colored {
        before: "\x1b[31ma\x1b[0m",
        after: "\x1b[34mb\x1b[0m\nc",
        status: "\x1b[31mstatus\x1b[0m",
        ..Colored::default()
    };

    let [streaming, frame] = styles_of_both_painters(&[], (20, 6), &|s| {
        s.paint_colored(&prompt, paint);
        s.painter.move_cursor_to_end().expect("the exit failed");
        s.screen.sync(s.painter.stdout.captured());
    });

    assert_eq!(frame, streaming);
    assert_eq!(
        frame,
        [
            "{bright_green}~ {bright_cyan}> {red}a{blue}b{}         {purple}RIGHT",
            "c"
        ]
    );
}

// An open menu as rows of the frame, on 20 columns unless a test says
// otherwise.

/// What a paint under an open menu holds besides the prompt and the menu.
#[derive(Clone, Copy, Default)]
struct UnderMenu<'a> {
    before: &'a str,
    after: &'a str,
    hint: &'a str,
    status: &'a str,
    footer: &'a str,
    colored: bool,
}

/// A menu that draws `rows` whatever it is asked for, books as many rows
/// as that has, and needs one of them.
fn fixed_menu(rows: &str) -> ReedlineMenu {
    ReedlineMenu::EngineCompleter(Box::new(super::tests::TestMenu::new(rows)))
}

impl Session {
    /// Paint `prompt` and what `paint` holds with `menu` open, the rows of
    /// the status line and the footer set aside as the engine sets them
    /// aside before a paint with an active menu: measured without the hint,
    /// which such a paint does not draw.
    fn paint_under_menu(
        &mut self,
        prompt: &FixedPrompt,
        paint: UnderMenu<'_>,
        menu: &ReedlineMenu,
    ) {
        let lines = PromptLines::new(
            prompt,
            PromptEditMode::Default,
            None,
            paint.before,
            paint.after,
            paint.hint,
        )
        .with_status(paint.status, paint.colored)
        .with_footer(paint.footer, paint.colored);
        let width = self.painter.screen_width();
        let block_rows = lines
            .required_lines(width, false, Some(menu))
            .saturating_sub(menu.menu_required_lines(width));
        let room = self.painter.status_room(block_rows);
        self.painter.reserve_status_and_footer_rows(
            lines.status_rows(width),
            lines.footer_rows(width),
            room,
        );
        self.painter
            .repaint_buffer(
                prompt,
                &lines,
                PromptEditMode::Default,
                Some(menu),
                paint.colored,
                &None,
            )
            .expect("repaint_buffer failed");
        self.screen.sync(self.painter.stdout.captured());
    }
}

/// What both painters leave after one paint of `paint` under `menu` and
/// `> `, below one row of host output, which the frame has to draw itself.
fn under_menu_through_both(
    size: (u16, u16),
    paint: UnderMenu<'_>,
    menu: &ReedlineMenu,
) -> [(Vec<String>, (u16, u16)); 2] {
    let prompt = FixedPrompt::new("> ", "");
    both_painters_through_the_frame(&["out"], size, &|s| {
        s.paint_under_menu(&prompt, paint, menu);
    })
}

/// `rows` as owned strings, to compare with what a session shows.
fn owned(rows: &[&str]) -> Vec<String> {
    rows.iter().map(|row| (*row).to_owned()).collect()
}

/// A menu opens on the row below the cursor's. The hint is not drawn while
/// it is open.
#[test]
fn a_menu_opens_below_the_cursors_row_and_hides_the_hint() {
    let paint = UnderMenu {
        before: "pwd",
        hint: " hint",
        ..UnderMenu::default()
    };

    let [streaming, frame] = under_menu_through_both((20, 8), paint, &fixed_menu("m1\nm2"));

    assert_eq!(frame, streaming);
    assert_eq!(frame, (owned(&["out", "> pwd", "m1", "m2"]), (5, 1)));
}

/// The text after the cursor stays on the cursor's row and goes from every
/// row below it, whether a line break or a wrap put it there. A line that
/// fills the width leaves the cursor on the next row, and the menu opens
/// below that one.
#[rstest::rstest]
#[case::lines_below_the_cursor("a", "b\nc\nd", &["out", "> ab", "m1", "m2"], (3, 1))]
#[case::a_line_that_wraps_after_the_cursor(
    "abc",
    "defghijklmnopqrstuvwxyz",
    &["out", "> abcdefghijklmnopqr", "m1", "m2"],
    (5, 1)
)]
#[case::a_line_that_fills_the_width(
    "abcdefghijklmnopqr",
    "",
    &["out", "> abcdefghijklmnopqr", "", "m1", "m2"],
    (0, 2)
)]
#[case::the_cursor_on_the_last_of_three_lines("a\nb\nc", "", &["out", "> a", "b", "c", "m1", "m2"], (1, 3))]
fn a_menu_takes_the_rows_below_the_cursors_row(
    #[case] before: &str,
    #[case] after: &str,
    #[case] rows: &[&str],
    #[case] cursor: (u16, u16),
) {
    let paint = UnderMenu {
        before,
        after,
        ..UnderMenu::default()
    };

    let [streaming, frame] = under_menu_through_both((20, 8), paint, &fixed_menu("m1\nm2"));

    assert_eq!(frame, streaming);
    assert_eq!(frame, (owned(rows), cursor));
}

/// The status line and the footer sit between the cursor's row and the
/// menu, each only with a row to spare below the rows the menu books. A
/// buffer of one row and a menu of two: the footer gives way on five rows,
/// the status line on four.
#[rstest::rstest]
#[case::room_for_both(6, &["out", "> a", "status", "footer", "m1", "m2"])]
#[case::the_footer_gives_way(5, &["out", "> a", "status", "m1", "m2"])]
#[case::the_status_line_gives_way(4, &["out", "> a", "m1", "m2"])]
fn the_footer_then_the_status_line_give_way_to_a_menu(#[case] height: u16, #[case] rows: &[&str]) {
    let paint = UnderMenu {
        before: "a",
        status: "status",
        footer: "footer",
        ..UnderMenu::default()
    };

    let [streaming, frame] = under_menu_through_both((20, height), paint, &fixed_menu("m1\nm2"));

    assert_eq!(frame, streaming);
    assert_eq!(frame.0, rows);
}

/// A prompt on the last row scrolls up by the rows the menu takes, and the
/// second paint of the same moves nothing.
#[test]
fn a_menu_at_the_bottom_of_the_screen_scrolls_into_view_once() {
    let prompt = FixedPrompt::new("> ", "");
    let menu = fixed_menu("m1\nm2");
    let paint = UnderMenu {
        before: "a",
        ..UnderMenu::default()
    };

    let [streaming, frame] =
        both_painters_through_the_frame(&["o1", "o2", "o3", "o4", "o5"], (20, 6), &|s| {
            s.paint_under_menu(&prompt, paint, &menu);
            s.paint_under_menu(&prompt, paint, &menu);
        });

    assert_eq!(frame, streaming);
    assert_eq!(
        frame,
        (
            owned(&["o1", "o2", "o3", "o4", "o5", "> a", "m1", "m2"]),
            (3, 3)
        )
    );
}

/// With lines of the buffer below the cursor's row the painters scroll by
/// different amounts. The streaming painter makes room for the whole
/// buffer and the menu, though the menu is drawn over the lines below the
/// cursor, and leaves as many rows empty under it. The frame makes room
/// for the taller of what it draws now and what it draws once the menu
/// closes, three rows either way here: never for the two added up.
#[test]
fn only_the_frame_scrolls_for_no_more_than_the_taller_of_buffer_and_menu() {
    let prompt = FixedPrompt::new("> ", "");
    let menu = fixed_menu("m1\nm2");
    let paint = UnderMenu {
        before: "a",
        after: "\nb\nc",
        ..UnderMenu::default()
    };

    let [streaming, frame] =
        both_painters_through_the_frame(&["o1", "o2", "o3", "o4", "o5"], (20, 6), &|s| {
            s.paint_under_menu(&prompt, paint, &menu);
        });

    let rows = owned(&["o1", "o2", "o3", "o4", "o5", "> a", "m1", "m2"]);
    assert_eq!(streaming, (rows.clone(), (3, 1)));
    assert_eq!(frame, (rows, (3, 3)));
}

/// A menu that closes leaves none of its rows, nor the status line that
/// was above it.
#[test]
fn a_menu_that_closes_leaves_nothing_on_screen() {
    let prompt = FixedPrompt::new("> ", "");
    let menu = fixed_menu("m1\nm2\nm3");
    let paint = UnderMenu {
        before: "a",
        status: "status",
        ..UnderMenu::default()
    };

    let [streaming, frame] = both_painters_through_the_frame(&["out"], (20, 8), &|s| {
        s.paint_under_menu(&prompt, paint, &menu);
        s.paint(&prompt, "a", "");
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame, (owned(&["out", "> a"]), (3, 1)));
}

/// A menu that draws fewer rows than on the paint before leaves none of
/// the rows it gave up, and one with shorter rows nothing behind them.
#[test]
fn a_menu_that_shrinks_leaves_nothing_of_the_larger_one() {
    let prompt = FixedPrompt::new("> ", "");
    let paint = UnderMenu {
        before: "a",
        ..UnderMenu::default()
    };

    let [streaming, frame] = both_painters_through_the_frame(&["out"], (20, 8), &|s| {
        s.paint_under_menu(&prompt, paint, &fixed_menu("long1\nlong2\nlong3\nlong4"));
        s.paint_under_menu(&prompt, paint, &fixed_menu("m1\nm2"));
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame, (owned(&["out", "> a", "m1", "m2"]), (3, 1)));
}

/// With coloring off the escape sequences a menu left in its text are
/// taken out by either painter, and with it on they color its cells.
#[test]
fn a_menu_is_colored_only_while_coloring_is_on() {
    let prompt = FixedPrompt::new("> ", "");
    let menu = fixed_menu("\x1b[7mm1\x1b[0m m2\n\x1b[33mm3\x1b[0m");
    let paint = |colored| UnderMenu {
        before: "a",
        colored,
        ..UnderMenu::default()
    };

    let [streaming, frame] = styles_of_both_painters(&[], (20, 6), &|s| {
        s.paint_under_menu(&prompt, paint(true), &menu);
    });
    assert_eq!(frame, streaming);
    assert_eq!(
        frame,
        ["{bright_green}> {}a", "{inverse}m1{} m2", "{yellow}m3"]
    );

    let [streaming, frame] = styles_of_both_painters(&[], (20, 6), &|s| {
        s.paint_under_menu(&prompt, paint(false), &menu);
    });
    assert_eq!(frame, streaming);
    assert_eq!(frame, ["> a", "m1 m2", "m3"]);
}

/// A style the buffer leaves on does not reach the menu through the frame,
/// which lays the menu out apart. The streaming painter prints the menu in
/// whatever is on.
#[test]
fn only_the_streaming_painter_takes_a_style_the_buffer_leaves_open_into_a_menu() {
    let prompt = FixedPrompt::new("> ", "");
    let paint = UnderMenu {
        before: "\x1b[31ma",
        colored: true,
        ..UnderMenu::default()
    };

    let [streaming, frame] = styles_of_both_painters(&[], (20, 6), &|s| {
        s.paint_under_menu(&prompt, paint, &fixed_menu("m1"));
    });

    assert_eq!(streaming, ["{bright_green}> {red}a", "{red}m1"]);
    assert_eq!(frame, ["{bright_green}> {red}a", "m1"]);
}

/// The right prompt stays while a menu is open. The streaming painter
/// measures the row with the hint, which it does not draw under a menu,
/// and hides a right prompt that has room.
#[test]
fn only_the_frame_keeps_a_right_prompt_that_a_hint_not_drawn_would_reach() {
    let prompt = FixedPrompt::new("> ", "").with_right("RIGHT", false);
    let menu = fixed_menu("m1");
    let paint = |hint| UnderMenu {
        before: "abc",
        hint,
        ..UnderMenu::default()
    };
    let through_both = |hint| {
        both_painters_through_the_frame(&[], (20, 6), &|s| {
            s.paint_under_menu(&prompt, paint(hint), &menu);
        })
    };

    let [streaming, frame] = through_both("");
    assert_eq!(frame, streaming);
    assert_eq!(frame.0, ["> abc          RIGHT", "m1"]);

    let [streaming, frame] = through_both("0123456789abcdef");
    assert_eq!(streaming.0, ["> abc", "m1"]);
    assert_eq!(frame.0, ["> abc          RIGHT", "m1"]);
}

/// A buffer of more rows than the screen has, with the cursor on its last
/// line. The frame shows the cursor's row and, below it, the rows the menu
/// needs. The streaming painter cuts the buffer above the cursor's line,
/// leaves the cursor on a row of the menu, and draws from the top row over
/// what the host printed.
#[rstest::rstest]
#[case::the_cursor_on_the_last_line("1\n2\n3\n4\n5\n6", "", &["4", "5", "6", "m1"], &["4", "5", "m1", "m2"])]
#[case::the_cursor_on_a_line_in_the_middle("1\n2\n3\n4", "\n5\n6", &["2", "3", "4", "m1"], &["2", "3", "m1", "m2"])]
fn only_the_frame_keeps_the_cursors_row_of_a_tall_buffer_above_a_menu(
    #[case] before: &str,
    #[case] after: &str,
    #[case] frame_rows: &[&str],
    #[case] streaming_rows: &[&str],
) {
    let prompt = FixedPrompt::new("> ", "");
    let menu = fixed_menu("m1\nm2");
    let paint = UnderMenu {
        before,
        after,
        ..UnderMenu::default()
    };

    let [streaming, frame] = [false, true].map(|frames| {
        let mut session = Session::after_output(20, 4, &["out"]);
        session.painter.set_paints_frames(frames);
        session.paint_under_menu(&prompt, paint, &menu);
        (session.screen.rows(), session.screen.cursor())
    });

    assert_eq!(frame, (owned(frame_rows), (1, 2)));
    assert_eq!(streaming, (owned(streaming_rows), (1, 3)));
}

/// The rows a menu needs stay with the cursor's row, and rows above the
/// cursor's go for them: a buffer that fills the screen with a menu that
/// needs two rows.
#[test]
fn the_rows_a_menu_needs_stay_below_the_cursors_row_of_a_tall_buffer() {
    let mut session = Session::after_output(20, 4, &["out"]);
    session.painter.set_paints_frames(true);
    let menu = ReedlineMenu::EngineCompleter(Box::new(
        super::tests::TestMenu::new("m1\nm2\nm3").with_min_rows(2),
    ));
    let paint = UnderMenu {
        before: "1\n2\n3\n4",
        ..UnderMenu::default()
    };

    session.paint_under_menu(&FixedPrompt::new("> ", ""), paint, &menu);

    assert_eq!(session.screen.rows(), ["3", "4", "m1", "m2"]);
    assert_eq!(session.screen.cursor(), (1, 1));
}

/// A buffer taller than the screen with the cursor on its first line. The
/// cursor's row and the menu would fit where the prompt is, but the lines
/// the menu covers fill the screen once it closes, so the frame makes
/// room for them and the prompt goes to the top row, what the host
/// printed into the scrollback. The streaming painter ends on the same
/// screen: it counts the covered lines too, and takes the paint for one
/// that fills the screen.
#[test]
fn a_menu_over_a_buffer_taller_than_the_screen_moves_the_prompt_to_the_top() {
    let paint = UnderMenu {
        before: "1",
        after: "\n2\n3\n4\n5\n6",
        ..UnderMenu::default()
    };

    let [streaming, frame] = under_menu_through_both((20, 4), paint, &fixed_menu("m1\nm2"));

    assert_eq!(frame, streaming);
    assert_eq!(frame, (owned(&["out", "> 1", "m1", "m2"]), (3, 0)));
}

/// The lines a menu covers are drawn again when it closes. Room was made
/// for them when it opened, so closing it scrolls nothing: four rows for
/// the buffer here, where the cursor's row and the menu take three.
#[test]
fn closing_a_menu_over_lines_of_the_buffer_scrolls_nothing() {
    let prompt = FixedPrompt::new("> ", "");
    let paint = UnderMenu {
        before: "a",
        after: "\nb\nc\nd",
        ..UnderMenu::default()
    };
    let mut session = Session::after_output(20, 6, &["o1", "o2", "o3", "o4", "o5"]);
    session.painter.set_paints_frames(true);

    session.paint_under_menu(&prompt, paint, &fixed_menu("m1\nm2"));
    assert_eq!(session.screen.rows(), ["o4", "o5", "> a", "m1", "m2", ""]);
    let scrolled = session.screen.scrolled();

    session.paint(&prompt, "a", "\nb\nc\nd");
    assert_eq!(session.screen.rows(), ["o4", "o5", "> a", "b", "c", "d"]);
    assert_eq!(session.screen.scrolled(), scrolled);
}

/// A menu that draws more rows than it is asked for. The frame cuts it to
/// its area, which ends with the screen. The streaming painter prints all
/// of it and the terminal scrolls, the prompt with it.
#[test]
fn only_the_frame_cuts_a_menu_that_draws_past_the_rows_it_was_asked_for() {
    let paint = UnderMenu {
        before: "a",
        ..UnderMenu::default()
    };

    let [streaming, frame] =
        under_menu_through_both((20, 4), paint, &fixed_menu("1\n2\n3\n4\n5\n6"));

    assert_eq!(frame, (owned(&["out", "> a", "1", "2", "3"]), (3, 0)));
    assert_eq!(streaming.0, ["out", "> a", "1", "2", "3", "4", "5", "6"]);
}

/// The frame of a paint with a menu holds the menu's rows as its own, and
/// the area they are.
#[test]
fn the_rows_of_a_menu_are_cells_of_the_frame() {
    let mut session = Session::new(20, 8, 0);
    session.painter.set_paints_frames(true);
    let paint = UnderMenu {
        before: "a",
        status: "status",
        ..UnderMenu::default()
    };

    session.paint_under_menu(&FixedPrompt::new("> ", ""), paint, &fixed_menu("m1\nm2"));

    assert_eq!(
        session.painter.frame_map_for_test(),
        Some(crate::painting::frame::region_map_of(
            "
             0 |> a|
               |PPB|
               |   $|
             1 |status|
               |SSSSSS|
             2 |m1|
               |NN|
             3 |m2|
               |NN|
            "
        ))
    );
}

// What a menu is told before a paint: with the frame painter on it is
// measured on the frame that paint draws.

/// The rows a menu is told it has left are the rows the layout then asks
/// it for, and the cursor it is told is where the paint puts the cursor.
/// `estimate` says whether the streaming painter's own answers, which a
/// menu gets with the switch off, are the same: its rows count the prompt
/// alone, and its cursor column gives a tab no width.
#[rstest::rstest]
#[case::one_row("> ", "ab", "", true)]
#[case::a_prompt_of_two_rows("~/dir\n> ", "ab", "", true)]
// The estimate counts the column from the prompt's text, a row up.
#[case::a_prompt_ending_in_a_newline("~/dir\n", "ab", "", false)]
#[case::the_last_of_three_lines("> ", "a\nb\nc", "", false)]
#[case::the_first_of_three_lines("> ", "a", "\nb\nc", true)]
#[case::an_empty_last_line("> ", "a\n", "", false)]
#[case::a_line_that_wraps("> ", "0123456789abcdefghijklmn", "", false)]
#[case::a_line_that_fills_the_width("> ", "0123456789abcdefgh", "", false)]
#[case::a_wide_grapheme_at_the_margin("> ", "0123456789abcdefgあb", "", false)]
#[case::a_tab("> ", "a\tb", "", false)]
fn a_menu_is_told_the_rows_and_the_cursor_of_the_frame_it_is_drawn_in(
    #[case] left: &'static str,
    #[case] before: &str,
    #[case] after: &str,
    #[case] estimate: bool,
) {
    let prompt = FixedPrompt::new(left, "");
    let mut session = Session::new(20, 8, 0);
    session.painter.set_paints_frames(true);
    let lines = Session::lines(&prompt, before, after);
    let streaming_rows = session.painter.remaining_lines_after_scroll();

    let block = session.painter.measure_block_under_menu(
        &prompt,
        &lines,
        None,
        crate::MenuPlacement::Block,
        false,
    );
    let told = session.painter.remaining_lines_after_scroll();
    session.paint_under_menu(
        &prompt,
        UnderMenu {
            before,
            after,
            ..UnderMenu::default()
        },
        &fixed_menu("m1"),
    );

    let (rows, asked) = session.painter.frame_menu_for_test().expect("a menu");
    assert_eq!(told, asked);
    assert_eq!(block.rows, rows.start);
    let (column, row) = session.screen.cursor();
    let prompt_rows = session.painter.prompt_height;
    assert_eq!(block.cursor, (column, row + 1 - prompt_rows));

    let estimated = (
        lines.cursor_pos(20),
        // What the streaming painter answers once it has drawn the prompt.
        8 - prompt_rows,
    );
    assert_eq!(estimated == (block.cursor, told), estimate);
    // Nothing was measured before, and the answer is for one paint.
    assert_eq!(streaming_rows, 8);
    assert_eq!(session.painter.remaining_lines_after_scroll(), estimated.1);
}

/// With the switch off nothing is measured: a menu gets the streaming
/// painter's answers, as it does on `main`.
#[test]
fn without_a_measure_a_menu_is_told_the_rows_below_the_prompt() {
    let mut session = Session::new(20, 8, 0);
    let prompt = FixedPrompt::new("> ", "");

    session.paint(&prompt, "a\nb\nc", "");

    assert_eq!(session.painter.remaining_lines_after_scroll(), 7);
}

/// The status line and the footer are counted for a menu's room as the
/// frame lays them out: a wide grapheme that does not fit the end of a
/// row wraps, and leaves the row a column short.
#[rstest::rstest]
#[case::none("", 0)]
#[case::one_row("status", 1)]
#[case::two_lines("error\nhelp", 2)]
#[case::a_row_that_fills_the_width("0123456789abcdefghij", 1)]
#[case::a_wide_grapheme_that_wraps("0123456789abcdefghiあ", 2)]
#[case::two_rows_a_column_short_each("0123456789abcdefghiあ0123456789abcdefgあb", 3)]
fn the_rows_of_a_status_line_are_counted_as_the_frame_lays_it_out(
    #[case] status: &str,
    #[case] rows: u16,
) {
    let session = Session::new(20, 8, 0);

    assert_eq!(session.painter.frame_rows_of(status), rows);
}

/// Leaving the line with a menu still open: the exit path takes the menu
/// and the status line away and puts back the lines of the buffer the menu
/// was drawn over.
#[test]
fn the_exit_paint_takes_a_menu_away_and_puts_back_the_lines_it_covered() {
    let prompt = FixedPrompt::new("> ", "");
    let menu = fixed_menu("m1\nm2\nm3");
    let paint = UnderMenu {
        before: "a",
        after: "b\nc\nd",
        status: "status",
        ..UnderMenu::default()
    };

    let [streaming, frame] = both_painters_through_the_frame(&["out"], (20, 8), &|s| {
        s.paint_under_menu(&prompt, paint, &menu);
        s.painter.move_cursor_to_end().expect("the exit failed");
        s.screen.sync(s.painter.stdout.captured());
    });

    assert_eq!(frame, streaming);
    assert_eq!(frame.0, ["out", "> ab", "c", "d"]);
}

// A frame paint writes over the frame before it what differs, as long as
// the screen still shows that frame.

/// What `paint` sends to the terminal.
fn sent_by(session: &mut Session, paint: impl FnOnce(&mut Session)) -> String {
    let before = session.painter.stdout.captured().len();
    paint(session);
    String::from_utf8_lossy(&session.painter.stdout.captured()[before..]).into_owned()
}

/// A keystroke at the end of the second line: the grapheme is sent, and
/// neither the line before it nor the prompt on the row above.
#[test]
fn a_keystroke_sends_the_grapheme_typed_and_nothing_around_it() {
    let prompt = FixedPrompt::new("> ", "");
    let mut s = Session::after_output(20, 6, &["out"]);
    s.painter.set_paints_frames(true);
    s.paint(&prompt, "ab\ncd", "");

    let sent = sent_by(&mut s, |s| s.paint(&prompt, "ab\ncde", ""));

    assert!(sent.contains("\x1b[?25le\x1b[4G"), "{sent:?}");
    assert!(!sent.contains("cd"), "{sent:?}");
    assert!(!sent.contains("> ab"), "{sent:?}");
    assert_eq!(s.screen.rows()[..3], ["out", "> ab", "cde"]);
    assert_eq!(s.screen.cursor(), (3, 2));
}

/// Whatever may have drawn on the screen since the last paint, the next
/// one writes every row: the painter cannot know what the rows hold.
#[rstest::rstest]
#[case::a_message_above_the_prompt(|s: &mut Session| s.commit(&["msg"]))]
#[case::a_resize(|s: &mut Session| s.painter.handle_resize(20, 4))]
#[case::a_host_that_took_the_terminal(|s: &mut Session| s.painter.invalidate_prompt_start_row())]
#[case::a_completer_that_says_it_took_the_terminal(|s: &mut Session| {
    s.painter.terminal_taken_signal().took_terminal();
})]
// The window has another height and the event of it is not read yet.
#[case::a_resize_not_heard_of_yet(|s: &mut Session| s.painter.stdout.terminal_is_now((20, 5)))]
// As `Painter::clear_screen` does it, which then asks the terminal for its
// size, and a test has none to ask.
#[case::a_cleared_screen(|s: &mut Session| {
    let cleared = s.painter.stdout.queue(Clear(ClearType::All));
    cleared.and_then(|out| out.flush()).expect("the clear failed");
    s.screen.sync(s.painter.stdout.captured());
})]
#[case::a_new_prompt(|s: &mut Session| {
    s.painter
        .initialize_prompt_position_with_size((20, 4), None)
        .expect("no cursor to anchor by");
})]
fn a_paint_after_anything_else_drew_writes_every_row(#[case] between: fn(&mut Session)) {
    let prompt = FixedPrompt::new("> ", "");
    // On the last row, where a message scrolls the screen and leaves the
    // prompt on the row it was on.
    let mut s = Session::after_output(20, 4, &["o1", "o2", "o3"]);
    s.painter.set_paints_frames(true);
    s.paint(&prompt, "ab", "");
    assert_eq!(
        sent_by(&mut s, |s| s.paint(&prompt, "ab", ""))
            .matches("> ab")
            .count(),
        0
    );

    between(&mut s);
    let sent = sent_by(&mut s, |s| s.paint(&prompt, "ab", ""));

    assert_eq!(sent.matches("> ab").count(), 1, "{sent:?}");
    assert!(s.screen.rows().contains(&"> ab".to_owned()));
}

/// A line more on the last row scrolls the screen. The rows of the frame
/// before go up with it, so they are still what the screen shows, and
/// only the new row is written, from the cursor.
#[test]
fn rows_the_screen_scrolled_up_are_not_written_again() {
    let prompt = FixedPrompt::new("> ", "");
    let mut s = Session::after_output(20, 3, &["o1", "o2"]);
    s.painter.set_paints_frames(true);
    s.paint(&prompt, "ab", "");

    let sent = sent_by(&mut s, |s| s.paint(&prompt, "ab\ncd", ""));

    assert!(!sent.contains("> ab"), "{sent:?}");
    assert_eq!(s.screen.rows(), ["o2", "> ab", "cd"]);
    assert_eq!(s.screen.cursor(), (2, 2));
}

/// A terminal that moved the prompt a row down without a word, as one
/// does that puts a line in above it: the painter still takes the prompt
/// for where it asked last. Lines typed after that are written from the
/// cursor and scroll the screen where it ends, so all of them show. Going
/// by the anchor, the two more lines fit and the last is never drawn.
#[test]
fn a_prompt_the_terminal_moved_still_gets_the_rows_it_grows_by() {
    let prompt = FixedPrompt::new("> ", "");
    let mut s = Session::after_output(20, 4, &["o1"]);
    s.painter.set_paints_frames(true);
    s.paint(&prompt, "ab", "");
    // A line inserted on the first row, and the cursor taken along.
    s.host_output(b"\x1b7\x1b[H\x1b[L\x1b8\x1b[B");
    assert_eq!(s.screen.rows()[..3], ["", "o1", "> ab"]);

    s.paint(&prompt, "ab\ncd\nef", "");

    assert_eq!(s.screen.rows(), ["o1", "> ab", "cd", "ef"]);
    assert_eq!(s.screen.cursor(), (2, 3));
}

// A frame prompt is drawn from the cursor: its screen row is not asked for
// when it starts, and only by what needs it after.

/// A session whose prompt was started the way `read_line` starts one, with
/// the frame painter: `output` above it, each a line, and then `unended`,
/// which does not end its line.
fn from_the_cursor(width: u16, height: u16, output: &[&str], unended: &str) -> Session {
    let mut s = Session::after_output(width, height, output);
    s.host_output(unended.as_bytes());
    s.painter.set_paints_frames(true);
    s.painter
        .initialize_prompt_position_with_size((width, height), None)
        .expect("the prompt did not start");
    s
}

/// The prompt starts on the row the cursor is on, or on the next one where
/// output is left on that row, and the terminal is not asked where the
/// cursor is: not for the start, and not for the lines typed after.
#[rstest::rstest]
#[case::on_an_empty_row(6, &["out"], "", &["out", "> x", "y"])]
#[case::below_output_that_did_not_end_its_line(6, &["out"], "abc", &["out", "abc", "> x", "y"])]
#[case::on_the_last_row(3, &["o1", "o2"], "", &["o2", "> x", "y"])]
#[case::below_output_left_on_the_last_row(3, &["o1", "o2"], "abc", &["abc", "> x", "y"])]
fn a_frame_prompt_starts_at_the_cursor_and_asks_for_no_row(
    #[case] height: u16,
    #[case] output: &[&str],
    #[case] unended: &str,
    #[case] rows: &[&str],
) {
    let prompt = FixedPrompt::new("> ", "");
    let mut s = from_the_cursor(20, height, output, unended);

    s.paint(&prompt, "x", "");
    s.paint(&prompt, "x\ny", "");

    assert_eq!(s.screen.rows()[..rows.len()], *rows);
    assert_eq!(s.painter.cursor_queries_for_test(), 0);
}

/// A message printed above a prompt drawn from the cursor takes the
/// prompt's rows, and the prompt is drawn below it, with no row asked for.
#[test]
fn a_message_above_a_prompt_drawn_from_the_cursor_asks_for_no_row() {
    let prompt = FixedPrompt::new("> ", "");
    let mut s = from_the_cursor(20, 6, &["out"], "");
    s.paint(&prompt, "ab\ncd", "");

    s.commit(&["one", "two"]);
    s.paint(&prompt, "ab\ncd", "");

    assert_eq!(s.screen.rows()[..5], ["out", "one", "two", "> ab", "cd"]);
    assert_eq!(s.screen.cursor(), (2, 4));
    assert_eq!(s.painter.cursor_queries_for_test(), 0);
}

/// A click comes with a screen row, so the first one asks where the cursor
/// is, once. The frame on screen is still the one written over after.
#[test]
fn a_click_on_a_prompt_drawn_from_the_cursor_asks_for_its_row_once() {
    let prompt = FixedPrompt::new("> ", "");
    let mut s = from_the_cursor(20, 6, &["out"], "");
    s.paint(&prompt, "ab\ncd", "");
    assert_eq!(s.painter.frame_hit(1, 2), None);

    s.painter.settle_floating_anchor();
    s.painter.settle_floating_anchor();

    assert_eq!(s.painter.cursor_queries_for_test(), 1);
    assert_eq!(s.painter.prompt_start_row, PromptStartRow::Verified(1));
    assert!(s.painter.frame_hit(1, 2).is_some());
    assert_eq!(s.painter.frame_hit(1, 3), None);

    let sent = sent_by(&mut s, |s| s.paint(&prompt, "ab\ncde", ""));
    assert!(!sent.contains("ab"), "{sent:?}");
    assert_eq!(s.screen.rows()[..3], ["out", "> ab", "cde"]);
}

/// Where something else may have moved the cursor, as an idle callback
/// may have, the next paint asks where it is and draws all rows from
/// there.
#[test]
fn a_prompt_drawn_from_the_cursor_asks_once_its_cursor_is_in_doubt() {
    let prompt = FixedPrompt::new("> ", "");
    let mut s = from_the_cursor(20, 6, &["out"], "");
    s.paint(&prompt, "ab\ncd", "");

    s.painter.invalidate_prompt_start_row();
    let sent = sent_by(&mut s, |s| s.paint(&prompt, "ab\ncd", ""));

    assert_eq!(s.painter.cursor_queries_for_test(), 1);
    assert_eq!(s.painter.prompt_start_row, PromptStartRow::Verified(1));
    assert!(sent.contains("> ab"), "{sent:?}");
    assert_eq!(s.screen.rows()[..3], ["out", "> ab", "cd"]);
    assert_eq!(s.screen.cursor(), (2, 2));
}

/// A clear the terminal does on its own, as Konsole's `Ctrl+Shift+K` or a
/// tmux `send-keys -R`, reaches reedline as nothing. The first paint after
/// a pause asks where the cursor is, finds it is not where the frame left
/// it, and draws the prompt in full from there (#1328).
#[rstest::rstest]
#[case::drawn_from_the_cursor(true)]
#[case::with_a_known_row(false)]
fn the_first_paint_after_a_pause_redraws_a_prompt_the_terminal_cleared(#[case] from_cursor: bool) {
    let prompt = FixedPrompt::new("> ", "");
    let mut s = if from_cursor {
        from_the_cursor(20, 6, &["out"], "")
    } else {
        let mut s = Session::after_output(20, 6, &["out"]);
        s.painter.set_paints_frames(true);
        s
    };
    s.paint(&prompt, "ab\ncd", "");
    let queries = s.painter.cursor_queries_for_test();

    s.host_output(b"\x1b[2J\x1b[H");
    s.painter
        .age_painted_frame_for_test(IDLE_BEFORE_SCREEN_CHECK);
    s.paint(&prompt, "ab\ncde", "");

    assert_eq!(s.painter.cursor_queries_for_test(), queries + 1);
    assert_eq!(s.screen.rows()[..3], ["> ab", "cde", ""]);
    assert_eq!(s.screen.cursor(), (3, 1));
}

/// A pause with nothing changed on screen costs the one query, and the
/// paint after it still sends only what differs.
#[test]
fn a_pause_with_the_frame_still_on_screen_keeps_writing_only_what_differs() {
    let prompt = FixedPrompt::new("> ", "");
    let mut s = from_the_cursor(20, 6, &["out"], "");
    s.paint(&prompt, "ab\ncd", "");

    s.painter
        .age_painted_frame_for_test(IDLE_BEFORE_SCREEN_CHECK);
    let sent = sent_by(&mut s, |s| s.paint(&prompt, "ab\ncde", ""));

    assert_eq!(s.painter.cursor_queries_for_test(), 1);
    assert!(!sent.contains("> ab"), "{sent:?}");
    assert_eq!(s.screen.rows()[..3], ["out", "> ab", "cde"]);

    // Fresh again after the check: the next keystroke asks nothing.
    s.paint(&prompt, "ab\ncdef", "");
    assert_eq!(s.painter.cursor_queries_for_test(), 1);
}

/// The rows a suspended prompt is on are counted from the cursor the
/// suspension reads.
#[test]
fn a_prompt_drawn_from_the_cursor_is_suspended_with_its_screen_rows() {
    let prompt = FixedPrompt::new("> ", "");
    let mut s = from_the_cursor(20, 6, &["out"], "");
    s.paint(&prompt, "ab\ncd", "");

    let state = s.painter.state_before_suspension();

    assert_eq!(*state.previous_prompt_rows_range.start(), 1);
}

/// On the way out the right prompt is drawn again and the text after the
/// cursor put back: the screen is the one a prompt with a known row
/// leaves.
#[rstest::rstest]
#[case::the_right_prompt_on_the_first_line(false)]
#[case::the_right_prompt_on_the_last_line(true)]
fn a_prompt_drawn_from_the_cursor_exits_as_one_with_a_known_row(#[case] on_last_line: bool) {
    let prompt = FixedPrompt::new("> ", "").with_right("RIGHT", on_last_line);
    let exit = |mut s: Session| {
        s.paint(&prompt, "ab\ncd", "\nef");
        s.painter.move_cursor_to_end().expect("the exit failed");
        s.screen.sync(s.painter.stdout.captured());
        (s.screen.rows(), s.screen.cursor())
    };

    let known = {
        let mut s = Session::after_output(20, 8, &["out"]);
        s.painter.set_paints_frames(true);
        exit(s)
    };
    let from_the_cursor = exit(from_the_cursor(20, 8, &["out"], ""));

    assert_eq!(from_the_cursor, known);
    assert!(known.0[1].ends_with("RIGHT") || known.0[3].ends_with("RIGHT"));
}

/// A resize asks for no cursor either. The terminal lays the rows out
/// again and takes the cursor along, and the prompt is drawn from where
/// that left its first row: `reflowed` is the block as a terminal leaves it
/// at 10 columns, written from the row below the output.
#[rstest::rstest]
#[case::no_row_wider_than_the_screen("ab\ncd", "> ab\r\ncd", &["> ab", "cd"], 1)]
#[case::a_row_above_the_cursor_that_takes_two_now(
    "abcdefghijkl\ncd",
    "> abcdefgh\r\nijkl\r\ncd",
    &["> abcdefgh", "ijkl", "cd"],
    2
)]
#[case::the_cursor_on_the_second_row_of_its_line(
    "ab\nabcdefghijkl",
    "> ab\r\nabcdefghij\r\nkl",
    &["> ab", "abcdefghij", "kl"],
    2
)]
fn a_resize_leaves_a_prompt_drawn_from_the_cursor_without_a_row(
    #[case] buffer: &str,
    #[case] reflowed: &str,
    #[case] block: &[&str],
    #[case] below: u16,
) {
    let prompt = FixedPrompt::new("> ", "");
    let mut s = from_the_cursor(20, 8, &["out"], "");
    s.paint(&prompt, buffer, "");

    s.screen.resize(10, 8);
    s.painter.stdout.terminal_screen().resize(10, 8);
    s.host_output(format!("\x1b[2;1H\x1b[J{reflowed}").as_bytes());
    s.painter.stdout.terminal_is_now((10, 8));
    s.painter.handle_resize(10, 8);
    s.paint(&prompt, buffer, "");

    assert_eq!(s.painter.cursor_queries_for_test(), 0);
    assert_eq!(s.painter.prompt_start_row, PromptStartRow::Floating(below));
    assert_eq!(
        s.screen.rows()[..block.len() + 1],
        [&["out"], block].concat()
    );
    assert_eq!(
        s.screen
            .rows()
            .get(block.len() + 1)
            .map_or("", |row| row.as_str()),
        ""
    );
}

/// Wider again, the lines the terminal had wrapped are one row each, and
/// the prompt is still drawn from its first row.
#[test]
fn a_resize_back_to_the_first_width_draws_all_rows_again() {
    let prompt = FixedPrompt::new("> ", "");
    let buffer = "abcdefghijkl\ncd";
    let mut s = from_the_cursor(20, 8, &["out"], "");
    s.paint(&prompt, buffer, "");

    s.painter.stdout.terminal_is_now((10, 8));
    s.painter.handle_resize(10, 8);
    s.painter.stdout.terminal_is_now((20, 8));
    s.painter.handle_resize(20, 8);
    let sent = sent_by(&mut s, |s| s.paint(&prompt, buffer, ""));

    assert!(sent.contains("abcdefghijkl"), "{sent:?}");
    assert_eq!(s.painter.cursor_queries_for_test(), 0);
    assert_eq!(s.screen.rows()[..3], ["out", "> abcdefghijkl", "cd"]);
    assert_eq!(s.screen.cursor(), (2, 2));
}

/// A click that settles the row leaves the right prompt where it is for
/// the exit, which draws it again: the exit is the one of a prompt that
/// was never clicked.
#[rstest::rstest]
#[case::the_right_prompt_on_the_first_line(false)]
#[case::the_right_prompt_on_the_last_line(true)]
fn a_click_keeps_the_right_prompt_of_the_exit_on_its_row(#[case] on_last_line: bool) {
    let prompt = FixedPrompt::new("> ", "").with_right("RIGHT", on_last_line);
    let exit = |clicked: bool| {
        let mut s = from_the_cursor(20, 8, &["out", "more"], "");
        s.paint(&prompt, "ab\ncd", "\nef");
        if clicked {
            s.painter.settle_floating_anchor();
        }
        s.painter.move_cursor_to_end().expect("the exit failed");
        s.screen.sync(s.painter.stdout.captured());
        (s.screen.rows(), s.screen.cursor())
    };

    assert_eq!(exit(true), exit(false));
}

/// Where something was written since the frame was painted, nothing says
/// where the cursor is, and the resize asks for it as it always did.
#[test]
fn a_resize_after_other_output_asks_for_the_cursor() {
    let prompt = FixedPrompt::new("> ", "");
    let mut s = from_the_cursor(20, 6, &["out"], "");
    s.paint(&prompt, "ab\ncd", "");
    s.painter.invalidate_prompt_start_row();

    s.painter.handle_resize(20, 6);
    s.paint(&prompt, "ab\ncd", "");

    assert_eq!(s.painter.cursor_queries_for_test(), 1);
    assert_eq!(s.painter.prompt_start_row, PromptStartRow::Verified(1));
    assert_eq!(s.screen.rows()[..3], ["out", "> ab", "cd"]);
    assert_eq!(s.screen.cursor(), (2, 2));
}

/// On a screen taller than the painter holds it to be, the line feeds that
/// make room only move the cursor. The new row is written from the cursor,
/// so it lands below the prompt all the same, and nothing above is drawn
/// over.
#[test]
fn a_scroll_that_the_screen_did_not_make_leaves_no_row_half_drawn() {
    let prompt = FixedPrompt::new("> ", "");
    // Six rows, of which the painter knows three.
    let mut s = Session::after_output(20, 6, &["o1", "o2"]);
    s.painter.set_paints_frames(true);
    s.painter.terminal_size = (20, 3);
    s.paint(&prompt, "ab", "");

    s.paint(&prompt, "ab\ncd", "");

    assert_eq!(s.screen.rows()[..4], ["o1", "o2", "> ab", "cd"]);
    assert_eq!(s.screen.cursor(), (2, 3));
}

/// The window was resized before a paint and its event is not read yet.
/// That paint writes every row, since the terminal reports a size other
/// than the one before, but it is laid out for the old width, which the
/// terminal wrapped or cut. The paint after it has to write every row too,
/// though the size has not changed since.
#[test]
fn the_paint_after_one_laid_out_for_a_width_gone_writes_every_row() {
    let prompt = FixedPrompt::new("> ", "");
    let mut s = Session::after_output(20, 4, &["o1"]);
    s.painter.set_paints_frames(true);
    s.paint(&prompt, "ab", "");

    s.painter.stdout.terminal_is_now((10, 4));
    let first = sent_by(&mut s, |s| s.paint(&prompt, "ab", ""));
    assert_eq!(first.matches("> ab").count(), 1, "{first:?}");

    let second = sent_by(&mut s, |s| s.paint(&prompt, "abc", ""));
    assert!(second.contains("> abc"), "diffed: {second:?}");
}

/// A terminal that does not cluster graphemes draws the family emoji as
/// three faces, 6 columns where the frame counts 2. A grapheme typed after
/// it is written from the emoji on, so the terminal places it after what
/// it drew, and not with a move to the frame's column, which is inside the
/// emoji there.
#[rstest::rstest]
#[case::a_row_of_its_own("")]
#[case::a_row_with_a_right_prompt("RIGHT")]
fn a_change_after_a_grapheme_of_disputed_width_is_written_from_it(#[case] right: &'static str) {
    let prompt = FixedPrompt::new("> ", "").with_right(right, false);
    let mut s = Session::after_output(40, 4, &["o1"]);
    s.painter.set_paints_frames(true);
    s.paint(
        &prompt,
        "echo \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467} abc",
        "",
    );

    let sent = sent_by(&mut s, |s| {
        s.paint(
            &prompt,
            "echo \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467} abcx",
            "",
        )
    });
    assert!(
        sent.contains("\x1b[8G\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467} abcx"),
        "{sent:?}"
    );
}

/// Wide graphemes all terminals draw at the same width keep the diff.
#[test]
fn a_change_after_a_wide_grapheme_writes_only_what_differs() {
    let prompt = FixedPrompt::new("> ", "");
    let mut s = Session::after_output(40, 4, &["o1"]);
    s.painter.set_paints_frames(true);
    s.paint(&prompt, "echo \u{4f60}\u{1f600} abc", "");

    let sent = sent_by(&mut s, |s| {
        s.paint(&prompt, "echo \u{4f60}\u{1f600} abcx", "")
    });
    // The cursor is on the cell already.
    assert!(sent.contains("\x1b[?25lx\x1b["), "{sent:?}");
}

/// A grapheme a terminal draws wider than the frame counts (a ZWJ family,
/// 6 columns where the frame has 2, on a terminal that does not cluster)
/// runs a row near the margin onto the next. Moves counted from the cursor
/// would be a row off from there on, for the rest of the prompt. The
/// prompt asks for its row once and writes by screen row from then on,
/// erasing what ran onto the row below.
#[test]
fn a_row_the_terminal_wrapped_on_its_own_does_not_shift_the_frame() {
    let prompt = FixedPrompt::new("> ", "");
    let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
    let mut s = from_the_cursor(12, 8, &["out"], "");
    let line = format!("abcde{family}");
    s.paint(&prompt, "abcde", "");
    assert_eq!(s.painter.cursor_queries_for_test(), 0);

    s.paint(&prompt, &format!("{line}\nx"), "");
    s.paint(&prompt, &format!("{line}z\nx"), "");
    s.paint(&prompt, &format!("{line}zz\nx"), "");
    s.paint(&prompt, &format!("{line}zz\nxy"), "");
    let rows = s.screen.rows();
    assert_eq!(rows[0], "out", "{rows:?}");
    assert!(rows[1].starts_with("> abcde"), "{rows:?}");
    assert_eq!(rows[2], "xy", "{rows:?}");
    assert_eq!(s.painter.cursor_queries_for_test(), 1);
}

/// A terminal that does not reflow (xterm, st, the Linux console) keeps
/// every row where it was on a resize. A right prompt flush with the right
/// margin makes its row as wide as the screen, which a reflowing terminal
/// takes onto two rows once the screen is a column narrower. Counted as
/// that, the prompt would be drawn a row up, over the last line of output.
#[test]
fn a_shrink_without_reflow_keeps_the_output_above() {
    let prompt = FixedPrompt::new("> ", "").with_right("RIGHT", false);
    let mut s = from_the_cursor(20, 8, &["o1", "o2", "o3"], "");
    s.painter.term_reflows = false;
    s.paint(&prompt, "ab\ncd", "");
    assert_eq!(
        s.screen.rows()[..5],
        ["o1", "o2", "o3", "> ab           RIGHT", "cd"]
    );

    s.screen.resize(19, 8);
    s.painter.stdout.terminal_screen().resize(19, 8);
    s.painter.stdout.terminal_is_now((19, 8));
    s.painter.handle_resize(19, 8);
    s.paint(&prompt, "ab\ncd", "");

    assert_eq!(
        s.screen.rows()[..5],
        ["o1", "o2", "o3", "> ab          RIGHT", "cd"]
    );
    assert_eq!(s.painter.cursor_queries_for_test(), 0);
}

/// On a grow, a terminal that does not reflow keeps a buffer line it
/// wrapped on two rows, and the prompt still starts on the first of them.
#[test]
fn a_grow_without_reflow_after_a_wrapped_row_leaves_no_row_behind() {
    let prompt = FixedPrompt::new("> ", "");
    let mut s = from_the_cursor(10, 8, &["o1"], "");
    s.painter.term_reflows = false;
    s.paint(&prompt, "abcdefghijk\nx", "");

    s.screen.resize(20, 8);
    s.painter.stdout.terminal_screen().resize(20, 8);
    s.painter.stdout.terminal_is_now((20, 8));
    s.painter.handle_resize(20, 8);
    s.paint(&prompt, "abcdefghijk\nx", "");

    assert_eq!(s.screen.rows()[..4], ["o1", "> abcdefghijk", "x", ""]);
    assert_eq!(s.painter.cursor_queries_for_test(), 0);
}

#[rstest::rstest]
#[case::multiline_prompt_right_first(
    FixedPrompt::new("~/dir\ndemo ", "> ").with_right("RIGHT", false),
    "cmd",
    "~/dir         \r\n RIGHT\r\ndemo > cmd",
    &["o1", "o2", "~/dir    RIGHT", "demo > cmd", ""],
    (10, 3),
)]
#[case::multiline_buffer_right_last(
    FixedPrompt::new("> ", "").with_right("RIGHT", true),
    "ab\ncd",
    "> ab          \r\n RIGHT\r\ncd",
    &["o1", "o2", "> ab     RIGHT", "cd", ""],
    (2, 3),
)]
#[case::trailing_newline_prompt_right_first(
    FixedPrompt::new("~/dir\n", "> ").with_right("RIGHT", false),
    "long cmd",
    "~/dir         \r\n RIGHT\r\n> long cmd",
    &["o1", "o2", "~/dir", "> long cmd", ""],
    (10, 3),
)]
fn streaming_shrink_with_right_prompt_above_cursor_leaves_no_residue(
    #[case] prompt: FixedPrompt,
    #[case] before: &str,
    #[case] reflowed: &str,
    #[case] expected: &[&str],
    #[case] cursor: (u16, u16),
) {
    let mut s = Session::after_output(20, 8, &["o1", "o2"]);
    s.paint(&prompt, before, "");

    s.screen.resize(14, 8);
    s.painter.stdout.terminal_screen().resize(14, 8);
    s.host_output(format!("\x1b[3;1H\x1b[J{reflowed}").as_bytes());
    s.painter.stdout.terminal_is_now((14, 8));
    s.painter.handle_resize(14, 8);
    s.paint(&prompt, before, "");

    assert_eq!(s.screen.rows()[..expected.len()], *expected);
    assert_eq!(s.screen.cursor(), cursor);
}

#[test]
fn streaming_shrink_without_reflow_with_right_prompt_keeps_output_above() {
    let prompt = FixedPrompt::new("~/dir\ndemo ", "> ").with_right("RIGHT", false);
    let mut s = Session::after_output(20, 8, &["o1", "o2"]);
    s.painter.term_reflows = false;
    s.paint(&prompt, "cmd", "");

    s.screen.resize(14, 8);
    s.painter.stdout.terminal_screen().resize(14, 8);
    s.painter.stdout.terminal_is_now((14, 8));
    s.painter.handle_resize(14, 8);
    s.paint(&prompt, "cmd", "");

    assert_eq!(
        s.screen.rows()[..5],
        ["o1", "o2", "~/dir    RIGHT", "demo > cmd", ""]
    );
    assert_eq!(s.screen.cursor(), (10, 3));
}

#[rstest::rstest]
fn right_prompt_disables_line_wrap_while_printing(#[values(false, true)] frames: bool) {
    let prompt = FixedPrompt::new("~/dir\n", "> ").with_right("RIGHT", false);
    let mut s = Session::after_output(20, 8, &["o1"]);
    s.painter.set_paints_frames(frames);

    let paint_bytes = sent_by(&mut s, |s| s.paint(&prompt, "cmd", ""));
    assert!(
        paint_bytes.contains("\x1b[?7lRIGHT\x1b[?7h"),
        "{paint_bytes:?}"
    );

    let exit_bytes = sent_by(&mut s, |s| s.painter.move_cursor_to_end().unwrap());
    assert!(
        exit_bytes.contains("\x1b[?7lRIGHT\x1b[?7h"),
        "{exit_bytes:?}"
    );
}
