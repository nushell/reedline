use super::frame::{BufferText, Span};
use super::utils::{
    escape_control, escape_control_keep_sgr, estimate_required_lines, expand_tabs, line_width,
    resolve_wrap, wrap_position,
};
use crate::{
    menu::{Menu, ReedlineMenu},
    prompt::PromptEditMode,
    Prompt, PromptHistorySearch,
};
use std::borrow::Cow;

/// Aggregate of prompt and input string used by `Painter`
#[derive(Debug)]
pub(crate) struct PromptLines<'prompt> {
    pub(crate) prompt_str_left: Cow<'prompt, str>,
    pub(crate) prompt_str_right: Cow<'prompt, str>,
    pub(crate) prompt_indicator: Cow<'prompt, str>,
    pub(crate) before_cursor: &'prompt str,
    pub(crate) after_cursor: &'prompt str,
    pub(crate) hint: &'prompt str,
    pub(crate) right_prompt_on_last_line: bool,
    /// What the exit path reprints after the cursor, when that is not
    /// `after_cursor`: a history hint drawn in place of trailing auto-pair
    /// closers leaves `after_cursor` empty, but the closers are still in the
    /// buffer.
    pub(crate) exit_after_cursor: Option<&'prompt str>,
    /// The [`StatusLine`](crate::StatusLine) text, drawn on its own rows below
    /// the buffer and above any menu. Empty draws none.
    pub(crate) status: Cow<'prompt, str>,
    /// The prompt footer, drawn on the rows after the status line. Kept apart
    /// from it so the painter can drop the footer alone when a menu needs
    /// its rows. Empty draws none.
    pub(crate) footer: Cow<'prompt, str>,
    /// `Prompt::render_prompt_multiline_indicator`, as the prompt returns it.
    /// The frame layout draws it after each newline of
    /// [`Self::frame_buffer`].
    pub(crate) continuation: Cow<'prompt, str>,
    /// The buffer around the cursor as the editor holds it, in styled runs,
    /// for the frame layout: `before_cursor` and `after_cursor` have the
    /// continuation drawn into them and their control characters escaped,
    /// so their graphemes are not the buffer's. See [`Self::frame_buffer`].
    pub(crate) bare_buffer: Option<(&'prompt [Span], &'prompt [Span])>,
}

impl<'prompt> PromptLines<'prompt> {
    /// Splits the strings before and after the cursor as well as the hint
    /// This vector with the str are used to calculate how many lines are
    /// required to print after the prompt
    pub(crate) fn new(
        prompt: &'prompt dyn Prompt,
        prompt_mode: PromptEditMode,
        history_indicator: Option<PromptHistorySearch>,
        before_cursor: &'prompt str,
        after_cursor: &'prompt str,
        hint: &'prompt str,
    ) -> Self {
        let prompt_str_left = prompt.render_prompt_left();
        let prompt_str_right = prompt.render_prompt_right();

        let prompt_indicator = match history_indicator {
            Some(prompt_search) => prompt.render_prompt_history_search_indicator(prompt_search),
            None => prompt.render_prompt_indicator(prompt_mode),
        };

        let right_prompt_on_last_line = prompt.right_prompt_on_last_line();
        let continuation = prompt.render_prompt_multiline_indicator();

        Self {
            prompt_str_left,
            prompt_str_right,
            prompt_indicator,
            before_cursor,
            after_cursor,
            hint,
            right_prompt_on_last_line,
            exit_after_cursor: None,
            status: Cow::Borrowed(""),
            footer: Cow::Borrowed(""),
            continuation,
            bare_buffer: None,
        }
    }

    /// Set the buffer the frame layout draws, rendered without the
    /// continuation. See [`Self::frame_buffer`].
    pub(crate) fn with_bare_buffer(
        mut self,
        before: &'prompt [Span],
        after: &'prompt [Span],
    ) -> Self {
        self.bare_buffer = Some((before, after));
        self
    }

