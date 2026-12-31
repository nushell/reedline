use super::frame::{BufferText, Span};
use super::utils::{escape_control, escape_control_keep_sgr, expand_tabs};
use crate::{prompt::PromptEditMode, Prompt, PromptHistorySearch};
use std::borrow::Cow;

/// Aggregate of prompt and input string used by `Painter`
#[derive(Debug)]
pub(crate) struct PromptLines<'prompt> {
    pub(crate) prompt_str_left: Cow<'prompt, str>,
    pub(crate) prompt_str_right: Cow<'prompt, str>,
    pub(crate) prompt_indicator: Cow<'prompt, str>,
    /// Rendered text before the cursor. May be left empty when
    /// [`Self::bare_buffer`] is set (as in `Reedline::buffer_paint`), since
    /// the frame painter renders directly from `bare_buffer` spans.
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
    /// so their graphemes are not the buffer's. When set (as in
    /// `Reedline::buffer_paint`), `before_cursor` may be left empty because
    /// the frame painter renders directly from these spans. See
    /// [`Self::frame_buffer`].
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

    /// Set what the exit path reprints after the cursor in place of
    /// `after_cursor`. See [`Self::exit_after_cursor`].
    pub(crate) fn with_exit_after_cursor(mut self, after_cursor: &'prompt str) -> Self {
        self.exit_after_cursor = Some(after_cursor);
        self
    }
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
    use crate::painting::frame::rows_of;
    use pretty_assertions::assert_eq;
    use rstest::rstest;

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

    /// The footer is kept apart from the status line and prepared like it,
    /// so neither carries a blank row for the other.
    #[rstest]
    #[case::below_status("status", "footer", ("status", "footer"))]
    #[case::status_trailing_newline("status\n", "footer", ("status", "footer"))]
    #[case::no_status("", "footer", ("", "footer"))]
    #[case::no_footer("status", "", ("status", ""))]
    #[case::footer_only_newlines("status", "\n\n", ("status", ""))]
    #[case::tab_and_carriage_return("", "a\tb\rc", ("", "a       b^Mc"))]
    fn test_with_footer(
        #[case] status: &str,
        #[case] footer: &str,
        #[case] expected: (&str, &str),
    ) {
        let lines = lines_with_status(status, false).with_footer(footer, false);
        assert_eq!((&*lines.status, &*lines.footer), expected);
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
        let lines = lines_with_status(status, true);
        assert_eq!(rows_of(&lines.status, 10), expected);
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