    /// The buffer before and after the cursor with bare newlines, for the
    /// frame layout to put the continuation after.
    ///
    /// The editor's own text in styled runs where [`Self::with_bare_buffer`]
    /// set it. Without, `before_cursor` and `after_cursor` themselves, drawn
    /// already, as history search hands over its match.
    pub(crate) fn frame_buffer(&self) -> (BufferText<'_>, BufferText<'_>) {
        match self.bare_buffer {
            Some((before, after)) => (BufferText::Spans(before), BufferText::Spans(after)),
            None => (
                BufferText::Drawn(self.before_cursor),
                BufferText::Drawn(self.after_cursor),
            ),
        }
    }

    /// Set the status line drawn below the buffer. See [`Self::status`].
    ///
    /// Trailing line breaks are dropped: the rows count stops at the last
    /// line, so printing one would move the terminal a row past them, and
    /// scroll it when the status line ends on the bottom row.
    ///
    /// Each line is drawn as it is counted. Control characters show escaped,
    /// as in the buffer, so a `\r` inside a line cannot return to its start
    /// and draw over it. SGR is kept while `use_ansi_coloring` is on, as in a
    /// hint. Tabs become the spaces to the next stop (see [`expand_tabs`]).
    pub(crate) fn with_status(mut self, status: &str, use_ansi_coloring: bool) -> Self {
        self.status = Cow::Owned(drawn_rows(status, use_ansi_coloring));
        self
    }

    /// Set the prompt footer drawn below the status line, the same way as
    /// [`Self::with_status`]. See [`Self::footer`].
    pub(crate) fn with_footer(mut self, footer: &str, use_ansi_coloring: bool) -> Self {
        self.footer = Cow::Owned(drawn_rows(footer, use_ansi_coloring));
        self
    }

    /// Rows the status line takes, wrapping included. 0 without one.
    pub(crate) fn status_rows(&self, terminal_columns: u16) -> u16 {
        rows_of(&self.status, terminal_columns)
    }

    /// Rows the footer takes, wrapping included. 0 without one.
    pub(crate) fn footer_rows(&self, terminal_columns: u16) -> u16 {
        rows_of(&self.footer, terminal_columns)
    }

    /// The status line, then the footer when `with_footer`, as one block of
    /// rows. Neither side adds a blank row when the other is empty.
    pub(crate) fn status_block(&self, with_footer: bool) -> Cow<'_, str> {
        match (
            self.status.is_empty(),
            with_footer && !self.footer.is_empty(),
        ) {
            (_, false) => Cow::Borrowed(&self.status),
            (true, true) => Cow::Borrowed(&self.footer),
            (false, true) => Cow::Owned(format!("{}\n{}", self.status, self.footer)),
        }
    }

    /// Set what the exit path reprints after the cursor in place of
    /// `after_cursor`. See [`Self::exit_after_cursor`].
    pub(crate) fn with_exit_after_cursor(mut self, after_cursor: &'prompt str) -> Self {
        self.exit_after_cursor = Some(after_cursor);
        self
    }

    /// Rows to reserve for the prompt and buffer, laid out end to end.
    ///
    /// Floored at [`Self::distance_from_prompt`] plus one: the cursor can rest
    /// on a row no glyph reaches, since a filled row or a trailing newline
    /// leaves it one past the last drawn one, and `menu_start_row` opens the
    /// menu below *that*. Reserving only the rows text occupies runs the menu
    /// past the reservation.
    pub(crate) fn required_lines(
        &self,
        terminal_columns: u16,
        before_cursor: bool,
        menu: Option<&ReedlineMenu>,
    ) -> u16 {
        let mut input =
            self.prompt_str_left.to_string() + &self.prompt_indicator + self.before_cursor;

        if !before_cursor {
            input += self.after_cursor;
            if menu.is_none() {
                input += self.hint;
            }
        }

        let lines = estimate_required_lines(&input, terminal_columns)
            .max(self.distance_from_prompt(terminal_columns) as usize + 1);

        if let Some(menu) = menu {
            lines as u16 + menu.menu_required_lines(terminal_columns)
        } else {
            lines as u16
        }
    }

    /// Rows from the prompt's first row to the row the cursor rests on.
    ///
    /// Places a cursor, so a filled row resolves to the next one. That row is
    /// what `menu_start_row` opens the menu below.
    pub(crate) fn distance_from_prompt(&self, terminal_columns: u16) -> u16 {
        let Some(end) = wrap_position(
            [
                &*self.prompt_str_left,
                &self.prompt_indicator,
                self.before_cursor,
            ],
            terminal_columns,
        ) else {
            return 0;
        };

        resolve_wrap(end, terminal_columns).1
    }

    /// Calculate the cursor pos, based on the buffer and prompt.
    /// The height is relative to the prompt
    pub(crate) fn cursor_pos(&self, terminal_columns: u16) -> (u16, u16) {
        // If we have a multiline prompt (e.g starship), we expect the cursor to be on the last line
        let prompt_str = format!("{}{}", self.prompt_str_left, self.prompt_indicator);
        // The Cursor position will be relative to this
        let last_prompt_str = prompt_str.lines().last().unwrap_or_default();

        let Some(end) = wrap_position([last_prompt_str, self.before_cursor], terminal_columns)
        else {
            return (0, 0);
        };

        resolve_wrap(end, terminal_columns)
    }

    /// Rows the prompt occupies, wrapping included. At least 1, since even an
    /// empty prompt owns the row the buffer starts on.
    pub(crate) fn prompt_height(&self, screen_width: u16) -> u16 {
        let complete_prompt = self.prompt_str_left.to_string() + &self.prompt_indicator;
        estimate_required_lines(&complete_prompt, screen_width).max(1) as u16
    }

    /// Estimated width of the line where right prompt will be rendered
    pub(crate) fn estimate_right_prompt_line_width(&self, terminal_columns: u16) -> u16 {
        let first_line_left_prompt = self.prompt_str_left.lines().next();
        let last_line_left_prompt = self.prompt_str_left.lines().last();

        let prompt_lines_total = self.before_cursor.to_string() + self.after_cursor + self.hint;
        let prompt_lines_first = prompt_lines_total.lines().next();

        let mut estimate = 0; // space in front of the input

        if self.right_prompt_on_last_line {
            if let Some(last_line_left_prompt) = last_line_left_prompt {
                estimate += line_width(last_line_left_prompt);
                estimate += line_width(&self.prompt_indicator);

                if let Some(prompt_lines_first) = prompt_lines_first {
                    estimate += line_width(prompt_lines_first);
                }
            }
        } else {
            // Render right prompt on the first line
            let required_lines = estimate_required_lines(&self.prompt_str_left, terminal_columns);
            if let Some(first_line_left_prompt) = first_line_left_prompt {
                estimate += line_width(first_line_left_prompt);
            }

            // A single line
            if required_lines == 1 {
                estimate += line_width(&self.prompt_indicator);

                if let Some(prompt_lines_first) = prompt_lines_first {
                    estimate += line_width(prompt_lines_first);
                }
            }
        }

        if estimate > u16::MAX as usize {
            u16::MAX
        } else {
            estimate as u16
        }
    }
}

/// Rows `text` takes at `terminal_columns`, wrapping included. 0 when empty.
fn rows_of(text: &str, terminal_columns: u16) -> u16 {
    if text.is_empty() {
        return 0;
    }
    estimate_required_lines(text, terminal_columns)
        .try_into()
        .unwrap_or(u16::MAX)
}

/// `text` as the status line draws it, lines joined by `\n`. See
/// [`PromptLines::with_status`].
fn drawn_rows(text: &str, use_ansi_coloring: bool) -> String {
    let mut drawn = String::with_capacity(text.len());
    // `lines` splits at `\r\n` as well as `\n`, so the `\r` of a line
    // break never reaches the escape.
    for (index, line) in text.trim_end_matches(['\r', '\n']).lines().enumerate() {
        if index > 0 {
            drawn.push('\n');
        }
        let line = if use_ansi_coloring {
            escape_control_keep_sgr(line)
        } else {
            escape_control(line)
        };
        drawn.push_str(&expand_tabs(&line));
    }
    drawn
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    #[rstest]
    #[case(
        "~/path/",
        "❯ ",
        "",
        100,
        (9, 0)
    )]
    #[case(
        "~/longer/path/\n",
        "❯ ",
        "test",
        100,
        (6, 0)
    )]
    #[case(
        "~/longer/path/",
        "\n❯ ",
        "test",
        100,
        (6, 0)
    )]
    #[case(
        "~/longer/path/\n",
        "\n❯ ",
        "test",
        100,
        (6, 0)
    )]
    #[case(
        "~/path/",
        "❯ ",
        "very long input that does not fit in a single line",
        40,
        (19, 1)
    )]
    #[case(
        "~/path/\n",
        "\n❯\n ",
        "very long input that does not fit in a single line",
        10,
        (1, 5)
    )]
    #[case(
        "~/path/",
        "❯ ",
        "this is a text that contains newlines\n::: and a multiline prompt",
        40,
        (26, 2)
    )]
    #[case(
        "~/path/",
        "❯ ",
        "this is a text that contains newlines\n::: and very loooooooooooooooong text that wraps",
        40,
        (8, 3)
    )]
    // A mid-resize terminal can report width 0 (#842); the cursor lands on
    // the home column instead of dividing by zero.
    #[case(
        "~/path/",
        "❯ ",
        "input",
        0,
        (0, 0)
    )]
    // A filled row leaves the cursor pending at the margin, which resolves to
    // the home column of the next row (#1141), not of the row it filled.
    #[case(
        "",
        "",
        "hello",
        5,
        (0, 1)
    )]
    // Wide graphemes cannot straddle the margin, so the terminal blanks the
    // trailing column and wraps early. Division read these as exact rows:
    // (1, 1) and (0, 1), the second a whole row adrift.
    #[case(
        "",
        "",
        "日本語日本語",
        11,
        (2, 1)
    )]
    #[case(
        "",
        "",
        "日本語日本語日本語日本",
        11,
        (2, 2)
    )]
    #[case(
        "",
        "",
        "日a日a日a日a",
        7,
        (6, 1)
    )]
    // A ZWJ sequence is one grapheme two columns wide, not three of six.
    #[case(
        "",
        "",
        "👨‍👩‍👧👨‍👩‍👧👨‍👩‍👧",
        5,
        (2, 1)
    )]
    // The prompt tail and the buffer lay out end to end, so the indicator
    // pushes the first wide grapheme off the row it would otherwise fit.
    #[case(
        "",
        "❯ ",
        "日本語",
        5,
        (4, 1)
    )]

    fn test_cursor_pos(
        #[case] prompt_str_left: &str,
        #[case] prompt_indicator: &str,
        #[case] before_cursor: &str,
        #[case] terminal_columns: u16,
        #[case] expected: (u16, u16),
    ) {
        let prompt_lines = PromptLines {
            prompt_str_left: Cow::Borrowed(prompt_str_left),
            prompt_str_right: Cow::Borrowed(""),
            prompt_indicator: Cow::Borrowed(prompt_indicator),
            before_cursor,
            after_cursor: "",
            hint: "",
            right_prompt_on_last_line: false,
            exit_after_cursor: None,
            status: Cow::Borrowed(""),
            footer: Cow::Borrowed(""),
            continuation: Cow::Borrowed(""),
            bare_buffer: None,
        };

        let pos = prompt_lines.cursor_pos(terminal_columns);

        assert_eq!(pos, expected);
    }

    /// The reservation has to cover the row the cursor rests on, since
    /// `menu_start_row` opens the menu below it. A filled row and a trailing
    /// newline both put the cursor past the last row any glyph reaches, so
    /// counting drawn rows alone leaves the menu hanging off the end.
    #[rstest]
    #[case("> ", "abc", "", 20, 1)]
    // "> " plus 18 columns fills the row; the cursor is on the next one.
    #[case("> ", &"a".repeat(18), "", 20, 2)]
    // Same buffer, but text after the cursor already reaches that row.
    #[case("> ", &"a".repeat(18), "xyz", 20, 2)]
    #[case("> ", "ab\n", "", 20, 2)]
    // One column short of the margin, so nothing extra is owed.
    #[case("> ", &"a".repeat(17), "", 20, 1)]
    fn test_required_lines_covers_the_cursor_row(
        #[case] prompt_indicator: &str,
        #[case] before_cursor: &str,
        #[case] after_cursor: &str,
        #[case] terminal_columns: u16,
        #[case] expected: u16,
    ) {
        let prompt_lines = PromptLines {
            prompt_str_left: Cow::Borrowed(""),
            prompt_str_right: Cow::Borrowed(""),
            prompt_indicator: Cow::Borrowed(prompt_indicator),
            before_cursor,
            after_cursor,
            hint: "",
            right_prompt_on_last_line: false,
            exit_after_cursor: None,
            status: Cow::Borrowed(""),
            footer: Cow::Borrowed(""),
            continuation: Cow::Borrowed(""),
            bare_buffer: None,
        };

        assert_eq!(
            prompt_lines.required_lines(terminal_columns, false, None),
            expected
        );
    }

    /// Rows down to the cursor, not rows the text occupies: a buffer ending on
    /// a newline draws nothing on the row the cursor sits on, and one filling
    /// the width exactly draws nothing on the row the wrap resolves to.
    #[rstest]
    #[case("", "> ", "abc", 20, 0)]
    // `.lines()` drops a trailing newline, so counting lines missed the row
    // the cursor had already moved to.
    #[case("", "> ", "abc\n", 20, 1)]
    #[case("", "> ", "ab\ncd\n", 20, 2)]
    // "> " plus 18 columns fills the row exactly.
    #[case("", "> ", &"a".repeat(18), 20, 1)]
    // A wide grapheme cannot straddle the margin, so the walk spends a row on
    // the one that will not fit where division reads an exact fit: eleven of
    // them on eleven columns is five per row, not five and a half.
    #[case("", "> ", "日本語日本語", 11, 1)]
    #[case("", "", &"日".repeat(11), 11, 2)]
    // A multiline prompt puts its own rows between the two.
    #[case("~/p\n", "> ", "abc", 20, 1)]
    // Mid-resize width (#842).
    #[case("", "> ", "abc", 0, 0)]
    fn test_distance_from_prompt(
        #[case] prompt_str_left: &str,
        #[case] prompt_indicator: &str,
        #[case] before_cursor: &str,
        #[case] terminal_columns: u16,
        #[case] expected: u16,
    ) {
        let prompt_lines = PromptLines {
            prompt_str_left: Cow::Borrowed(prompt_str_left),
            prompt_str_right: Cow::Borrowed(""),
            prompt_indicator: Cow::Borrowed(prompt_indicator),
            before_cursor,
            after_cursor: "",
            hint: "",
            right_prompt_on_last_line: false,
            exit_after_cursor: None,
            status: Cow::Borrowed(""),
            footer: Cow::Borrowed(""),
            continuation: Cow::Borrowed(""),
            bare_buffer: None,
        };

        assert_eq!(
            prompt_lines.distance_from_prompt(terminal_columns),
            expected
        );
    }

    #[rstest]
    #[case::empty_prompt_still_owns_its_row("", "", 1)]
    #[case::single_row("~/path/", "> ", 1)]
    #[case::newline_in_the_prompt("~/path/\n", "> ", 2)]
    #[case::wrapped(&"a".repeat(25), "> ", 2)]
    fn test_prompt_height(
        #[case] prompt_str_left: &str,
        #[case] prompt_indicator: &str,
        #[case] expected: u16,
    ) {
        let prompt_lines = PromptLines {
            prompt_str_left: Cow::Borrowed(prompt_str_left),
            prompt_str_right: Cow::Borrowed(""),
            prompt_indicator: Cow::Borrowed(prompt_indicator),
            before_cursor: "",
            after_cursor: "",
            hint: "",
            right_prompt_on_last_line: false,
            exit_after_cursor: None,
            status: Cow::Borrowed(""),
            footer: Cow::Borrowed(""),
            continuation: Cow::Borrowed(""),
            bare_buffer: None,
        };

        assert_eq!(prompt_lines.prompt_height(20), expected);
    }

    fn lines_with_status(status: &str, use_ansi_coloring: bool) -> PromptLines<'_> {
        PromptLines {
            prompt_str_left: Cow::Borrowed(""),
            prompt_str_right: Cow::Borrowed(""),
            prompt_indicator: Cow::Borrowed(""),
            before_cursor: "",
            after_cursor: "",
            hint: "",
            right_prompt_on_last_line: false,
            exit_after_cursor: None,
            status: Cow::Borrowed(""),
            footer: Cow::Borrowed(""),
            continuation: Cow::Borrowed(""),
            bare_buffer: None,
        }
        .with_status(status, use_ansi_coloring)
    }

    /// The footer goes on the rows after the status line, drawn like it, and
    /// neither side adds a blank row when the other is empty.
    #[rstest]
    #[case::below_status("status", "footer", "status\nfooter")]
    #[case::status_trailing_newline("status\n", "footer", "status\nfooter")]
    #[case::no_status("", "footer", "footer")]
    #[case::no_footer("status", "", "status")]
    #[case::footer_only_newlines("status", "\n\n", "status")]
    #[case::tab_and_carriage_return("", "a\tb\rc", "a       b^Mc")]
    fn test_with_footer(#[case] status: &str, #[case] footer: &str, #[case] expected: &str) {
        let lines = lines_with_status(status, false).with_footer(footer, false);
        assert_eq!(lines.status_block(true), expected);
    }

    /// Without the footer the block is the status line alone.
    #[test]
    fn status_block_without_footer_is_the_status_line() {
        let lines = lines_with_status("status", false).with_footer("footer", false);
        assert_eq!(lines.status_block(false), "status");
        assert_eq!(lines.status_rows(80), 1);
        assert_eq!(lines.footer_rows(80), 1);
    }

    #[rstest]
    #[case::none("", 0)]
    #[case::only_a_line_break("\n", 0)]
    #[case::one_row("status", 1)]
    // Filling the width wraps onto no other row.
    #[case::exact_width("0123456789", 1)]
    #[case::wrapped("0123456789a", 2)]
    #[case::two_lines("a\nb", 2)]
    #[case::trailing_newline("error: x\n", 1)]
    #[case::trailing_crlf("error: x\r\n", 1)]
    // Escape codes take no columns.
    #[case::ansi_styled("\x1b[31m0123456789\x1b[0m", 1)]
    // A tab is counted to its stop, not as no width.
    #[case::tab_reaches_its_stop("abcdefgh\tx", 2)]
    // An escaped control takes the columns of its caret notation.
    #[case::escaped_control("012345678\x1b", 2)]
    fn test_status_rows(#[case] status: &str, #[case] expected: u16) {
        assert_eq!(lines_with_status(status, true).status_rows(10), expected);
    }

    #[rstest]
    #[case::trailing_line_breaks("a\n\r\n", "a", true)]
    #[case::inner_newline("a\nb", "a\nb", true)]
    #[case::inner_crlf("a\r\nb", "a\nb", true)]
    #[case::inner_blank_line("a\n\nb", "a\n\nb", true)]
    #[case::inner_carriage_return("a\rb", "a^Mb", true)]
    #[case::control_sequence("\x1b[2Kls", "^[[2Kls", true)]
    #[case::sgr_kept("\x1b[31mred\x1b[0m", "\x1b[31mred\x1b[0m", true)]
    #[case::sgr_escaped_without_coloring("\x1b[31mred", "^[[31mred", false)]
    #[case::tab_expanded("ab\tc", "ab      c", true)]
    fn test_with_status_text(
        #[case] status: &str,
        #[case] expected: &str,
        #[case] use_ansi_coloring: bool,
    ) {
        assert_eq!(
            lines_with_status(status, use_ansi_coloring).status,
            expected
        );
    }
}
