use crate::painting::utils::estimate_required_lines;
use crate::terminal_extensions::semantic_prompt::{PromptKind, SemanticPromptMarkers};
use crate::{CursorConfig, PromptEditMode};

#[cfg(test)]
use crate::painting::test_screen::TestScreen;

use {
    super::utils::{
        advance_grapheme, certain_line_width, deferred_wrap_row, escape_control, fit_status_rows,
        line_width, plain_menu_text, resolve_wrap, sgr_len, wrap_position,
    },
    crate::{
        menu::{Menu, ReedlineMenu},
        painting::PromptLines,
        utils::environment::{term_is_dumb, term_reflows, var_os},
        Prompt,
    },
    crossterm::{
        cursor::{self, MoveTo, RestorePosition, SavePosition},
        style::{Attribute, Print, ResetColor, SetAttribute},
        terminal::{
            self, BeginSynchronizedUpdate, Clear, ClearType, DisableLineWrap, EnableLineWrap,
            EndSynchronizedUpdate,
        },
        QueueableCommand,
    },
    std::io::{ErrorKind, Result, Write},
    std::ops::RangeInclusive,
    std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    std::time::{Duration, Instant},
    unicode_segmentation::UnicodeSegmentation,
};

/// Tells reedline that a completer took the terminal: it ran a program that wrote to the
/// screen or moved the cursor, as an interactive picker such as `fzf --height` does.
///
/// Get one from [`Reedline::terminal_taken_signal`](crate::Reedline::terminal_taken_signal)
/// and hand it to every completer that can take the terminal, the engine's or a menu's. Calling
/// [`took_terminal`](TerminalTakenSignal::took_terminal) when the completer gives the
/// terminal away makes the next paint ask the terminal where the prompt is. Otherwise
/// reedline trusts the row it drew the prompt at.
#[derive(Clone, Debug, Default)]
pub struct TerminalTakenSignal {
    flag: Arc<AtomicBool>,
}

impl TerminalTakenSignal {
    /// Record that the terminal was written to, or its cursor moved, behind reedline.
    pub fn took_terminal(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }

    /// Consume a pending mark.
    fn take(&self) -> bool {
        self.flag.swap(false, Ordering::Relaxed)
    }
}

// Returns a string that skips N number of lines with the next offset of lines
// An offset of 0 would return only one line after skipping the required lines
fn skip_buffer_lines(string: &str, skip: usize, offset: Option<usize>) -> &str {
    let (index, limit) = skip_buffer_lines_range(string, skip, offset);

    string[index..limit].trim_end_matches('\n')
}

// The lines of buffer text `skip_buffer_lines_range` selects, without the
// line break they stop at, and whether they stop at one: the break the range
// was cut at, or the one the text ends with.
//
// Only that one break is dropped. A blank line before it is still a row,
// which `skip_buffer_lines` would trim away.
fn buffer_lines_up_to_break(string: &str, skip: usize, offset: Option<usize>) -> (&str, bool) {
    let (index, limit) = skip_buffer_lines_range(string, skip, offset);
    let text = &string[index..limit];
    let (text, at_break) = if limit < string.len() {
        (text, true)
    } else {
        text.strip_suffix('\n')
            .map_or((text, false), |text| (text, true))
    };
    // The `\r` of a `\r\n` in the buffer goes with its break.
    let text = text.strip_suffix('\r').filter(|_| at_break).unwrap_or(text);
    (text, at_break)
}

// `text` of the buffer as it is drawn: the `\r` of a CRLF is the line break's
// own and draws nothing, every other control char shows escaped.
fn escape_as_drawn(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains("\r\n") {
        escape_control(&text.replace("\r\n", "\n"))
            .into_owned()
            .into()
    } else {
        escape_control(text)
    }
}

// The byte range `skip_buffer_lines` slices, for callers that need to map a
// position back into the unskipped string.
fn skip_buffer_lines_range(string: &str, skip: usize, offset: Option<usize>) -> (usize, usize) {
    let mut matches = string.match_indices('\n');
    let index = if skip == 0 {
        0
    } else {
        matches
            .clone()
            .nth(skip - 1)
            .map(|(index, _)| index + 1)
            .unwrap_or(string.len())
    };

    let limit = match offset {
        Some(offset) => {
            let offset = skip + offset;
            matches
                .nth(offset)
                .map(|(index, _)| index)
                .unwrap_or(string.len())
        }
        None => string.len(),
    };

    (index, limit)
}

/// The writer used by crossterm operations, and the one place a line break
/// gets the form a terminal needs.
///
/// Everything the painter prints separates its rows with `\n`. A terminal in
/// raw mode only moves down a row for that, so each `\n` goes out as `\r\n`
/// here, and a `\r\n` that arrives as such goes out unchanged. Raw mode keeps
/// `ONLCR` on where it can (see `terminal_extensions::raw_mode`) and the tty
/// would then do the same, but that is Unix only and best effort.
///
/// In production the bytes go to a buffered stderr handle. During tests they
/// can go to a sink, so painting runs normally without spilling escape
/// sequences onto the real terminal: crossterm writes straight to the file
/// descriptor, which bypasses libtest's output capture. A capturing test
/// writer records what a terminal would receive, line breaks as `\r\n`.
pub(crate) struct W {
    output: Output,
    /// Whether the last byte written was a `\r`, so a `\n` opening the next
    /// write is known to be the second half of a `\r\n`.
    after_cr: bool,
    /// How often it was written to, see [`W::writes`].
    writes: u64,
    /// The size a test says the terminal has, see [`W::size`].
    #[cfg(test)]
    size: Option<(u16, u16)>,
}

/// Where the bytes of a [`W`] end up.
enum Output {
    /// Buffered stderr — the real terminal.
    // Constructed only in non-test builds; under `cfg(test)` we always use `Sink`.
    #[cfg_attr(test, allow(dead_code))]
    Terminal(std::io::BufWriter<std::io::Stderr>),
    /// Discards all output, used in tests. The second field is the answer to
    /// give a cursor query, or `None` to refuse one.
    #[cfg(test)]
    Sink(std::io::Sink, Option<(u16, u16)>),
    /// Captures all output into a buffer so tests can assert on the exact
    /// escape-byte stream the painter emits (not tmux-specific — any
    /// output-level invariant).
    #[cfg(test)]
    Capture(Vec<u8>),
    /// Captures `remaining` more bytes, fails the write after them once, then
    /// captures again.
    #[cfg(test)]
    FailOnce {
        captured: Vec<u8>,
        remaining: usize,
        failed: bool,
    },
    /// Captures like [`Output::Capture`], and answers a cursor query from a
    /// [`TestScreen`] fed on each flush, so the answer reflects what a
    /// terminal behind a buffered writer has actually received.
    #[cfg(test)]
    Screen(Vec<u8>, Box<TestScreen>),
}

impl From<Output> for W {
    fn from(output: Output) -> Self {
        Self {
            output,
            after_cr: false,
            writes: 0,
            #[cfg(test)]
            size: None,
        }
    }
}

impl W {
    /// How often anything was written, counted up with every write. Two
    /// readings that agree say that nothing went to the terminal between
    /// them, which is how a paint knows the screen is still as the paint
    /// before left it.
    pub(crate) fn writes(&self) -> u64 {
        self.writes
    }

    /// The size the terminal has now, as `(columns, rows)`, or `None`
    /// where it cannot say. A size without columns or rows is no answer.
    ///
    /// A test writer has no terminal to ask, and the one the tests were
    /// started from is not it, so it answers only what
    /// [`W::terminal_is_now`] told it.
    pub(crate) fn size(&self) -> Option<(u16, u16)> {
        #[cfg(test)]
        let size = self.size;
        #[cfg(not(test))]
        let size = match &self.output {
            Output::Terminal(_) => terminal::size().ok(),
        };
        size.filter(|(columns, rows)| *columns > 0 && *rows > 0)
    }

    /// Have [`W::size`] answer `size` from here on: the window was
    /// resized, whatever the painter has heard of it.
    #[cfg(test)]
    pub(crate) fn terminal_is_now(&mut self, size: (u16, u16)) {
        self.size = Some(size);
    }

    /// Writer targeting the real terminal (buffered stderr).
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn terminal() -> Self {
        Output::Terminal(std::io::BufWriter::new(std::io::stderr())).into()
    }

    /// Writer that discards everything, for tests that exercise painting
    /// without printing to the terminal.
    #[cfg(test)]
    pub(crate) fn sink() -> Self {
        Output::Sink(std::io::sink(), None).into()
    }

    /// Like [`W::sink`], but answers a cursor query with `position` rather than
    /// refusing, so a test can drive the paths that measure the cursor instead
    /// of only their "no answer" branch.
    #[cfg(test)]
    pub(crate) fn sink_with_cursor_at(position: (u16, u16)) -> Self {
        Output::Sink(std::io::sink(), Some(position)).into()
    }

    /// Writer that buffers everything written to it, so a test can inspect the
    /// emitted bytes after painting.
    #[cfg(test)]
    pub(crate) fn capture() -> Self {
        Output::Capture(Vec::new()).into()
    }

    /// Like [`W::capture`], but the write that would pass `bytes` written
    /// stops there and the next one fails, once. Later writes are captured.
    #[cfg(test)]
    pub(crate) fn fail_once_after(bytes: usize) -> Self {
        Output::FailOnce {
            captured: Vec::new(),
            remaining: bytes,
            failed: false,
        }
        .into()
    }

    /// Whether a [`W::fail_once_after`] writer has failed its write. Panics on
    /// any other writer.
    #[cfg(test)]
    pub(crate) fn has_failed(&self) -> bool {
        match &self.output {
            Output::FailOnce { failed, .. } => *failed,
            _ => panic!("has_failed() called on a writer that does not fail"),
        }
    }

    /// Like [`W::capture`], but answering cursor queries from a
    /// `width` by `height` screen; see [`Output::Screen`].
    #[cfg(test)]
    pub(crate) fn screen(width: u16, height: u16) -> Self {
        Output::Screen(Vec::new(), Box::new(TestScreen::new(width, height))).into()
    }

    /// The screen a [`W::screen`] writer answers from, to feed it output that
    /// did not come from the painter. Panics on any other writer.
    #[cfg(test)]
    pub(crate) fn terminal_screen(&mut self) -> &mut TestScreen {
        match &mut self.output {
            Output::Screen(_, screen) => screen,
            _ => panic!("terminal_screen() called on a writer without a screen"),
        }
    }

    /// Bytes captured so far. Panics on a writer that keeps none.
    #[cfg(test)]
    pub(crate) fn captured(&self) -> &[u8] {
        match &self.output {
            Output::Capture(buf)
            | Output::Screen(buf, _)
            | Output::FailOnce { captured: buf, .. } => buf,
            _ => panic!("captured() called on a non-capturing writer"),
        }
    }
}

impl Write for W {
    /// Takes the bytes up to the first `\n`, or that `\n` alone, which goes
    /// out as `\r\n` unless a `\r` came right before it.
    ///
    /// One piece per call, so the count returned is always of bytes of `buf`,
    /// whatever the output took of them.
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        self.writes = self.writes.wrapping_add(1);
        if buf.first() == Some(&b'\n') {
            if !self.after_cr {
                self.output.write_all(b"\r")?;
                // Should the `\n` fail, a retry does not send a second `\r`.
                self.after_cr = true;
            }
            self.output.write_all(b"\n")?;
            self.after_cr = false;
            return Ok(1);
        }
        let end = buf
            .iter()
            .position(|byte| *byte == b'\n')
            .unwrap_or(buf.len());
        let written = self.output.write(&buf[..end])?;
        if let Some(last) = buf[..written].last() {
            self.after_cr = *last == b'\r';
        }
        Ok(written)
    }

    fn flush(&mut self) -> Result<()> {
        self.output.flush()
    }
}

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        match self {
            Output::Terminal(w) => w.write(buf),
            #[cfg(test)]
            Output::Sink(w, _) => w.write(buf),
            #[cfg(test)]
            Output::Capture(w) => w.write(buf),
            #[cfg(test)]
            Output::FailOnce {
                captured: w,
                remaining,
                failed,
            } => {
                if *failed {
                    return w.write(buf);
                }
                if *remaining == 0 {
                    *failed = true;
                    return Err(std::io::Error::other("injected paint failure"));
                }
                let written = w.write(&buf[..buf.len().min(*remaining)])?;
                *remaining -= written;
                Ok(written)
            }
            #[cfg(test)]
            Output::Screen(w, _) => w.write(buf),
        }
    }

    fn flush(&mut self) -> Result<()> {
        match self {
            Output::Terminal(w) => w.flush(),
            #[cfg(test)]
            Output::Sink(w, _) => w.flush(),
            #[cfg(test)]
            Output::Capture(w) => w.flush(),
            #[cfg(test)]
            Output::FailOnce { captured, .. } => captured.flush(),
            #[cfg(test)]
            Output::Screen(w, screen) => {
                screen.sync(w);
                Ok(())
            }
        }
    }
}

impl W {
    /// Where the terminal's cursor is, as `(column, row)`.
    ///
    /// The real terminal answers for real, and [`W::screen`] from its emulated
    /// screen. Other test writers answer with whatever
    /// [`W::sink_with_cursor_at`] gave them, and otherwise return an error so
    /// paint paths take their "no answer" branch instead of waiting on a tty
    /// that will never reply.
    pub(crate) fn cursor_position(&self) -> Result<(u16, u16)> {
        match &self.output {
            Output::Terminal(_) => {
                let asked = Instant::now();
                cursor::position().map_err(|err| mark_unanswered(err, asked.elapsed()))
            }
            #[cfg(test)]
            Output::Sink(_, position) => position.ok_or_else(no_answer),
            #[cfg(test)]
            Output::Capture(_) => Err(no_answer()),
            // Fails at once, as a query does that could not be written.
            #[cfg(test)]
            Output::FailOnce { .. } => Err(std::io::Error::other("no terminal attached")),
            #[cfg(test)]
            Output::Screen(_, screen) => {
                // A real terminal would answer this only at its timeout, a
                // stall rather than a wrong answer, so fail the test outright.
                assert!(
                    !screen.frame_open(),
                    "cursor query sent inside a synchronized update"
                );
                Ok(screen.reported_cursor())
            }
        }
    }
}

/// The error of a test writer with no terminal behind it: a query that waited
/// out its timeout, without the wait.
#[cfg(test)]
fn no_answer() -> std::io::Error {
    std::io::Error::new(ErrorKind::TimedOut, "no terminal attached")
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PainterSuspendedState {
    previous_prompt_rows_range: RangeInclusive<u16>,
    /// Whether the prompt reached the last row of the screen it was captured on.
    /// Recorded here rather than tested at re-use, since by then the screen may have
    /// been resized by whatever ran in between.
    was_flush_at_bottom: bool,
    /// The cell the cursor sat on when the painter was suspended, `None` when the
    /// terminal could not be queried. An in-place return lands on exactly this
    /// cell again; a program that scrolled the screen does not.
    cursor: Option<(u16, u16)>,
}

impl PainterSuspendedState {
    /// Whether the prompt captured in this state can be drawn again where it was,
    /// given the cell the cursor is on now that the host has returned.
    ///
    /// Above the bottom row the stored range decides on its own, as it always has.
    /// A prompt that sat flush against the bottom is the ambiguous case from
    /// nushell/reedline#1130: a program that scrolled the terminal also returns
    /// inside the stored range. The recorded `cursor` tells the two apart, and
    /// nushell/reedline#1196 is what happens when it is not consulted. A cursor
    /// that could not be recorded counts as moved: without a measurement there
    /// is no ground to claim the screen is untouched.
    fn can_reuse_prompt_at(&self, (column, row): (u16, u16)) -> bool {
        let inside_range = self.previous_prompt_rows_range.contains(&row);
        let cursor_unmoved = Some((column, row)) == self.cursor;
        inside_range && (!self.was_flush_at_bottom || cursor_unmoved)
    }
}

/// Screen bounds of the right prompt when it is visible.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RightPromptBounds {
    pub row: u16,
    pub start_col: u16,
    pub end_col: u16,
}

#[derive(Debug, Clone)]
pub(crate) struct RenderSnapshot {
    pub screen_width: u16,
    pub screen_height: u16,
    pub prompt_start_row: u16,
    pub prompt_height: u16,
    pub large_buffer: bool,
    pub prompt_str_left: String,
    pub prompt_indicator: String,
    pub before_cursor: String,
    pub after_cursor: String,
    pub first_buffer_col: u16,
    pub menu_active: bool,
    pub menu_start_row: Option<u16>,
    pub status_start_row: Option<u16>,
    pub large_buffer_extra_rows_after_prompt: Option<usize>,
    pub large_buffer_offset: Option<usize>,
    pub right_prompt: Option<RightPromptBounds>,
}

#[derive(Debug, PartialEq, Eq)]
enum PromptRowSelector {
    UseExistingPrompt { start_row: u16 },
    MakeNewPrompt { new_row: u16 },
}

/// Query the cursor position unless the terminal explicitly declares itself dumb.
///
/// `TERM=dumb` does not provide cursor-position reporting, so avoid issuing a
/// query that cannot be answered. Otherwise delegate to the painter's writer,
/// which keeps terminal I/O testable.
fn cursor_position_for_term(stdout: &W, is_term_dumb: bool) -> Result<Option<(u16, u16)>> {
    if is_term_dumb {
        Ok(None)
    } else {
        stdout.cursor_position().map(Some)
    }
}

fn right_prompt_row_left_width(lines: &PromptLines) -> u16 {
    let width = if !lines.right_prompt_on_last_line && lines.prompt_str_left.contains('\n') {
        line_width(lines.prompt_str_left.split('\n').next().unwrap_or(""))
    } else {
        line_width(lines.prompt_str_left.rsplit('\n').next().unwrap_or(""))
            + line_width(&lines.prompt_indicator)
            + line_width(lines.before_cursor.split('\n').next().unwrap_or(""))
    };
    u16::try_from(width).unwrap_or(u16::MAX)
}

/// The lines an external message prints as. A newline ends a line rather
/// than starting an empty one, so `"a\n"` is one line and `""` still takes a
/// row. A `\r` before a newline goes with it.
fn message_lines(message: &str) -> impl Iterator<Item = &str> {
    message
        .strip_suffix('\n')
        .unwrap_or(message)
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
}

// Selects the row where the next prompt should start on, taking into account whether it should
// re-use a previous prompt.
fn select_prompt_row(
    suspended_state: Option<&PainterSuspendedState>,
    (column, row): (u16, u16), // NOTE: Positions are 0 based here
) -> PromptRowSelector {
    if let Some(painter_state) = suspended_state {
        if painter_state.can_reuse_prompt_at((column, row)) {
            let start_row = *painter_state.previous_prompt_rows_range.start();
            return PromptRowSelector::UseExistingPrompt { start_row };
        }
    }

    // Assumption: if the cursor is not on the zeroth column,
    //   there is content we want to leave intact, thus advance to the next row.
    let new_row = if column > 0 { row + 1 } else { row };
    PromptRowSelector::MakeNewPrompt { new_row }
}

/// Layout values computed once per paint cycle, shared between rendering and snapshot creation.
pub(crate) struct PromptLayout {
    /// Total rows scrolled off the top (before prompt adjustment).
    extra_rows: usize,
    /// Rows scrolled off after subtracting prompt lines.
    extra_rows_after_prompt: usize,
    /// Lines to skip from before_cursor for menu space (large buffer only).
    large_buffer_offset: Option<usize>,

    /// Right prompt bounds (`Some` when rendered).
    right_prompt: Option<RightPromptBounds>,

    /// Row where the menu starts.
    menu_start_row: Option<u16>,

    /// Row where the status line starts, `None` when none is drawn. Below
    /// the buffer and its hint, or, with a menu open, below the cursor's row
    /// and above the menu.
    status_start_row: Option<u16>,

    /// Whether the rows from `status_start_row` end with the prompt footer.
    /// False when the footer gave its rows to a menu, or there is none.
    status_with_footer: bool,

    /// Buffer start column on first visible line.
    first_buffer_col: u16,
}

/// Cached row where the prompt starts on screen, together with its
/// freshness.
///
/// Call [`PromptStartRow::invalidate`] from any new code path that
/// yields the tty or writes content the painter doesn't track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptStartRow {
    /// No row known yet (pre-`initialize_prompt_position`).
    Unverified,
    /// Last-known row, but something may have moved the cursor or written
    /// content the painter doesn't model since. The next `repaint_buffer`
    /// must re-query before trusting it.
    Stale(u16),
    /// A resize happened and the terminal reported the *cursor* on
    /// `cursor_row`. Where the prompt starts relative to it depends on how many
    /// rows the prompt and the text before the cursor take at the new width,
    /// which only the next `repaint_buffer` knows; it resolves this with
    /// [`PromptStartRow::resolve_resize`].
    Resized { cursor_row: u16 },
    /// Row matches the terminal as of the last successful query or paint.
    Verified(u16),
    /// The row is not known and was never asked for: the prompt starts on
    /// the row the cursor was on when it began, and the cursor is this many
    /// rows below that one now. Only the frame painter leaves it so. It
    /// draws from the cursor and needs no more, and whatever does need the
    /// screen row asks for the cursor then, see
    /// `Painter::settle_floating_anchor`.
    Floating(u16),
    /// As [`PromptStartRow::Floating`], but something may have moved the
    /// cursor since. The next paint asks the terminal where it is.
    FloatingStale(u16),
}

impl PromptStartRow {
    /// Painter's best understanding of the prompt's screen row,
    /// regardless of freshness. Defaults to `0` when never initialized,
    /// which should only happen before `initialize_prompt_position` runs;
    /// we don't expect that to happen in normal flow.
    pub(crate) fn last_known_row(self) -> u16 {
        match self {
            PromptStartRow::Verified(r) | PromptStartRow::Stale(r) => r,
            // Between a resize and the next paint only the cursor row is known.
            // The prompt starts on it or above it.
            PromptStartRow::Resized { cursor_row } => cursor_row,
            // A frame drawn from the cursor counts its rows from 0.
            PromptStartRow::Unverified
            | PromptStartRow::Floating(_)
            | PromptStartRow::FloatingStale(_) => 0,
        }
    }

    /// Turn a [`PromptStartRow::Resized`] cursor row into the row the prompt
    /// starts on. `lines_before_cursor` is the number of rows from the prompt
    /// start through the cursor's row at the current width, so at least 1.
    /// Every other state is left alone.
    pub(crate) fn resolve_resize(&mut self, lines_before_cursor: u16) {
        if let PromptStartRow::Resized { cursor_row } = self {
            debug_assert!(
                lines_before_cursor >= 1,
                "lines_before_cursor counts the cursor's own row"
            );
            let r = cursor_row.saturating_sub(lines_before_cursor - 1);
            // The row is derived from the cursor position the terminal just
            // reported, and the drift check only repairs a row that sits
            // below the cursor, so there is nothing left to verify.
            *self = PromptStartRow::Verified(r);
        }
    }

    /// Record `row` as freshly verified.
    pub(crate) fn mark_verified(&mut self, row: u16) {
        *self = PromptStartRow::Verified(row);
    }

    /// How many rows below its first row a prompt drawn from the cursor
    /// has the cursor, `None` for a prompt with a screen row or none yet.
    pub(crate) fn rows_below_start(self) -> Option<u16> {
        match self {
            PromptStartRow::Floating(below) | PromptStartRow::FloatingStale(below) => Some(below),
            _ => None,
        }
    }

    /// Demote to stale, preserving the last-known row if any. Idempotent.
    pub(crate) fn invalidate(&mut self) {
        match *self {
            PromptStartRow::Verified(r) => *self = PromptStartRow::Stale(r),
            PromptStartRow::Floating(below) => *self = PromptStartRow::FloatingStale(below),
            _ => {}
        }
    }
}

/// Implementation of the output to the terminal
pub struct Painter {
    // Stdout
    stdout: W,
    prompt_start_row: PromptStartRow,
    // The number of lines that the prompt takes up
    prompt_height: u16,
    terminal_size: (u16, u16),
    /// Cached terminal policy, refreshed on resize.
    term_is_dumb: bool,
    /// Whether the terminal reflows its lines on a resize, see
    /// [`term_reflows`], read once: the environment does not change.
    term_reflows: bool,
    last_required_lines: u16,
    large_buffer: bool,
    after_cursor_lines: Option<String>,
    /// The right prompt as last rendered, with the bounds it was drawn at and
    /// its color already applied: the exit erase clears the cursor's row to the
    /// right, and `move_cursor_to_end` has no `prompt` to re-derive the color
    /// from, so both have to be captured during the paint.
    exit_right_prompt: Option<(String, RightPromptBounds)>,
    /// Optional semantic prompt markers for terminal integration (OSC 133/633)
    semantic_markers: Option<Box<dyn SemanticPromptMarkers>>,
    /// Whether the prompt on screen got its full prompt start marker, so the
    /// paints after it send only the repaint marker. See
    /// [`Painter::primary_prompt_marker`].
    prompt_marked: bool,
    /// Layout computed during the last paint cycle.
    pub(crate) last_layout: Option<PromptLayout>,
    /// Right-prompt row painted above the cursor: `(end_col, left_width)`.
    right_prompt_above_cursor: Option<(u16, u16)>,
    /// Set by `hide_cursor`, cleared by every Show. See [`Painter::show_cursor`].
    cursor_hidden: bool,
    /// Set by `begin_frame`, cleared by `end_frame`, so a paint ends only a
    /// frame that was opened and a plain one sends no marker at all (#1302).
    frame_open: bool,
    /// The screen height whose last row an external-message commit measured
    /// as the real bottom. Until then a commit that scrolls past the last row
    /// asks where it ended, since a short reported height would put the real
    /// cursor below the counted one (#1206). Keyed on the height rather than
    /// reset: a resize, a new reported size or a measured growth changes the
    /// height, and with it the answer.
    bottom_confirmed_at: Option<u16>,
    /// Rows set aside for the status line of the paint being prepared, before
    /// the menus size themselves so they leave those rows free. That paint
    /// takes them, so none outlive it. See [`Painter::reserve_status_rows`].
    status_rows: u16,
    /// Rows set aside for the prompt footer below the status line, the same
    /// way as `status_rows`. A menu that needs rows takes these back first.
    footer_rows: u16,
    /// Rows a menu can take below the reserved status line and footer while
    /// the whole block stays on the screen. Meaningless while neither has
    /// rows.
    menu_room: u16,
    /// Marked by a host completer that took the terminal. The anchor is trusted
    /// otherwise.
    terminal_taken: TerminalTakenSignal,
    /// Whether the terminal is still worth asking where the cursor is.
    query_strikes: QueryStrikes,
    /// How many times the terminal was asked where the cursor is.
    #[cfg(test)]
    cursor_queries: usize,
    /// Whether paints go through the frame layout. Off unless the host turns
    /// it on with `Reedline::with_frame_painter`, while the frame painter
    /// replaces the streaming one: the switch goes away with the streaming
    /// painter.
    paints_frames: bool,
    /// The frame the last paint drew, for click mapping. `None` after a
    /// paint by the streaming painter, which leaves `last_layout` instead.
    /// Read through `Painter::painted_frame`, which knows when it is stale.
    painted_frame: Option<frame::PaintedFrame>,
    /// Rows the frame of the paint being prepared has above its menu, from
    /// `Painter::measure_block_under_menu`. That paint takes them, as it
    /// takes `status_rows`. `None` while the streaming painter paints.
    block_under_menu: Option<u16>,
}

/// How many prompts in a row may have their cursor-position query go
/// unanswered before the painter stops asking. More than one, so that a single
/// late reply (a busy terminal, a slow link) does not cost the anchor for the
/// rest of the session.
const UNANSWERED_QUERY_LIMIT: u8 = 2;

/// How many prompts and resizes a terminal that went silent sits out before
/// it is asked once more. Doubles after every probe that gets no answer, up
/// to [`MAX_PROBE_AFTER`].
const FIRST_PROBE_AFTER: u32 = 8;

/// The longest a silent terminal goes without a probe, in prompts and resizes.
const MAX_PROBE_AFTER: u32 = 512;

/// A failed cursor-position query that took at least this long was a wait
/// for a reply that did not come. crossterm gives the reply 2s.
const QUERY_WAIT_FLOOR: Duration = Duration::from_secs(1);

/// Marks a failed cursor-position query as [`ErrorKind::TimedOut`] if it
/// `waited` for the reply. crossterm reports its timeout as a plain `Other`
/// error, the same kind as a failed write of the query.
fn mark_unanswered(err: std::io::Error, waited: Duration) -> std::io::Error {
    if waited >= QUERY_WAIT_FLOOR {
        std::io::Error::new(ErrorKind::TimedOut, err)
    } else {
        err
    }
}

/// Counts the cursor-position queries a terminal left unanswered, and says
/// when asking again is worth the wait.
///
/// Each unanswered query blocks for crossterm's 2s timeout, and a terminal
/// that never answers would pay that on every prompt (#1010). After
/// [`UNANSWERED_QUERY_LIMIT`] prompts in a row without an answer the terminal
/// counts as silent and is no longer asked. It is probed again after
/// [`FIRST_PROBE_AFTER`] prompts or resizes, then after twice as many, so one
/// that was only slow gets its anchor back, and one that never answers pays
/// the wait ever more rarely.
#[derive(Debug, PartialEq, Eq)]
struct QueryStrikes {
    /// Prompts in a row with an unanswered query.
    strikes: u8,
    /// This prompt has its strike. A second query of the same prompt (after a
    /// resize) that also goes unanswered is the same stall, not a second one.
    struck_this_prompt: bool,
    /// No query until the next prompt or resize. Set by an unanswered query:
    /// the drift check of the first paint comes a moment after the anchor
    /// query and would wait out the same stall.
    resting: bool,
    /// Prompts and resizes sat out since the terminal went silent, or since
    /// the last probe.
    sat_out: u32,
    /// How many to sit out before the next probe.
    probe_after: u32,
}

impl Default for QueryStrikes {
    fn default() -> Self {
        QueryStrikes {
            strikes: 0,
            struck_this_prompt: false,
            resting: false,
            sat_out: 0,
            probe_after: FIRST_PROBE_AFTER,
        }
    }
}

impl QueryStrikes {
    /// Whether the terminal left enough queries unanswered that asking is
    /// not worth the wait.
    fn is_silent(&self) -> bool {
        self.strikes >= UNANSWERED_QUERY_LIMIT
    }

    /// Whether a query is worth making right now.
    fn should_ask(&self) -> bool {
        !self.resting
    }

    /// A new prompt is being anchored.
    fn new_prompt(&mut self) {
        self.struck_this_prompt = false;
        self.next_chance();
    }

    /// The terminal was resized: the prompt gets another query, without a
    /// strike of its own.
    fn resized(&mut self) {
        self.next_chance();
    }

    /// A terminal that answers gets asked. A silent one sits this chance out,
    /// unless a probe is due.
    fn next_chance(&mut self) {
        if !self.is_silent() {
            self.resting = false;
            return;
        }
        self.sat_out = self.sat_out.saturating_add(1);
        self.resting = self.sat_out < self.probe_after;
    }

    /// A query timed out.
    fn unanswered(&mut self) {
        self.resting = true;
        if self.is_silent() {
            // A probe: wait longer for the next one.
            self.sat_out = 0;
            self.probe_after = self.probe_after.saturating_mul(2).min(MAX_PROBE_AFTER);
        } else if !self.struck_this_prompt {
            self.struck_this_prompt = true;
            self.strikes = self.strikes.saturating_add(1);
        }
    }

    /// The terminal answered a query.
    fn answered(&mut self) {
        *self = QueryStrikes::default();
    }
}

impl Painter {
    pub(crate) fn new(stdout: W) -> Self {
        let term = var_os("TERM");
        let term_is_dumb = term_is_dumb(term.as_deref());
        Painter {
            stdout,
            prompt_start_row: PromptStartRow::Unverified,
            prompt_height: 0,
            terminal_size: (0, 0),
            term_is_dumb,
            term_reflows: term_reflows(|key| var_os(key)),
            last_required_lines: 0,
            large_buffer: false,
            after_cursor_lines: None,
            exit_right_prompt: None,
            semantic_markers: None,
            prompt_marked: false,
            last_layout: None,
            right_prompt_above_cursor: None,
            cursor_hidden: false,
            frame_open: false,
            bottom_confirmed_at: None,
            status_rows: 0,
            footer_rows: 0,
            menu_room: 0,
            terminal_taken: TerminalTakenSignal::default(),
            query_strikes: QueryStrikes::default(),
            #[cfg(test)]
            cursor_queries: 0,
            paints_frames: false,
            painted_frame: None,
            block_under_menu: None,
        }
    }

    /// The signal completers mark when they take the terminal.
    pub(crate) fn terminal_taken_signal(&self) -> TerminalTakenSignal {
        self.terminal_taken.clone()
    }

    /// Whether paints go through the frame layout, which needs the buffer
    /// rendered without its continuation (see
    /// [`PromptLines::with_bare_buffer`]).
    pub(crate) fn paints_frames(&self) -> bool {
        self.paints_frames
    }

    /// Turn the frame layout on or off for the paints it can draw. Off,
    /// every paint goes through the streaming painter. See
    /// [`Reedline::with_frame_painter`](crate::Reedline::with_frame_painter).
    pub(crate) fn set_paints_frames(&mut self, enabled: bool) {
        self.paints_frames = enabled;
    }

    /// Height of the current terminal window.
    ///
    /// A lower bound on the real height, not a reading: the reported size,
    /// raised to fit rows measured by `Painter::measure_cursor_position`.
    pub fn screen_height(&self) -> u16 {
        self.terminal_size.1
    }

    /// Width of the current terminal window
    pub fn screen_width(&self) -> u16 {
        self.terminal_size.0
    }

    /// Sets the semantic prompt markers for terminal integration (OSC 133/633)
    pub(crate) fn set_semantic_markers(&mut self, markers: Option<Box<dyn SemanticPromptMarkers>>) {
        self.semantic_markers = markers;
    }

    /// Returns a reference to the semantic prompt markers, if any
    pub(crate) fn semantic_markers(&self) -> Option<&dyn SemanticPromptMarkers> {
        self.semantic_markers.as_deref()
    }

    /// The marker that opens the primary prompt on this paint, if markers
    /// are on.
    ///
    /// The full [`SemanticPromptMarkers::prompt_start`] goes out once per
    /// prompt, the repaint marker every time after. Not on every paint: OSC
    /// 133's `A` starts a fresh line, and a terminal that sees it before the
    /// cursor reaches column 0 (ConPTY passes it ahead of the move) scrolls
    /// one row per keystroke at the bottom of the screen. Call
    /// [`Painter::remark_prompt`] where the prompt moved or the screen was
    /// cleared.
    ///
    /// `reflowed` picks [`SemanticPromptMarkers::reflowed_prompt_start`] as
    /// the full prompt start, for the frame painter.
    fn primary_prompt_marker(&self, reflowed: bool) -> Option<String> {
        let markers = self.semantic_markers.as_deref()?;
        let marker = if self.prompt_marked {
            markers.prompt_repaint()
        } else if reflowed {
            markers.reflowed_prompt_start(PromptKind::Primary)
        } else {
            markers.prompt_start(PromptKind::Primary)
        };
        Some(marker.into_owned())
    }

    /// Send the full prompt start marker again on the next paint, since the
    /// prompt is new or the row its last one marked no longer holds it.
    fn remark_prompt(&mut self) {
        self.prompt_marked = false;
    }

    /// Asks the terminal where the cursor is, taking the answer as a floor on
    /// the screen height.
    ///
    /// A terminal only reports rows it has, so a measured row proves the screen
    /// holds at least `row + 1` — outranking a `terminal::size()` shorter than
    /// the window really attached (a serial console reporting `0x0`, a pty left
    /// at 24x80, a missed `SIGWINCH`). Otherwise an anchor at or below the
    /// believed last row saturates [`Painter::remaining_lines`] to `0` and every
    /// repaint walks the prompt up a row. See nushell/reedline#1205.
    ///
    /// No-op when the reported size is right. Only a freshly reported size (a
    /// new `read_line`, or a resize event) lowers the height again, so read it
    /// *after* calling this, not before.
    ///
    /// `Ok(None)` is [`cursor_position_for_term`]'s: no query was made, so
    /// there is no row to grow to.
    ///
    /// A terminal that has gone silent (see [`QueryStrikes`]), or that
    /// already left a query of this prompt unanswered, is not asked. That is
    /// an `Err`, the same as a query that timed out, so every caller falls
    /// back exactly as it would after the wait. Only a timeout counts against
    /// the terminal: a query that fails at once (the write of it did) cost no
    /// wait, so there is none to save by not asking.
    fn measure_cursor_position(&mut self) -> Result<Option<(u16, u16)>> {
        if !self.query_strikes.should_ask() {
            return Err(std::io::Error::new(
                ErrorKind::TimedOut,
                "the terminal does not answer cursor position queries",
            ));
        }
        #[cfg(test)]
        {
            self.cursor_queries += 1;
        }
        let position = match cursor_position_for_term(&self.stdout, self.term_is_dumb) {
            Ok(position) => position,
            Err(err) => {
                if err.kind() == ErrorKind::TimedOut {
                    self.query_strikes.unanswered();
                }
                return Err(err);
            }
        };
        if let Some((_, row)) = position {
            self.query_strikes.answered();
            self.grow_screen_height_to_fit_row(row);
        }
        Ok(position)
    }

    /// Reconcile a stale anchor: something yielded the tty since the last paint
    /// (a resize, an external completer, `$EDITOR`, an idle callback) and may
    /// have scrolled our content. Both paths that draw from the anchor run
    /// this first, so they agree on where the block starts. It queries the
    /// cursor, so it has to run before a synchronized frame opens.
    fn reconcile_stale_anchor(&mut self) {
        if self.terminal_taken.take() {
            self.prompt_start_row.invalidate();
            // Whoever took the terminal may have drawn on it, wherever the
            // cursor is found below.
            self.painted_frame = None;
        }
        if let PromptStartRow::Stale(row) = self.prompt_start_row {
            // Cursor above the cached row => content scrolled up while the tty
            // was yielded. Re-anchor to the cursor (ground truth) rather than
            // homing to row 0, which would yank the prompt to the top. The `+1`
            // allows for output that left the cursor on the prompt row.
            // See nushell/reedline#1130.
            let anchor = match self.measure_cursor_position() {
                Ok(Some((_, cursor_row))) if cursor_row + 1 < row => cursor_row,
                _ => row,
            };
            if anchor != row {
                // The prompt draws on another row than the one marked.
                self.remark_prompt();
            }
            // The measure above grew the height to fit the row it read, but the
            // anchor kept here can be further down than that. Grow to fit the
            // one actually committed to, or `remaining_lines` reads 0 and the
            // paint scrolls for no reason -- the bug this all exists to remove.
            self.grow_screen_height_to_fit_row(anchor);
            self.prompt_start_row.mark_verified(anchor);
        }
        if matches!(self.prompt_start_row, PromptStartRow::FloatingStale(_)) {
            self.settle_floating_anchor();
        }
    }

    /// Raises the believed screen height so that `row` is on screen.
    fn grow_screen_height_to_fit_row(&mut self, row: u16) {
        self.terminal_size.1 = self.terminal_size.1.max(row.saturating_add(1));
    }

    /// Returns the empty lines from the prompt down, less the rows set aside
    /// for the status line, which draws between the buffer and a menu.
    pub fn remaining_lines_real(&self) -> u16 {
        self.remaining_lines().saturating_sub(self.prompt_height)
    }

    /// Rows a status line can take below a block of `block_rows` while the
    /// whole block stays on the screen. Past that the paint takes the
    /// large-buffer path, which draws no status line.
    pub(crate) fn status_room(&self, block_rows: u16) -> u16 {
        self.screen_height()
            .saturating_sub(block_rows)
            .saturating_sub(1)
    }

    /// Set aside the `rows` of the next paint's status line when they fit in
    /// `room`, from [`Painter::status_room`], so a menu sizing itself from
    /// [`Painter::remaining_lines`] leaves them free. A status line that does
    /// not fit gives way to the buffer and gets none.
    #[cfg(test)]
    pub(crate) fn reserve_status_rows(&mut self, rows: u16, room: u16) {
        self.reserve_status_and_footer_rows(rows, 0, room);
    }

    /// [`Painter::reserve_status_rows`] with the prompt footer's `footer_rows`
    /// below the status line. The footer gives way first: it gets none when
    /// both do not fit in `room`, and the status line still gets its rows.
    pub(crate) fn reserve_status_and_footer_rows(
        &mut self,
        status_rows: u16,
        footer_rows: u16,
        room: u16,
    ) {
        (self.status_rows, self.footer_rows) = fit_status_rows(status_rows, footer_rows, room);
        self.menu_room = room
            .saturating_sub(self.status_rows)
            .saturating_sub(self.footer_rows);
    }

    /// Rows set aside below the buffer for the paint being prepared: the
    /// status line and the footer.
    pub(crate) fn reserved_status_rows(&self) -> u16 {
        self.status_rows.saturating_add(self.footer_rows)
    }

    /// Rows a menu can be cut to below the status line and footer set aside
    /// for this paint, so the whole block stays on the screen, when that still
    /// shows `min_rows` of it.
    ///
    /// A menu that would be cut shorter than `min_rows` gets the footer's rows
    /// as well when that is enough, and the paint then drops the footer. `None`
    /// with nothing set aside, where a menu taller than the screen takes the
    /// large-buffer path, and when even that is too short: the menu keeps its
    /// height and takes the status rows back.
    pub(crate) fn menu_room_below_status(&self, min_rows: u16) -> Option<u16> {
        if self.reserved_status_rows() == 0 {
            return None;
        }
        [
            self.menu_room,
            self.menu_room.saturating_add(self.footer_rows),
        ]
        .into_iter()
        .find(|&room| room >= min_rows)
    }

    /// Returns the empty lines below the prompt once it is scrolled to the top.
    ///
    /// A paint scrolls the prompt up to fit the menu below it, so this is the
    /// room a menu laid out now gets when drawn, even when
    /// [`Painter::remaining_lines_real`] still reads the space before the scroll.
    ///
    /// For a frame paint the rows below the block the frame has above its
    /// menu, down to the cursor's row, which is where the layout starts the
    /// menu's area: see `Painter::measure_block_under_menu`. The streaming
    /// painter counts the prompt alone, also under a buffer of several rows.
    pub(crate) fn remaining_lines_after_scroll(&self) -> u16 {
        let above = self.block_under_menu.unwrap_or(self.prompt_height);
        self.screen_height().saturating_sub(above)
    }

    /// Rows a menu that needs `min_rows` gets where the block above it
    /// leaves fewer, as below a buffer that fills the screen.
    ///
    /// For a frame paint what the layout keeps for a menu, see
    /// [`kept_menu_rows`](crate::painting::frame::kept_menu_rows). The
    /// streaming painter draws such a menu from the anchor the paint before
    /// left, so it answers with the rows below that.
    pub(crate) fn kept_menu_rows(&self, min_rows: u16) -> u16 {
        match self.block_under_menu {
            Some(_) => crate::painting::frame::kept_menu_rows(min_rows, self.screen_height()),
            None => self.remaining_lines().min(min_rows),
        }
    }

    /// Returns the number of lines that are available or can be made available by
    /// stripping the prompt, less the rows set aside for the status line and
    /// the footer.
    ///
    /// If you want the number of empty lines below the prompt,
    /// use [`Painter::remaining_lines_real`] instead.
    ///
    /// For a frame paint the rows below the block above the menu once the
    /// prompt is scrolled to the top, as
    /// `Painter::remaining_lines_after_scroll` has them: the paint makes
    /// that room, so a menu sized by this is the same wherever on the
    /// screen the prompt is, and does not go by the prompt's row.
    pub fn remaining_lines(&self) -> u16 {
        let rows = match self.block_under_menu {
            Some(_) => self.remaining_lines_after_scroll(),
            None => self
                .screen_height()
                .saturating_sub(self.prompt_start_row.last_known_row()),
        };
        rows.saturating_sub(self.reserved_status_rows())
    }

    /// Computes layout values shared between rendering and snapshot creation.
    ///
    /// `block_rows` is what [`PromptLines::required_lines`] measured for this
    /// paint, before the `status_rows` of its status line. It places the
    /// status line only without a menu, where it is the prompt, the buffer
    /// and the hint.
    fn compute_layout(
        &self,
        lines: &PromptLines,
        menu: Option<&ReedlineMenu>,
        block_rows: u16,
        status_rows: u16,
    ) -> PromptLayout {
        let screen_width = self.screen_width();
        let screen_height = self.screen_height();

        // Large buffer extra rows computation
        let (extra_rows, extra_rows_after_prompt) = if self.large_buffer {
            let prompt_rows_after_first = lines.prompt_height(screen_width) as usize - 1;
            // An empty indicator has no line of its own, but the row it shares
            // with the prompt's last line and the buffer's first is still there.
            let prompt_indicator_lines = lines.prompt_indicator.lines().count().max(1);
            let before_cursor_lines = lines.before_cursor.lines().count();
            let total_lines_before =
                (prompt_rows_after_first + prompt_indicator_lines + before_cursor_lines)
                    .saturating_sub(1);
            let extra = total_lines_before.saturating_sub(screen_height as usize);
            (extra, extra.saturating_sub(prompt_rows_after_first))
        } else {
            (0, 0)
        };

        // Large buffer offset for menu space
        let large_buffer_offset = if self.large_buffer {
            let cursor_distance = lines.distance_from_prompt(screen_width);
            menu.and_then(|menu| {
                if cursor_distance >= screen_height.saturating_sub(1) {
                    let rows = lines
                        .before_cursor
                        .lines()
                        .count()
                        .saturating_sub(extra_rows_after_prompt)
                        .saturating_sub(menu.min_rows() as usize);
                    Some(rows)
                } else {
                    None
                }
            })
        } else {
            None
        };

        // Right prompt layout
        let right_prompt = self.compute_right_prompt(lines, extra_rows);

        // Menu start row
        let menu_start_row = menu.map(|menu| {
            let cursor_distance = lines.distance_from_prompt(screen_width);
            if cursor_distance >= screen_height.saturating_sub(1) {
                screen_height.saturating_sub(menu.min_rows())
            } else {
                self.prompt_start_row.last_known_row() + cursor_distance + 1
            }
        });

        // The status line takes the rows the menu would have started on and
        // pushes the menu below it. Without a menu it follows the whole buffer
        // and the hint, as laid out end to end.
        let status_start_row = (status_rows > 0).then(|| {
            menu_start_row.unwrap_or_else(|| {
                self.prompt_start_row
                    .last_known_row()
                    .saturating_add(block_rows)
            })
        });
        let menu_start_row = menu_start_row.map(|row| row.saturating_add(status_rows));

        // First buffer column
        let first_buffer_col = if self.large_buffer && extra_rows_after_prompt > 0 {
            0
        } else {
            let prompt_line = format!("{}{}", lines.prompt_str_left, lines.prompt_indicator);
            let last_prompt_line = prompt_line.lines().last().unwrap_or_default();
            let width = line_width(last_prompt_line);
            if width > u16::MAX as usize {
                u16::MAX
            } else {
                width as u16
            }
        };

        PromptLayout {
            extra_rows,
            extra_rows_after_prompt,
            large_buffer_offset,
            right_prompt,
            menu_start_row,
            status_start_row,
            status_with_footer: false,
            first_buffer_col,
        }
    }

    /// Whether the terminal declared itself `TERM=dumb`, as of construction
    /// or the last resize.
    pub(crate) fn term_is_dumb(&self) -> bool {
        self.term_is_dumb
    }

    /// Computes the right prompt position when the terminal can position it.
    fn compute_right_prompt(
        &self,
        lines: &PromptLines,
        extra_rows: usize,
    ) -> Option<RightPromptBounds> {
        if self.term_is_dumb
            || lines.prompt_str_right.is_empty()
            || self.large_buffer && extra_rows > 0
        {
            return None;
        }

        let screen_width = self.screen_width();
        let prompt_length_right = line_width(&lines.prompt_str_right);
        let start_position = screen_width.saturating_sub(prompt_length_right as u16);
        let input_width = lines.estimate_right_prompt_line_width(screen_width);

        if input_width > start_position {
            return None;
        }

        let mut row = self.prompt_start_row.last_known_row();
        if lines.right_prompt_on_last_line {
            row += lines.prompt_height(screen_width) - 1;
        }

        Some(RightPromptBounds {
            row,
            start_col: start_position,
            end_col: start_position.saturating_add(prompt_length_right as u16),
        })
    }

    /// Returns the state necessary before suspending the painter (to run a host command event).
    ///
    /// This state will be used to re-initialize the painter to re-use last prompt if possible.
    pub(crate) fn state_before_suspension(&self) -> PainterSuspendedState {
        // One DSR round-trip per suspension is cheap next to whatever the host
        // is about to run, and it turns "might have scrolled" into a fact.
        let cursor = cursor_position_for_term(&self.stdout, self.term_is_dumb)
            .ok()
            .flatten();
        // A prompt whose row was never asked for is that many rows above
        // the cursor just read.
        let start_row = match (self.prompt_start_row.rows_below_start(), cursor) {
            (Some(below), Some((_, row))) => row.saturating_sub(below),
            _ => self.prompt_start_row.last_known_row(),
        };
        let final_row = start_row.saturating_add(self.last_required_lines);
        PainterSuspendedState {
            previous_prompt_rows_range: start_row..=final_row,
            // `final_row` can overshoot the last visible row for a prompt at the very
            // bottom, so this is `>=` rather than an equality.
            was_flush_at_bottom: final_row >= self.screen_height().saturating_sub(1),
            // One DSR round-trip per suspension is cheap next to whatever the host
            // is about to run, and it turns "might have scrolled" into a fact.
            cursor: if self.query_strikes.should_ask() {
                cursor_position_for_term(&self.stdout, self.term_is_dumb)
                    .ok()
                    .flatten()
            } else {
                None
            },
        }
    }

    /// Sets the prompt origin position and screen size for a new line editor
    /// invocation
    ///
    /// Not to be used for resizes during a running line editor, use
    /// [`Painter::handle_resize()`] instead
    pub(crate) fn initialize_prompt_position(
        &mut self,
        suspended_state: Option<&PainterSuspendedState>,
    ) -> Result<()> {
        self.initialize_prompt_position_with_size(terminal::size()?, suspended_state)
    }

    /// [`Painter::initialize_prompt_position`] with the size passed in, since
    /// `terminal::size()` needs a tty and so cannot run under test.
    pub(crate) fn initialize_prompt_position_with_size(
        &mut self,
        reported_size: (u16, u16),
        suspended_state: Option<&PainterSuspendedState>,
    ) -> Result<()> {
        // A new prompt is drawn on rows the frame of the last one never
        // was, wherever it lands.
        self.painted_frame = None;
        self.right_prompt_above_cursor = None;
        // The position measured here already reflects any earlier taking of the terminal.
        self.terminal_taken.take();
        // Update the terminal size
        self.terminal_size = {
            // if reported size is 0, 0 -
            // use a default size to avoid divide by 0 panics
            if reported_size == (0, 0) {
                (80, 24)
            } else {
                reported_size
            }
        };
        self.anchor_prompt(suspended_state)
    }

    /// Establishes the prompt's start row for a new line editor invocation by
    /// asking the terminal where the cursor is.
    fn anchor_prompt(&mut self, suspended_state: Option<&PainterSuspendedState>) -> Result<()> {
        // A new prompt, wherever it lands.
        self.remark_prompt();
        // A new prompt gets a query of its own again, unless the terminal
        // went silent and no probe is due. Also for a prompt drawn from the
        // cursor, which asks nothing here but may after a pause: without it
        // one slow answer there would keep the frame painter from asking
        // for the rest of the session, and a terminal that never answers
        // would never count as silent.
        self.query_strikes.new_prompt();
        if self.paints_frames && suspended_state.is_none() && !self.term_is_dumb {
            return self.start_prompt_at_the_cursor();
        }
        // Hide before asking, not only before painting. The exit path leaves
        // the cursor shown at column 0 of the row the next prompt lands on,
        // and the wait for the query's reply is the longest stretch
        // between that newline and the paint, so a fast terminal renders the
        // bare cursor for a frame (#1231). Flushed: the query goes out through
        // crossterm on stdout, unbuffered, and this hide sits in the stderr
        // buffer until then.
        self.hide_cursor()?;
        self.stdout.flush()?;

        // The terminal may not answer the cursor-position query in time
        // (crossterm gives it a fixed 2s): a terminal busy repainting, a
        // multiplexer briefly holding the reply, a slow remote link. That is
        // a transient condition, not a broken terminal, and this was the only
        // query site that still aborted `read_line` on it. Degrade instead:
        // print a newline so the prompt at least starts at column 0 on a row
        // of its own, keep the row as `Stale` so the next paint's drift check
        // asks again (and itself tolerates no answer), and carry on.
        //
        // The substitute row must be the bottom of the screen, never the
        // last-known row. The drift check only re-anchors when the cursor
        // turns out to be *above* the cached row, so a guess can only be
        // repaired if it errs high. The newline just printed has already
        // moved the cursor past the last-known row in the common REPL case,
        // and `clear_from_anchor` erases down from the anchor, so an
        // undershooting guess wipes the output above the prompt with no way
        // to recover. No row is greater than the bottom, so it is the only
        // guess that always lands on the repairable side.
        let position = match self.measure_cursor_position() {
            Ok(Some(position)) => position,
            Ok(None) => {
                // No query was made: do not add a blank line for every prompt.
                self.prompt_start_row =
                    PromptStartRow::Stale(self.screen_height().saturating_sub(1));
                return Ok(());
            }
            Err(_) => {
                // Preserve #1202's newline recovery for a real query failure.
                self.end_line()?;
                self.prompt_start_row =
                    PromptStartRow::Stale(self.screen_height().saturating_sub(1));
                return Ok(());
            }
        };
        let prompt_selector = select_prompt_row(suspended_state, position);
        let new_row = match prompt_selector {
            PromptRowSelector::UseExistingPrompt { start_row } => start_row,
            PromptRowSelector::MakeNewPrompt { new_row } => {
                // If we are on the last line and would move beyond the last line, we need to make
                // room for the prompt.
                // Otherwise printing the prompt would scroll off the stored prompt
                // origin, causing issues after repaints.
                //
                // Equality suffices: the height was grown to fit the measured
                // row, so `new_row` is at most `screen_height()`. The other arm
                // skips this guard but is bounded by `select_prompt_row` only
                // re-using a range that contains that row.
                if new_row == self.screen_height() {
                    self.end_line()?;
                    new_row.saturating_sub(1)
                } else {
                    new_row
                }
            }
        };
        // Reaching here means the cursor position was measured successfully;
        // the no-measurement path returned above with a stale bottom-row fallback.
        self.prompt_start_row.mark_verified(new_row);
        Ok(())
    }

    /// Start a prompt on the row the cursor is on, or on the next one if
    /// something is left on that row, without asking the terminal where
    /// the cursor is. For the frame painter, which draws from the cursor.
    ///
    /// The row is filled with as many spaces as the screen has columns,
    /// then the cursor is sent to the first column. From the first column
    /// the spaces end on the last one, where a terminal waits with its
    /// wrap, and the cursor comes back to the same row. From any other
    /// column they wrap, and it ends up on the next row, below whatever
    /// output did not end its line. zsh and fish find their row the same
    /// way, with a mark for the first of the spaces.
    ///
    /// What it costs: an output line that did not end is one line with
    /// the prompt's row to the terminal, for a copy and when it reflows.
    fn start_prompt_at_the_cursor(&mut self) -> Result<()> {
        self.hide_cursor()?;
        let fill = " ".repeat(usize::from(self.screen_width()));
        self.stdout.queue(Print(fill))?.queue(Print("\r"))?;
        self.prompt_start_row = PromptStartRow::Floating(0);
        Ok(())
    }

    /// Mark `prompt_start_row` as possibly out of sync — the next
    /// `repaint_buffer` will re-query the terminal. Call from any path
    /// that lets something other than reedline's rendering move the
    /// cursor (e.g. `$EDITOR`).
    pub(crate) fn invalidate_prompt_start_row(&mut self) {
        self.prompt_start_row.invalidate();
    }

    /// What every paint starts with, whichever painter draws it: styling and
    /// cursor out of the way, then the anchor settled, so that nothing is
    /// drawn before the terminal queries finish.
    ///
    /// `prompt_rows` is the height of the prompt as this paint lays it out,
    /// and `rows_before_cursor` the rows from its first one down to the
    /// cursor's, which is what a resize leaves to find the anchor by.
    ///
    /// Returns whether the anchor was never set. Unreachable in normal flow,
    /// since `initialize_prompt_position` runs first, thus only a release
    /// build gets to see `true`.
    fn begin_paint(&mut self, prompt_rows: u16, rows_before_cursor: u16) -> Result<bool> {
        // Reset any ANSI styling that may have been left by external commands
        // This ensures the prompt is not affected by previous output styling
        // Note: Attribute::Reset (SGR 0) resets all attributes including colors
        self.stdout.queue(SetAttribute(Attribute::Reset))?;

        self.hide_cursor()?;

        self.prompt_height = prompt_rows;

        // Calibrate prompt start position for multi-line prompt/content before cursor. Check issue #841/#848/#930
        self.prompt_start_row.resolve_resize(rows_before_cursor);

        self.reconcile_stale_anchor();

        let anchor_uninitialized = self.prompt_start_row == PromptStartRow::Unverified;
        debug_assert!(
            !anchor_uninitialized,
            "a paint reached before initialize_prompt_position"
        );
        Ok(anchor_uninitialized)
    }

    /// Main painter for the prompt and buffer
    /// It queues all the actions required to print the prompt together with
    /// lines that make the buffer.
    /// Using the prompt lines object in this function it is estimated how the
    /// prompt should scroll up and how much space is required to print all the
    /// lines for the buffer
    ///
    /// Note. The `ScrollUp` operation in `crossterm` deletes lines from the top of
    /// the screen.
    ///
    /// The status line of `lines` draws on the rows
    /// [`Painter::reserve_status_rows`] set aside for this paint, none without.
    pub(crate) fn repaint_buffer(
        &mut self,
        prompt: &dyn Prompt,
        lines: &PromptLines,
        prompt_mode: PromptEditMode,
        menu: Option<&ReedlineMenu>,
        use_ansi_coloring: bool,
        cursor_config: &Option<CursorConfig>,
    ) -> Result<()> {
        // Whichever painter draws this paint, the frame of the one before is
        // not what the screen shows after it. Until then it is what a frame
        // paint writes over, as long as the screen still shows it.
        if self.paints_frames {
            self.check_screen_after_a_pause();
        }
        if !self.paints_frames || !self.frame_is_still_on_screen() {
            self.painted_frame = None;
        }

        // Taken first, so a paint that reserves none, as history search's
        // does, never inherits the rows of the one before.
        let reserved_status_rows = std::mem::take(&mut self.status_rows);
        let reserved_footer_rows = std::mem::take(&mut self.footer_rows);
        // What a menu was told for this paint is not true of the next.
        self.block_under_menu = None;

        // After the takes, so a frame paint consumes the rows too.
        if self.paints_frames {
            self.right_prompt_above_cursor = None;
            return self.repaint_frame(
                prompt,
                lines,
                prompt_mode,
                menu,
                reserved_status_rows,
                reserved_footer_rows,
                use_ansi_coloring,
                cursor_config,
            );
        }

        // This painter draws by screen rows, also where a frame paint
        // before it never asked for one.
        self.settle_floating_anchor();
        let screen_width = self.screen_width();
        let lines_before_cursor = lines.required_lines(screen_width, true, None);
        let right_prompt_above_cursor = self.right_prompt_above_cursor.take();
        let right_prompt_reflow_extra = if self.term_reflows && screen_width > 0 {
            right_prompt_above_cursor.map_or(0, |(end_col, left_width)| {
                let terminal_rows = end_col.div_ceil(screen_width).max(1);
                let layout_rows = left_width.div_ceil(screen_width).max(1);
                terminal_rows.saturating_sub(layout_rows)
            })
        } else {
            0
        };
        // In release, home to row 0 rather than draw over the content there.
        let anchor_uninitialized = self.begin_paint(
            lines.prompt_height(screen_width),
            lines_before_cursor.saturating_add(right_prompt_reflow_extra),
        )?;

        // Distance parameters, computed after reconciling so they reflect the
        // re-anchored row and the height the reconcile may have grown. Reading
        // the height earlier splits the paint across two screens: `large_buffer`
        // would judge against the old, short one and reset the anchor to row 0.
        let screen_height = self.screen_height();
        // Every row from the anchor down: the status rows are among the
        // `required_lines` this has to hold.
        let remaining_lines = screen_height.saturating_sub(self.prompt_start_row.last_known_row());
        let block_rows = lines.required_lines(screen_width, false, menu);
        // The rows were set aside before the menu sized itself. One that could
        // not shrink enough to leave them free takes them back, the footer's
        // first, which keeps the status line out of the large-buffer path.
        let (status_rows, footer_rows) = fit_status_rows(
            reserved_status_rows,
            reserved_footer_rows,
            self.status_room(block_rows),
        );
        let status_rows = status_rows + footer_rows;
        let required_lines = block_rows + status_rows;

        // No frame of its own: a paint normally fits the writer's buffer and
        // goes out as one write, and a multiplexer that handles the frame
        // itself redraws the pane at every end marker, which flickered on
        // each keystroke (#1302). A paint larger than the `BufWriter` buffer
        // spans several writes with no frame around them, so a terminal may
        // draw between two of them. A frame `print_external_message` left open
        // is still ended below, even if drawing fails, so a recoverable
        // write error cannot leave updates suspended.
        let painted = (|| -> Result<()> {
            // Marking the painter state as larger buffer to avoid animations
            self.large_buffer = required_lines >= screen_height;

            // Moving the start position of the cursor based on the size of the required lines
            if self.large_buffer || anchor_uninitialized {
                for _ in 0..screen_height.saturating_sub(lines_before_cursor) {
                    self.stdout.queue(Print("\n"))?;
                }
                // The reset puts the prompt at row 0; cache is back in sync.
                self.prompt_start_row.mark_verified(0);
            } else if required_lines >= remaining_lines {
                let extra = required_lines.saturating_sub(remaining_lines);
                self.queue_universal_scroll(extra)?;
                let scrolled_row = self.prompt_start_row.last_known_row().saturating_sub(extra);
                self.prompt_start_row.mark_verified(scrolled_row);
            }

            let anchor_row = self.prompt_start_row.last_known_row();
            let mut layout = self.compute_layout(lines, menu, block_rows, status_rows);
            layout.status_with_footer = footer_rows > 0;

            // Moving the cursor to the start of the prompt
            // from this position everything will be printed
            //
            // Over the previous paint where that is safe, so a terminal that
            // draws partway through shows the old text instead of an erased
            // block (#1302). What the new text does not cover is erased once
            // it is all printed.
            let in_place = (!anchor_uninitialized)
                .then(|| self.in_place_rows(lines, menu, &layout, anchor_row))
                .flatten();
            match in_place {
                Some(_) => {
                    self.stdout.queue(cursor::MoveTo(0, anchor_row))?;
                }
                None => self.clear_from_anchor(anchor_row)?,
            }

            let margin_cursor_row = if self.large_buffer {
                self.print_large_buffer(prompt, lines, menu, use_ansi_coloring, &layout)?
            } else {
                self.print_small_buffer(prompt, lines, menu, use_ansi_coloring, &layout)?
            };

            if let Some(widths) = &in_place {
                self.erase_leftovers(widths, anchor_row, &layout)?;
            }

            self.exit_right_prompt = layout.right_prompt.map(|rp| {
                let text = if use_ansi_coloring {
                    format!(
                        "{}{}",
                        prompt.get_prompt_right_color().prefix(),
                        lines.prompt_str_right
                    )
                } else {
                    lines.prompt_str_right.to_string()
                };
                (text, rp)
            });

            let cursor_row = anchor_row.saturating_add(lines_before_cursor.saturating_sub(1));
            self.right_prompt_above_cursor = layout
                .right_prompt
                .filter(|rp| rp.row < cursor_row)
                .map(|rp| (rp.end_col, right_prompt_row_left_width(lines)));

            self.last_layout = Some(layout);

            // The last_required_lines is used to calculate safe range of the current prompt.
            self.last_required_lines = required_lines;

            let after_cursor = lines.exit_after_cursor.unwrap_or(lines.after_cursor);
            self.after_cursor_lines = if !after_cursor.is_empty() {
                Some(after_cursor.to_string())
            } else {
                None
            };

            // It has to happen *here*, after every print: the position
            // `SavePosition` recorded is also the print head for the text after the
            // cursor, so disambiguating it earlier either writes a glyph onto an
            // unreserved row or overwrites the cell the next row's first grapheme
            // belongs in. Nothing is drawn at this point, so a bare move disturbs
            // neither.
            self.queue_cursor_placement(margin_cursor_row)?;

            let shape = cursor_config
                .as_ref()
                .and_then(|shapes| shapes.shape_for(&prompt_mode));
            if let Some(shape) = shape {
                self.stdout.queue(shape)?;
            }
            self.stdout.queue(cursor::Show)?;
            self.cursor_hidden = false;

            Ok(())
        })();
        let ended = self.end_frame().and_then(|()| self.stdout.flush());
        painted.and(ended)
    }

    /// Captures the current screen layout into a [`RenderSnapshot`] that records
    /// prompt geometry, buffer positions, right-prompt bounds, and menu state.
    /// This snapshot is later used by [`Self::screen_to_buffer_offset`] to map a
    /// terminal (column, row) click coordinate to a byte offset in the editing buffer.
    pub(crate) fn render_snapshot(
        &self,
        lines: &PromptLines,
        menu: Option<&ReedlineMenu>,
        raw_before: &str,
        raw_after: &str,
        layout: &PromptLayout,
    ) -> RenderSnapshot {
        let large_buffer_extra_rows_after_prompt = if self.large_buffer {
            Some(layout.extra_rows_after_prompt)
        } else {
            None
        };
        let large_buffer_offset = layout.large_buffer_offset;

        RenderSnapshot {
            screen_width: self.screen_width(),
            screen_height: self.screen_height(),
            prompt_start_row: self.prompt_start_row.last_known_row(),
            prompt_height: self.prompt_height,
            large_buffer: self.large_buffer,
            prompt_str_left: lines.prompt_str_left.to_string(),
            prompt_indicator: lines.prompt_indicator.to_string(),
            before_cursor: raw_before.to_string(),
            after_cursor: raw_after.to_string(),
            first_buffer_col: layout.first_buffer_col,
            menu_active: menu.is_some(),
            menu_start_row: layout.menu_start_row,
            status_start_row: layout.status_start_row,
            large_buffer_extra_rows_after_prompt,
            large_buffer_offset,
            right_prompt: layout.right_prompt,
        }
    }

    /// Maps a terminal screen coordinate (column, row) to a byte offset in the
    /// combined editing buffer (`before_cursor + after_cursor`).
    ///
    /// Returns `None` when the click lands outside the editable area: above the
    /// prompt, inside the right prompt, on the status line, inside the menu,
    /// or past the end of visible buffer content.
    ///
    /// The algorithm walks grapheme-by-grapheme through the visible portion of
    /// the buffer, tracking the current (row, col) on screen. Wide characters
    /// and line wrapping are accounted for. When the tracked position matches
    /// the target coordinate, the corresponding byte offset is returned.
    pub(crate) fn screen_to_buffer_offset(
        &self,
        snapshot: &RenderSnapshot,
        column: u16,
        row: u16,
    ) -> Option<usize> {
        // Clicks above the prompt are not in the buffer.
        if row < snapshot.prompt_start_row {
            return None;
        }

        // Clicks inside the menu area are not in the buffer.
        if snapshot.menu_active {
            if let Some(menu_start_row) = snapshot.menu_start_row {
                if row >= menu_start_row {
                    return None;
                }
            }
        }

        // Nor are clicks on the status line or below it. It starts past the
        // buffer or, with a menu open, on the rows that erased the text after
        // the cursor.
        if snapshot.status_start_row.is_some_and(|start| row >= start) {
            return None;
        }

        // Clicks inside the right prompt area are not in the buffer.
        if let Some(rp) = &snapshot.right_prompt {
            if row == rp.row && column >= rp.start_col && column < rp.end_col {
                return None;
            }
        }

        // Convert the absolute screen row to a row relative to the prompt start.
        let screen_width = snapshot.screen_width;
        let target_row = row.saturating_sub(snapshot.prompt_start_row);

        // Determine which relative row the buffer content begins on. When the
        // buffer hasn't scrolled, it starts on the last line of the prompt;
        // otherwise it starts at row 0 (the prompt itself has scrolled off).
        let buffer_start_row = if snapshot.large_buffer
            && snapshot.large_buffer_extra_rows_after_prompt.unwrap_or(0) > 0
        {
            0
        } else {
            snapshot.prompt_height.saturating_sub(1)
        };

        // Click landed in the prompt area before any buffer text.
        if target_row < buffer_start_row {
            return None;
        }

        // Compute the visible byte ranges of the before-cursor and after-cursor
        // buffer segments, accounting for lines scrolled off-screen in large
        // buffers and space reserved for menus.
        let (before_start, before_end) = if snapshot.large_buffer {
            skip_buffer_lines_range(
                &snapshot.before_cursor,
                snapshot.large_buffer_extra_rows_after_prompt.unwrap_or(0),
                snapshot.large_buffer_offset,
            )
        } else {
            (0, snapshot.before_cursor.len())
        };
        let before_visible = &snapshot.before_cursor[before_start..before_end];
        let full_before_visible = before_start == 0 && before_end == snapshot.before_cursor.len();

        let (after_start, after_end) = if snapshot.large_buffer {
            if snapshot.menu_active {
                let end = snapshot
                    .after_cursor
                    .find('\n')
                    .unwrap_or(snapshot.after_cursor.len());
                (0, end)
            } else {
                // The same walk `PromptLines::distance_from_prompt` uses, on
                // the snapshot's pieces: a division here would disagree with
                // the layout by a row on a trailing newline or an exactly
                // filled row, and clip `after_cursor` at the wrong place.
                let cursor_distance = wrap_position(
                    [
                        snapshot.prompt_str_left.as_str(),
                        snapshot.prompt_indicator.as_str(),
                        // As drawn, with control chars escaped.
                        &escape_as_drawn(&snapshot.before_cursor),
                    ],
                    screen_width,
                )
                .map_or(0, |end| resolve_wrap(end, screen_width).1);
                let remaining_lines = snapshot.screen_height.saturating_sub(cursor_distance);
                let offset = remaining_lines.saturating_sub(1) as usize;
                skip_buffer_lines_range(&snapshot.after_cursor, 0, Some(offset))
            }
        } else {
            (0, snapshot.after_cursor.len())
        };
        let after_visible = &snapshot.after_cursor[after_start..after_end];
        let full_after_visible = after_start == 0 && after_end == snapshot.after_cursor.len();
        let full_buffer_visible = full_before_visible && full_after_visible;

        // Walk through visible buffer content grapheme-by-grapheme, tracking
        // the screen position. When we hit the target (column, row) we return
        // the corresponding byte offset in the full buffer.
        let mut current_row = buffer_start_row;
        let mut current_col = if current_row == buffer_start_row {
            snapshot.first_buffer_col
        } else {
            0
        };

        let mut check_segment = |segment: &str, base_offset: usize| -> Option<usize> {
            for (index, grapheme) in segment.grapheme_indices(true) {
                // The buffer is drawn with its control chars escaped (`^[`,
                // `M-^[`), so walk what is shown, and a click on any column
                // of an escape maps back to the char it stands for.
                let shown = escape_as_drawn(grapheme);
                for shown in shown.graphemes(true) {
                    // Same rule as the layout walk, so the offset this maps
                    // back to is the grapheme the layout put under the click.
                    // A zero-width grapheme occupies no column and so is never
                    // the target; the base grapheme it combines with already
                    // matched.
                    let (at, width) =
                        advance_grapheme((current_row, current_col), shown, screen_width);
                    (current_row, current_col) = at;

                    if width > 0
                        && current_row == target_row
                        && column >= current_col
                        && column < current_col.saturating_add(width)
                    {
                        return Some(base_offset + index);
                    }

                    current_col = current_col.saturating_add(width);
                }
            }

            None
        };

        if let Some(offset) = check_segment(before_visible, before_start) {
            return Some(offset);
        }

        let after_base = snapshot.before_cursor.len().saturating_add(after_start);
        if let Some(offset) = check_segment(after_visible, after_base) {
            return Some(offset);
        }

        // Click is past all buffer content but still on the last buffer row;
        // treat it as a click at the very end of the buffer.
        if full_buffer_visible && target_row == current_row && column >= current_col {
            return Some(snapshot.before_cursor.len() + snapshot.after_cursor.len());
        }

        None
    }

    /// `printed_before` is what this paint put on screen ahead of the save
    /// below, which decides whether that save landed on the margin. It is only
    /// walked past the early return, so a paint with no right prompt pays
    /// nothing for it.
    fn print_right_prompt<'a>(
        &mut self,
        lines: &PromptLines,
        layout: &PromptLayout,
        printed_before: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        let Some(rp) = &layout.right_prompt else {
            return Ok(());
        };
        let (start_col, row) = (rp.start_col, rp.row);

        let margin_row = self.margin_cursor_row(printed_before);

        self.stdout
            .queue(SavePosition)?
            .queue(cursor::MoveTo(start_col, row))?;

        // Emit right prompt marker (OSC 133;P;k=r)
        if let Some(markers) = &self.semantic_markers {
            self.stdout
                .queue(Print(markers.prompt_start(PromptKind::Right)))?;
        }

        self.stdout
            .queue(DisableLineWrap)?
            .queue(Print(&lines.prompt_str_right))?
            .queue(EnableLineWrap)?;

        self.queue_cursor_placement(margin_row)
    }

    /// Put the cursor back where the paint left it: absolutely on the margin,
    /// where the save is ambiguous, and by restoring it everywhere else.
    fn queue_cursor_placement(&mut self, margin_row: Option<u16>) -> Result<()> {
        if self.term_is_dumb {
            // Leave the cursor where the last Print put it, including at a margin.
            return Ok(());
        }
        match margin_row {
            Some(row) => self.stdout.queue(MoveTo(0, row))?,
            None => self.stdout.queue(RestorePosition)?,
        };
        Ok(())
    }

    /// Move to `row` and erase everything below it.
    ///
    /// Clearing while the cursor is on the home cell (0,0) makes tmux's
    /// `scroll-on-clear` (default on) snapshot the whole screen into scrollback
    /// on every repaint, so the prompt/menu piles up in tmux history (#1062).
    /// At row 0 we therefore erase from column 1 to dodge tmux's `cx == 0`
    /// guard, then step back to column 0; the one skipped cell is overwritten by
    /// whatever is printed next. Every other row takes the plain path.
    fn clear_from_anchor(&mut self, row: u16) -> Result<()> {
        if row == 0 {
            self.stdout
                .queue(cursor::MoveTo(1, row))?
                .queue(Clear(ClearType::FromCursorDown))?
                .queue(cursor::MoveTo(0, row))?;
        } else {
            self.stdout
                .queue(cursor::MoveTo(0, row))?
                .queue(Clear(ClearType::FromCursorDown))?;
        }
        Ok(())
    }

    /// The width of every row of a paint that can be drawn over the previous
    /// one, top to bottom, or `None` for a paint that has to erase first.
    ///
    /// Drawing in place needs to know where each row's text ends, to erase
    /// what the previous paint left behind it. That is only certain for the
    /// plain case, which is also the one a user types in: prompt, buffer and
    /// hint, then the status line and footer, each line on a row of its own,
    /// all of it on the screen, measured by [`certain_line_width`]. A menu, a
    /// large buffer, a wrapping line or text some terminal may measure
    /// differently keeps the erase up front, where a wrong width costs
    /// nothing.
    fn in_place_rows(
        &self,
        lines: &PromptLines,
        menu: Option<&ReedlineMenu>,
        layout: &PromptLayout,
        anchor_row: u16,
    ) -> Option<Vec<u16>> {
        if self.large_buffer || self.term_is_dumb || menu.is_some() {
            return None;
        }
        // What `print_small_buffer` prints without a menu, in its order.
        let text = [
            &*lines.prompt_str_left,
            &*lines.prompt_indicator,
            lines.before_cursor,
            lines.after_cursor,
            lines.hint,
        ]
        .concat();
        let screen_width = self.screen_width();
        let row_widths = |text: &str| {
            text.split('\n')
                .map(|line| {
                    certain_line_width(line.strip_suffix('\r').unwrap_or(line), screen_width)
                })
                .collect::<Option<Vec<u16>>>()
        };
        let mut widths = row_widths(&text)?;
        let rows = u16::try_from(widths.len()).ok()?;
        let end_row = anchor_row.checked_add(rows)?;
        // The status rows follow the last text row directly, or the layout
        // left a row between them that nothing here measures.
        if let Some(status_row) = layout.status_start_row {
            if status_row != end_row {
                return None;
            }
            widths.extend(row_widths(&lines.status_block(layout.status_with_footer))?);
        }
        if let Some(right) = &layout.right_prompt {
            // Its bounds come from an estimate of its width. Nothing is
            // erased behind it, so it has to end on the margin for certain,
            // on one of the rows measured above. A line break in it fails
            // the width, and with it the rows no bounds record.
            let width = certain_line_width(&lines.prompt_str_right, u16::MAX)?;
            let ends_on_margin = right.end_col == screen_width
                && right.end_col.checked_sub(right.start_col) == Some(width);
            if !ends_on_margin || !(anchor_row..end_row).contains(&right.row) {
                return None;
            }
        }
        let last_row = anchor_row.checked_add(u16::try_from(widths.len()).ok()?)?;
        (last_row <= self.screen_height()).then_some(widths)
    }

    /// Erase what a paint drawn in place did not cover: behind the text of
    /// each of its rows, of the `widths` [`Painter::in_place_rows`] measured,
    /// and everything below the last one.
    ///
    /// After every print, and with the style reset, since an erase fills with
    /// the background in effect. Each row is addressed absolutely, with no
    /// save: the one slot already holds where the cursor belongs. The erase
    /// below never starts on the home cell, see [`Painter::clear_from_anchor`].
    fn erase_leftovers(
        &mut self,
        widths: &[u16],
        anchor_row: u16,
        layout: &PromptLayout,
    ) -> Result<()> {
        self.stdout.queue(SetAttribute(Attribute::Reset))?;
        let mut row = anchor_row;
        for &width in widths {
            match layout
                .right_prompt
                .as_ref()
                .filter(|right| right.row == row)
            {
                // Only up to the right prompt, which ends on the margin and
                // was drawn before the buffer: erase the gap, not the line.
                Some(right) => {
                    let gap = right.start_col.saturating_sub(width);
                    if gap > 0 {
                        self.stdout
                            .queue(cursor::MoveTo(width, row))?
                            .queue(Print(format!("\x1b[{gap}X")))?;
                    }
                }
                None => {
                    self.stdout
                        .queue(cursor::MoveTo(width, row))?
                        .queue(Clear(ClearType::UntilNewLine))?;
                }
            }
            row = row.saturating_add(1);
        }
        if row < self.screen_height() {
            self.stdout
                .queue(cursor::MoveTo(0, row))?
                .queue(Clear(ClearType::FromCursorDown))?;
        }
        Ok(())
    }

    fn print_menu(
        &mut self,
        menu: &dyn Menu,
        use_ansi_coloring: bool,
        layout: &PromptLayout,
    ) -> Result<()> {
        let starting_row = layout.menu_start_row.unwrap_or(0);
        let remaining_lines = self.screen_height().saturating_sub(starting_row);
        let menu_string = menu.menu_string(remaining_lines, use_ansi_coloring);
        // Plain menus uppercase and truncate kept SGR as if it were text, so
        // whatever is left of it goes here, once for every menu.
        let menu_string = if use_ansi_coloring {
            menu_string
        } else {
            plain_menu_text(&menu_string).into_owned()
        };
        self.clear_from_anchor(starting_row)?;
        self.stdout
            .queue(Print(menu_string.trim_end_matches('\n')))?;

        Ok(())
    }

    /// The absolute row the cursor must be moved to, when `printed` (what this
    /// paint emitted before the cursor, in order) ends at the right margin.
    ///
    /// `None` off the margin, where `RestorePosition` is unambiguous. Each print
    /// path answers for its own output rather than the caller reconstructing it:
    /// a large buffer prints line-skipped text, so the rows it occupies are not
    /// the rows the untrimmed buffer would.
    ///
    /// Also `None` past the bottom of the screen: text filling it exactly points
    /// the deferred wrap at a row the terminal has not scrolled into existence,
    /// and a move there gets clamped to the bottom row's first column, a whole
    /// row from the text. Restoring at least lands next to it.
    fn margin_cursor_row<'a>(&self, printed: impl IntoIterator<Item = &'a str>) -> Option<u16> {
        let rows = deferred_wrap_row(printed, self.screen_width())?;
        let row = self.prompt_start_row.last_known_row().saturating_add(rows);
        (row < self.screen_height()).then_some(row)
    }

    fn print_small_buffer(
        &mut self,
        prompt: &dyn Prompt,
        lines: &PromptLines,
        menu: Option<&ReedlineMenu>,
        use_ansi_coloring: bool,
        layout: &PromptLayout,
    ) -> Result<Option<u16>> {
        if let Some(marker) = self.primary_prompt_marker(false) {
            self.stdout.queue(Print(marker))?;
            self.prompt_marked = true;
        }

        // print our prompt with color
        if use_ansi_coloring {
            self.stdout
                .queue(Print(prompt.get_prompt_color().prefix()))?;
        }

        self.stdout.queue(Print(&lines.prompt_str_left))?;

        if use_ansi_coloring {
            self.stdout
                .queue(Print(prompt.get_indicator_color().prefix()))?;
        }

        self.stdout.queue(Print(&lines.prompt_indicator))?;

        if use_ansi_coloring {
            self.stdout
                .queue(Print(prompt.get_prompt_right_color().prefix()))?;
        }

        self.print_right_prompt(
            lines,
            layout,
            [&*lines.prompt_str_left, &lines.prompt_indicator],
        )?;

        // Emit command input start marker (OSC 133;B) after prompt (including right prompt)
        if let Some(markers) = &self.semantic_markers {
            self.stdout.queue(Print(markers.command_input_start()))?;
        }

        if use_ansi_coloring {
            self.stdout
                .queue(SetAttribute(Attribute::Reset))?
                .queue(ResetColor)?;
        }

        self.stdout.queue(Print(lines.before_cursor))?;
        if !self.term_is_dumb {
            self.stdout.queue(SavePosition)?;
        }
        self.stdout.queue(Print(lines.after_cursor))?;

        let cursor_row = self.margin_cursor_row([
            &*lines.prompt_str_left,
            &lines.prompt_indicator,
            lines.before_cursor,
        ]);

        if let Some(menu) = menu {
            self.print_status(lines, use_ansi_coloring, layout)?;
            self.print_menu(menu, use_ansi_coloring, layout)?;
        } else {
            self.stdout.queue(Print(lines.hint))?;
            self.print_status(lines, use_ansi_coloring, layout)?;
        }

        Ok(cursor_row)
    }

    /// Draw the status line, and the footer when it kept its rows, on the
    /// rows [`Painter::compute_layout`] gave them.
    ///
    /// With a menu open the rows are erased first: text after the cursor can
    /// reach them, the same rows the menu would otherwise draw over. Without
    /// one they are drawn over: a paint that is not in place erased from the
    /// anchor down already, and one that is erases what is left behind them
    /// in [`Painter::erase_leftovers`].
    fn print_status(
        &mut self,
        lines: &PromptLines,
        use_ansi_coloring: bool,
        layout: &PromptLayout,
    ) -> Result<()> {
        let Some(row) = layout.status_start_row else {
            return Ok(());
        };
        if layout.menu_start_row.is_some() {
            self.clear_from_anchor(row)?;
        } else {
            self.stdout.queue(cursor::MoveTo(0, row))?;
        }
        self.stdout
            .queue(Print(&lines.status_block(layout.status_with_footer)))?;
        if use_ansi_coloring {
            self.stdout
                .queue(SetAttribute(Attribute::Reset))?
                .queue(ResetColor)?;
        }
        Ok(())
    }

    /// Prints buffer text that [`buffer_lines_up_to_break`] cut, and returns
    /// to the start of the row when it was cut at a line break.
    ///
    /// The return is what the large buffer has always drawn: the buffer used
    /// to arrive with every break as `\r\n`, and a cut at the `\n` left the
    /// `\r` in front of it behind. After a buffer ending in a newline that is
    /// the right column for the cursor, though still on the row above its own.
    fn print_up_to_break(&mut self, (text, at_break): (&str, bool)) -> Result<()> {
        self.stdout.queue(Print(text))?;
        if at_break {
            self.stdout.queue(Print('\r'))?;
        }
        Ok(())
    }

    fn print_large_buffer(
        &mut self,
        prompt: &dyn Prompt,
        lines: &PromptLines,
        menu: Option<&ReedlineMenu>,
        use_ansi_coloring: bool,
        layout: &PromptLayout,
    ) -> Result<Option<u16>> {
        let screen_width = self.screen_width();
        let screen_height = self.screen_height();

        let extra_rows = layout.extra_rows;
        let extra_rows_after_prompt = layout.extra_rows_after_prompt;

        // Only while the start of the prompt is on screen.
        if extra_rows == 0 {
            if let Some(marker) = self.primary_prompt_marker(false) {
                self.stdout.queue(Print(marker))?;
                self.prompt_marked = true;
            }
        }

        // print our prompt with color
        if use_ansi_coloring {
            self.stdout
                .queue(Print(prompt.get_prompt_color().prefix()))?;
        }

        // In case the prompt is made out of multiple lines, the prompt is split by
        // lines and only the required ones are printed.
        //
        // Sliced rather than run through `skip_buffer_lines`, whose trailing-newline
        // trim would drop the newline that puts the indicator on the row below.
        let (prompt_start, prompt_end) =
            skip_buffer_lines_range(&lines.prompt_str_left, extra_rows, None);
        let prompt_skipped = &lines.prompt_str_left[prompt_start..prompt_end];
        self.stdout.queue(Print(prompt_skipped))?;

        if extra_rows == 0 {
            if use_ansi_coloring {
                self.stdout
                    .queue(Print(prompt.get_prompt_right_color().prefix()))?;
            }

            // Judged from the *skipped* prompt, which is what reached the screen.
            self.print_right_prompt(lines, layout, [prompt_skipped])?;
        }

        if use_ansi_coloring {
            self.stdout
                .queue(Print(prompt.get_indicator_color().prefix()))?;
        }
        let indicator_skipped =
            skip_buffer_lines(&lines.prompt_indicator, extra_rows_after_prompt, None);
        self.stdout.queue(Print(indicator_skipped))?;

        // Emit command input start marker (OSC 133;B) after prompt indicator
        if let Some(markers) = &self.semantic_markers {
            self.stdout.queue(Print(markers.command_input_start()))?;
        }

        if use_ansi_coloring {
            self.stdout.queue(ResetColor)?;
        }

        // Selecting the lines before the cursor that will be printed
        let before_cursor_cut = buffer_lines_up_to_break(
            lines.before_cursor,
            extra_rows_after_prompt,
            layout.large_buffer_offset,
        );
        let before_cursor_skipped = before_cursor_cut.0;
        self.print_up_to_break(before_cursor_cut)?;
        if !self.term_is_dumb {
            self.stdout.queue(SavePosition)?;
        }

        // Computed from the *skipped* text, which is what reached the screen.
        let cursor_row =
            self.margin_cursor_row([prompt_skipped, indicator_skipped, before_cursor_skipped]);

        if let Some(menu) = menu {
            // TODO: Also solve the difficult problem of displaying (parts of)
            // the content after the cursor with the completion menu
            // This only shows the rest of the line the cursor is on
            self.print_up_to_break(buffer_lines_up_to_break(lines.after_cursor, 0, Some(0)))?;
            self.print_menu(menu, use_ansi_coloring, layout)?;
        } else if screen_height == 0 {
            // Until the height is known, keep the first logical line as before.
            for text in [lines.after_cursor, lines.hint] {
                self.print_up_to_break(buffer_lines_up_to_break(text, 0, Some(0)))?;
            }
        } else {
            let (mut column, mut row) = wrap_position(
                [prompt_skipped, indicator_skipped, before_cursor_skipped],
                screen_width,
            )
            .unwrap_or_default();
            // The tail shares the remaining screen space, including soft wraps.
            for text in [lines.after_cursor, lines.hint] {
                let mut end = 0;
                while end < text.len() {
                    let rest = &text[end..];
                    if let Some(len) = sgr_len(rest) {
                        end += len;
                        continue;
                    }
                    let Some(grapheme) = rest.graphemes(true).next() else {
                        break;
                    };
                    let drawn = if grapheme == "\r\n" { "\n" } else { grapheme };
                    let ((next_row, next_column), width) =
                        advance_grapheme((row, column), drawn, screen_width);
                    if next_row >= screen_height {
                        break;
                    }
                    row = next_row;
                    column = next_column.saturating_add(width);
                    end += grapheme.len();
                }
                self.stdout.queue(Print(&text[..end]))?;
                if end < text.len() {
                    self.stdout.queue(SetAttribute(Attribute::Reset))?;
                    break;
                }
            }
        }

        Ok(cursor_row)
    }

    /// Take the terminal's size where it is no longer the width the painter
    /// holds, as [`Painter::handle_resize`] takes it, and say whether it
    /// was. For the start of a paint, which may come before the event of a
    /// resize is read, or between two of them.
    ///
    /// Only the width is compared: it is what the rows are laid out for,
    /// and the height the painter holds may be one it measured, above what
    /// the terminal reports.
    pub(crate) fn catch_up_with_terminal(&mut self) -> bool {
        match self.stdout.size() {
            Some((width, height)) if width != self.terminal_size.0 => {
                self.handle_resize(width, height);
                true
            }
            _ => false,
        }
    }

    /// Updates prompt origin and offset to handle a screen resize event.
    ///
    /// `width` and `height` are what the event reports, which is the size
    /// at its signal. While a window is dragged or animated the terminal is
    /// past that by the time the event is read, and the cursor row measured
    /// below is the row at the size it has now. A block laid out for the
    /// one and anchored by the other is drawn rows off: the cursor of that
    /// paint is then on the row of the stale layout, and the next resize
    /// takes it for the row of its own, which leaves the top of the block
    /// behind above the prompt. So the size is the terminal's own where it
    /// gives one. A resize that comes while the cursor answers is caught
    /// by the paint, see [`Painter::catch_up_with_terminal`].
    ///
    /// A prompt the frame painter drew from the cursor is not asked for:
    /// see `Painter::follow_reflow`.
    pub(crate) fn handle_resize(&mut self, width: u16, height: u16) {
        self.terminal_size = self.stdout.size().unwrap_or((width, height));
        // The terminal may have reflowed or cleared the marked row.
        self.remark_prompt();
        let term = var_os("TERM");
        self.term_is_dumb = term_is_dumb(term.as_deref());

        // A prompt drawn from the cursor needs no screen row. Where the
        // reflow left its first row, the frame on screen tells.
        if self.follow_reflow() {
            return;
        }
        self.invalidate_prompt_start_row();

        // `cursor::position()` is blocking and can time out, but a
        // resize happens infrequently enough that we accept the cost.
        // The terminal only reports the cursor, so that is what gets
        // recorded; the next `repaint_buffer` works out the prompt row.
        //
        // Known bug: on iterm2 and kitty, clearing the screen via CMD-K
        // doesn't reset the cursor position — possibly a `position()`
        // bug.
        //
        // Measured, so the row raises a `height` that under-reports: the next
        // paint takes this row as verified and never asks again, which leaves
        // this read as the only proof of the height until the next reported
        // size.
        //
        // A prompt that already left a query unanswered asks again here. A
        // terminal that went silent does not: a soft keyboard sliding in is a
        // resize too, so the wait would come back with every toggle. It gets
        // its probe when one is due.
        self.query_strikes.resized();
        if let Ok(Some((_, cursor_row))) = self.measure_cursor_position() {
            self.prompt_start_row = PromptStartRow::Resized { cursor_row };
        }
    }

    /// Writes `line` to the terminal followed by a line break and
    /// invalidates the cached prompt anchor since the line scrolls the
    /// terminal independently of the painter.
    pub(crate) fn paint_line(&mut self, line: &str) -> Result<()> {
        // Invalidate up front: a partial write below can still leave
        // bytes in the kernel/tty buffer and displace the cursor.
        self.invalidate_prompt_start_row();
        self.stdout.queue(Print(line))?;
        self.end_line()
    }

    /// Queue a hide and remember it, so [`Painter::show_cursor`] can undo it.
    fn hide_cursor(&mut self) -> Result<()> {
        self.stdout.queue(cursor::Hide)?;
        self.cursor_hidden = true;
        Ok(())
    }

    /// Queue the start of a synchronized update: the terminal keeps applying
    /// what follows but draws none of it until [`Painter::end_frame`], so an
    /// erase and the redraw after it show as one frame. A terminal that does
    /// not know the mode ignores it; `TERM=dumb` would print it, so skip it.
    fn begin_frame(&mut self) -> Result<()> {
        if !self.term_is_dumb {
            self.stdout.queue(BeginSynchronizedUpdate)?;
            self.frame_open = true;
        }
        Ok(())
    }

    /// Queue the end of the frame [`Painter::begin_frame`] opened, nothing
    /// when none is open. Queue it before the flush that sends the frame and
    /// before any cursor query: an end left in the buffer holds the screen
    /// until the terminal times out.
    fn end_frame(&mut self) -> Result<()> {
        if self.frame_open {
            // Cleared only once the end is queued: after a failed write the
            // next paint tries again, since a second end marker is harmless
            // and a missing one holds the screen.
            self.stdout.queue(EndSynchronizedUpdate)?;
            self.frame_open = false;
        }
        Ok(())
    }

    /// End a frame and send it, for a caller that has nothing to paint after
    /// [`Painter::print_external_message`] left one open.
    pub(crate) fn finish_frame(&mut self) -> Result<()> {
        self.end_frame()?;
        self.stdout.flush()
    }

    /// Show the cursor if the painter hid it, for the paths that end without
    /// a paint.
    ///
    /// [`Painter::anchor_prompt`] hides it and the next `repaint_buffer` shows
    /// it again. Anything that hands the terminal back in between (an exit
    /// right after a clear, a failed `read_line`, a drop) goes through here.
    /// Writes nothing when the cursor is already shown, so a host that hid it
    /// on purpose keeps it hidden.
    pub(crate) fn show_cursor(&mut self) -> Result<()> {
        if !self.cursor_hidden {
            return Ok(());
        }
        self.stdout.queue(cursor::Show)?;
        self.cursor_hidden = false;
        self.stdout.flush()
    }

    /// Goes to the beginning of the next line, and flushes
    pub(crate) fn end_line(&mut self) -> Result<()> {
        self.stdout.queue(Print("\n"))?;

        self.stdout.flush()
    }

    /// Clear the screen by printing enough whitespace to start the prompt or
    /// other output back at the first line of the terminal.
    pub(crate) fn clear_screen(&mut self) -> Result<()> {
        self.stdout
            .queue(Clear(ClearType::All))?
            .queue(MoveTo(0, 0))?
            .flush()?;
        self.initialize_prompt_position(None)
    }

    pub(crate) fn clear_scrollback(&mut self) -> Result<()> {
        self.stdout
            .queue(Clear(ClearType::All))?
            .queue(Clear(ClearType::Purge))?
            .queue(MoveTo(0, 0))?
            .flush()?;
        self.initialize_prompt_position(None)
    }

    /// Park the cursor below the entry on the way out of `read_line`.
    ///
    /// Nothing repaints after this, so whatever sits below the cursor is what
    /// the host prints over. A menu or a hint is not user input, so the erase is
    /// unconditional and only the after-cursor text goes back. Text before the
    /// cursor survives, leaving a rejected command on screen as the record of
    /// what was aborted (#1143).
    pub(crate) fn move_cursor_to_end(&mut self) -> Result<()> {
        self.stdout.queue(Clear(ClearType::FromCursorDown))?;
        // Drawn from the cursor, the right prompt's row is counted from
        // the prompt's first one, as the cursor's is: it is reached from
        // here, before the text after the cursor moves the cursor on.
        let floating = self.prompt_start_row.rows_below_start();
        if let (Some(below), Some((text, rp))) = (floating, &self.exit_right_prompt) {
            self.stdout.queue(SavePosition)?;
            if rp.row > below {
                self.stdout.queue(cursor::MoveDown(rp.row - below))?;
            } else if rp.row < below {
                self.stdout.queue(cursor::MoveUp(below - rp.row))?;
            }
            self.stdout
                .queue(cursor::MoveToColumn(rp.start_col))?
                .queue(DisableLineWrap)?
                .queue(Print(text))?
                .queue(EnableLineWrap)?
                .queue(SetAttribute(Attribute::Reset))?
                .queue(ResetColor)?
                .queue(RestorePosition)?;
            self.exit_right_prompt = None;
        }
        if let Some(after_cursor) = &self.after_cursor_lines {
            self.stdout.queue(Print(after_cursor))?;
        }
        if let Some((text, rp)) = &self.exit_right_prompt {
            self.stdout
                .queue(SavePosition)?
                .queue(cursor::MoveTo(rp.start_col, rp.row))?
                .queue(DisableLineWrap)?
                .queue(Print(text))?
                .queue(EnableLineWrap)?
                .queue(SetAttribute(Attribute::Reset))?
                .queue(ResetColor)?
                .queue(RestorePosition)?;
        }
        self.end_line()
    }

    /// Commits `messages` to the screen above the prompt block, one row per
    /// line, so they scroll into history like output printed at a quiet
    /// prompt.
    ///
    /// The block itself, prompt, buffer and anything under
    /// them, is erased from the anchor down and the messages take its place.
    /// `prompt_start_row` names the first free row below them, counted rather
    /// than asked for, and the caller repaints the block there.
    ///
    /// Nothing is flushed, and the synchronized frame opened here is left
    /// open: the caller's repaint closes it and sends the commit and the
    /// redrawn block as one frame. Ending it here, or asking the terminal for
    /// the cursor in between, splits them into two, and the screen shows the
    /// messages without a prompt under them for a frame. A cursor query
    /// cannot go inside the frame either: Alacritty and Rio hold back all
    /// input during one, so the answer only comes at their 150 ms timeout.
    /// Should the repaint never come, that same timeout ends the frame.
    ///
    /// That holds only from a verified anchor: a count is only as good as
    /// the row it starts from. A `Stale` one, as an idle callback leaves it,
    /// is reconciled first, the same way the repaint would. From any other
    /// (a resize is unresolved, the first query went unanswered) the commit
    /// ends its frame, flushes and asks instead, and pays the second frame.
    /// So does a commit that scrolls past the last row of a height not yet
    /// confirmed as the real one: past the reported bottom the count only
    /// holds if the report is right (#1206).
    ///
    /// Starting at the anchor rather than at the cursor is the point. The
    /// anchor is the one row the painter trusts, and every part of the block
    /// sits below it, so there is no height to guess and nothing to leave
    /// behind. The old path counted the block's rows from the buffer's bytes,
    /// disagreed with the painter whenever the left prompt wrapped a line,
    /// and left a copy of the prompt row on screen per batch.
    ///
    /// Each message is split at its newlines here, since every line needs
    /// its own row count, whatever the source handed over.
    pub(crate) fn print_external_message(&mut self, messages: Vec<String>) -> Result<()> {
        // The messages take the marked row; the prompt redraws below them.
        self.remark_prompt();
        self.right_prompt_above_cursor = None;
        // An idle callback leaves the anchor `Stale` on every poll. Check it
        // the way the repaint after this will, so the messages start where
        // that repaint draws the block, and before the frame opens.
        self.reconcile_stale_anchor();
        if let PromptStartRow::Floating(below) = self.prompt_start_row {
            return self.print_external_message_from_cursor(&messages, below);
        }
        let start = self.prompt_start_row.last_known_row();
        let start_verified = matches!(self.prompt_start_row, PromptStartRow::Verified(_));
        // Invalidate before the first queued byte: a `?` early-return below
        // must not leave bytes in the buffer with the cache still claiming
        // `Verified`.
        self.invalidate_prompt_start_row();

        // Hide first, so the cursor is not seen jumping to the anchor. The
        // repaint that follows shows it again; `hide_cursor` records the hide
        // so a path that ends without that repaint can still undo it.
        self.hide_cursor()?;

        self.begin_frame()?;
        let committed = (|| -> Result<()> {
            self.clear_from_anchor(start)?;

            // Count where the cursor lands. A line wider than the screen takes
            // more than one row; an empty one still takes its line break. Once the
            // cursor is on the last row a newline scrolls instead of moving,
            // hence the cap.
            let height = self.screen_height();
            let max_row = height.saturating_sub(1);
            let mut row = start;
            // Whether the count ran past the last row, so the terminal scrolled.
            // Landing exactly on it takes no scroll and holds at any real height.
            let mut scrolled = false;

            for line in messages.iter().flat_map(|message| message_lines(message)) {
                // max(1) on the width: a mid-resize terminal can report 0 (#842).
                let rows = estimate_required_lines(line, self.screen_width().max(1)).max(1);
                let rows = u16::try_from(rows).unwrap_or(u16::MAX);
                self.stdout.queue(Print(line))?.queue(Print("\n"))?;
                // Saturating: a height grown to fit a measured row can sit near
                // `u16::MAX` (#1236).
                let next = row.saturating_add(rows);
                scrolled |= next > max_row;
                row = next.min(max_row);
            }

            let bottom_trusted = !scrolled || self.bottom_confirmed_at == Some(height);
            if !start_verified || !bottom_trusted {
                // Counted from a row nobody checked, or capped at a bottom
                // nobody checked, so ask. Flushed first, so the answer is the
                // cursor after the messages, not before them.
                self.end_frame()?;
                self.stdout.flush()?;
                self.prompt_start_row = match self.measure_cursor_position() {
                    Ok(Some((_, actual))) => {
                        // A scroll that ends on the counted last row means it is
                        // the real one; later commits can trust the cap. Lower
                        // down, the measure has already grown the height.
                        if scrolled && actual == max_row {
                            self.bottom_confirmed_at = Some(height);
                        }
                        PromptStartRow::Verified(actual)
                    }
                    // No answer: the count is all there is. `Stale` keeps the
                    // next paint checking it, which is safe now that the bytes
                    // have gone out.
                    Ok(None) | Err(_) => PromptStartRow::Stale(row),
                };
                return Ok(());
            }

            // The count is the anchor, with no query to check it (see above for
            // why there can be none). It measures the text with the same widths
            // the painter uses for the prompt and buffer, escape sequences
            // stripped, so it is as good as every other row the painter draws.
            // A tab or a message's own cursor movement still fools it: the
            // terminal moves where the count sees zero width.
            //
            // `Verified`, not `Stale`: the lines above are only queued, so the
            // terminal's cursor has not moved yet. A `Stale` row would make the
            // next paint check it against that still-earlier cursor, read it as
            // the prompt having scrolled off the top, and re-anchor by printing a
            // whole screen of newlines, wiping the display (#1005).
            self.prompt_start_row = PromptStartRow::Verified(row);
            Ok(())
        })();
        if committed.is_err() {
            // A write failed with the frame open, and no repaint follows to
            // close it: end it here, or the screen stays held until the
            // terminal's timeout. The first error is the one to report.
            let _ = self.end_frame().and_then(|()| self.stdout.flush());
        }
        committed
    }

    /// [`Painter::print_external_message`] for a prompt drawn from the
    /// cursor, which is `below` rows under the prompt's first one.
    ///
    /// The block is erased from that row down and the messages printed in
    /// its place. The cursor ends on the first column of the row after
    /// them, wherever on the screen that is, and the prompt is drawn from
    /// there: no row is counted and none asked for, so the commit and the
    /// repaint are always one frame.
    ///
    /// The first row is cleared on its own and the rest from the second
    /// column, see [`write_frame`](crate::painting::frame::write_frame).
    fn print_external_message_from_cursor(
        &mut self,
        messages: &[String],
        below: u16,
    ) -> Result<()> {
        // Until the last byte is queued the cursor is not where the state
        // would say.
        self.prompt_start_row = PromptStartRow::FloatingStale(0);
        self.hide_cursor()?;
        self.begin_frame()?;
        let committed = (|| -> Result<()> {
            if below > 0 {
                self.stdout.queue(cursor::MoveUp(below))?;
            }
            self.stdout
                .queue(Print("\r"))?
                .queue(Clear(ClearType::UntilNewLine))?
                .queue(cursor::MoveToColumn(1))?
                .queue(Clear(ClearType::FromCursorDown))?
                .queue(Print("\r"))?;
            for line in messages.iter().flat_map(|message| message_lines(message)) {
                self.stdout.queue(Print(line))?.queue(Print("\n"))?;
            }
            self.prompt_start_row = PromptStartRow::Floating(0);
            Ok(())
        })();
        if committed.is_err() {
            let _ = self.end_frame().and_then(|()| self.stdout.flush());
        }
        committed
    }

    /// Queue scroll of `num` lines to `self.stdout`.
    ///
    /// On some platforms and terminals (e.g. windows terminal, alacritty on windows and linux)
    /// using special escape sequence '\[e<num>S' (provided by [`ScrollUp`]) does not put lines
    /// that go offscreen in scrollback history. This method prints newlines near the edge of screen
    /// (which always works) instead. See [here](https://github.com/nushell/nushell/issues/9166)
    /// for more info on subject.
    ///
    /// ## Note
    /// This method does not return cursor to the original position and leaves it at the first
    /// column of last line. **Be sure to use [`MoveTo`] afterwards if this is not the desired
    /// location**
    fn queue_universal_scroll(&mut self, num: u16) -> Result<()> {
        // If cursor is not near end of screen printing new will not scroll terminal.
        // Move it to the last line to ensure that every newline results in scroll
        self.stdout.queue(MoveTo(0, self.screen_height() - 1))?;
        for _ in 0..num {
            self.stdout.queue(Print("\n"))?;
        }
        Ok(())
    }

    /// Pin whether the terminal reflows, which is otherwise read from the
    /// environment of whoever runs the tests.
    #[cfg(test)]
    pub(crate) fn pin_reflow_for_test(&mut self, reflows: bool) {
        self.term_reflows = reflows;
    }

    #[cfg(test)]
    pub(crate) fn force_prompt_anchored_for_test(&mut self, row: u16) {
        self.prompt_start_row = PromptStartRow::Verified(row);
    }

    /// How many times the painter has asked the terminal where the cursor is.
    #[cfg(test)]
    pub(crate) fn cursor_queries_for_test(&self) -> usize {
        self.cursor_queries
    }

    /// Whether the cached anchor is still trusted, so a test can pin which events cost
    /// a re-verify and which keep #1090's query-free path.
    #[cfg(test)]
    pub(crate) fn prompt_anchor_is_verified_for_test(&self) -> bool {
        matches!(self.prompt_start_row, PromptStartRow::Verified(_))
    }

    #[cfg(test)]
    pub(crate) fn cursor_hidden_for_test(&self) -> bool {
        self.cursor_hidden
    }

    /// What the exit path will reprint after the cursor.
    #[cfg(test)]
    pub(crate) fn exit_after_cursor_for_test(&self) -> Option<&str> {
        self.after_cursor_lines.as_deref()
    }

    /// Bytes written so far. Panics unless the painter was built on a
    /// [`W::capture`] writer.
    #[cfg(test)]
    pub(crate) fn captured_for_test(&self) -> &[u8] {
        self.stdout.captured()
    }

    /// Bytes something other than the painter writes to a [`W::screen`]
    /// terminal, as host code running in the background can.
    #[cfg(test)]
    pub(crate) fn host_output_for_test(&mut self, bytes: &[u8]) {
        self.stdout.terminal_screen().feed(bytes);
    }

    /// The rows a [`W::screen`] terminal shows.
    #[cfg(test)]
    pub(crate) fn screen_rows_for_test(&mut self) -> Vec<String> {
        self.stdout.terminal_screen().rows()
    }

    /// Scrollback and the rows shown of a [`W::screen`] terminal, oldest
    /// first, trailing blank rows dropped.
    #[cfg(test)]
    pub(crate) fn screen_history_for_test(&mut self) -> Vec<String> {
        let screen = self.stdout.terminal_screen();
        let mut rows = screen.scrollback_rows();
        rows.extend(screen.rows());
        while rows.last().is_some_and(String::is_empty) {
            rows.pop();
        }
        rows
    }

    /// The rows a [`W::screen`] terminal shows with the style of their
    /// cells, see [`TestScreen::styled_rows`].
    #[cfg(test)]
    pub(crate) fn screen_styles_for_test(&mut self) -> Vec<String> {
        self.stdout.terminal_screen().styled_rows()
    }

    /// Where a [`W::screen`] terminal has its cursor, as `(column, row)`.
    #[cfg(test)]
    pub(crate) fn screen_cursor_for_test(&mut self) -> (u16, u16) {
        self.stdout.terminal_screen().cursor()
    }
}

mod frame;
pub(crate) use frame::FrameClick;
#[cfg(test)]
mod screen_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::menu::{MenuEvent, MenuSettings};
    use crate::{Color, Completer, Editor, PromptHistorySearch, PromptViMode, Suggestion};
    use crossterm::cursor::SetCursorStyle;
    use pretty_assertions::assert_eq;
    use rstest::rstest;
    use std::borrow::Cow;
    use std::sync::{Arc, Mutex};

    /// A prompt fragment for the layout tests: any two ASCII columns will do.
    /// It happens to read like [`crate::DEFAULT_PROMPT_INDICATOR`] but is
    /// independent of it, since these tests assert column arithmetic against a
    /// hard-coded 2 and changing a shipped glyph must not rewrite what they
    /// measure. Nothing here renders a [`crate::DefaultPrompt`].
    const TEST_PROMPT: &str = "> ";

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum MarkerCall {
        PromptPrimary,
        PromptRight,
        CommandInput,
    }

    struct RecordingMarkers {
        calls: Arc<Mutex<Vec<MarkerCall>>>,
    }

    impl SemanticPromptMarkers for RecordingMarkers {
        fn prompt_start(&self, kind: PromptKind) -> Cow<'_, str> {
            let mut calls = self.calls.lock().expect("marker lock poisoned");
            match kind {
                PromptKind::Primary => calls.push(MarkerCall::PromptPrimary),
                PromptKind::Right => calls.push(MarkerCall::PromptRight),
                PromptKind::Secondary => {}
            }
            Cow::Borrowed("")
        }

        fn command_input_start(&self) -> Cow<'_, str> {
            let mut calls = self.calls.lock().expect("marker lock poisoned");
            calls.push(MarkerCall::CommandInput);
            Cow::Borrowed("")
        }
    }

    struct TestPrompt;

    impl Prompt for TestPrompt {
        fn render_prompt_left(&self) -> Cow<'_, str> {
            TEST_PROMPT.into()
        }

        fn render_prompt_right(&self) -> Cow<'_, str> {
            "RP".into()
        }

        fn render_prompt_indicator(&self, _prompt_mode: PromptEditMode) -> Cow<'_, str> {
            "".into()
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

    #[test]
    fn term_dumb_skips_cursor_position_query() {
        let stdout = W::sink();
        let position =
            cursor_position_for_term(&stdout, true).expect("TERM=dumb detection should not fail");

        assert_eq!(position, None);
    }

    #[test]
    fn non_dumb_term_delegates_cursor_position_query() {
        let stdout = W::sink();

        assert!(cursor_position_for_term(&stdout, false).is_err());
    }

    #[test]
    fn test_skip_lines() {
        let string = "sentence1\nsentence2\nsentence3\n";

        assert_eq!(skip_buffer_lines(string, 1, None), "sentence2\nsentence3");
        assert_eq!(skip_buffer_lines(string, 2, None), "sentence3");
        assert_eq!(skip_buffer_lines(string, 3, None), "");
        assert_eq!(skip_buffer_lines(string, 4, None), "");
    }

    #[test]
    fn test_skip_lines_no_newline() {
        let string = "sentence1";

        assert_eq!(skip_buffer_lines(string, 0, None), "sentence1");
        assert_eq!(skip_buffer_lines(string, 1, None), "");
    }

    #[test]
    fn test_skip_lines_with_limit() {
        let string = "sentence1\nsentence2\nsentence3\nsentence4\nsentence5";

        assert_eq!(
            skip_buffer_lines(string, 1, Some(1)),
            "sentence2\nsentence3",
        );

        assert_eq!(
            skip_buffer_lines(string, 1, Some(2)),
            "sentence2\nsentence3\nsentence4",
        );

        assert_eq!(
            skip_buffer_lines(string, 2, Some(1)),
            "sentence3\nsentence4",
        );

        assert_eq!(
            skip_buffer_lines(string, 1, Some(10)),
            "sentence2\nsentence3\nsentence4\nsentence5",
        );

        assert_eq!(
            skip_buffer_lines(string, 0, Some(1)),
            "sentence1\nsentence2",
        );

        assert_eq!(skip_buffer_lines(string, 0, Some(0)), "sentence1",);
        assert_eq!(skip_buffer_lines(string, 1, Some(0)), "sentence2",);
    }

    #[test]
    fn test_select_new_prompt_with_no_state_no_output() {
        assert_eq!(
            select_prompt_row(None, (0, 12)),
            PromptRowSelector::MakeNewPrompt { new_row: 12 }
        );
    }

    #[test]
    fn test_select_new_prompt_with_no_state_but_output() {
        assert_eq!(
            select_prompt_row(None, (3, 12)),
            PromptRowSelector::MakeNewPrompt { new_row: 13 }
        );
    }

    #[test]
    fn test_select_existing_prompt() {
        let state = PainterSuspendedState {
            previous_prompt_rows_range: 11..=13,
            was_flush_at_bottom: false,
            cursor: None,
        };
        assert_eq!(
            select_prompt_row(Some(&state), (0, 12)),
            PromptRowSelector::UseExistingPrompt { start_row: 11 }
        );
        assert_eq!(
            select_prompt_row(Some(&state), (3, 12)),
            PromptRowSelector::UseExistingPrompt { start_row: 11 }
        );
    }

    // A host command that printed output leaves the cursor below the stored
    // range. That output must survive, so a fresh prompt starts under it.
    #[test]
    fn test_select_prompt_row_does_not_reuse_when_cursor_left_the_range() {
        let state = PainterSuspendedState {
            previous_prompt_rows_range: 11..=13,
            was_flush_at_bottom: false,
            cursor: Some((4, 12)),
        };
        assert_eq!(
            select_prompt_row(Some(&state), (0, 16)),
            PromptRowSelector::MakeNewPrompt { new_row: 16 }
        );
    }

    // Regression test for nushell/reedline#1130.
    //
    // A multi-line prompt flush against the bottom of the screen is suspended
    // for an fzf-style keybinding. The program scrolls the terminal and returns
    // with the cursor pinned on the bottom row, still inside the stored range.
    // Re-using the old anchor would redraw the prompt over the scrolled-up
    // output, so the ambiguous bottom case must make a fresh prompt instead.
    #[test]
    fn test_select_prompt_row_does_not_reuse_when_flush_at_bottom() {
        let state = PainterSuspendedState {
            previous_prompt_rows_range: 5..=7,
            was_flush_at_bottom: true,
            cursor: None,
        };
        assert_eq!(
            select_prompt_row(Some(&state), (0, 7)),
            PromptRowSelector::MakeNewPrompt { new_row: 7 }
        );
    }

    // Regression test for nushell/reedline#1196.
    //
    // A prompt flush against the bottom is suspended for a host command that
    // prints nothing (`commandline edit`) or for an alternate-screen editor.
    // The cursor comes back on the exact cell it left from, so the prompt must
    // be re-used rather than drawn again one row below.
    #[test]
    fn test_select_prompt_row_reuses_flush_prompt_when_cursor_is_unmoved() {
        let state = PainterSuspendedState {
            previous_prompt_rows_range: 5..=7,
            was_flush_at_bottom: true,
            cursor: Some((10, 7)),
        };
        assert_eq!(
            select_prompt_row(Some(&state), (10, 7)),
            PromptRowSelector::UseExistingPrompt { start_row: 5 }
        );
    }

    // The nushell/reedline#1130 case with the cursor recorded: the host program
    // scrolled and left the cursor on column 0 of the bottom row, which is not
    // the cell the painter was suspended on.
    #[test]
    fn test_select_prompt_row_does_not_reuse_flush_prompt_when_cursor_moved() {
        let state = PainterSuspendedState {
            previous_prompt_rows_range: 5..=7,
            was_flush_at_bottom: true,
            cursor: Some((10, 7)),
        };
        assert_eq!(
            select_prompt_row(Some(&state), (0, 7)),
            PromptRowSelector::MakeNewPrompt { new_row: 7 }
        );
    }

    // Above the bottom row the recorded cell is not consulted: the range check
    // alone decides, exactly as before.
    #[test]
    fn test_select_prompt_row_ignores_cursor_when_not_flush() {
        let state = PainterSuspendedState {
            previous_prompt_rows_range: 5..=7,
            was_flush_at_bottom: false,
            cursor: Some((10, 7)),
        };
        assert_eq!(
            select_prompt_row(Some(&state), (0, 6)),
            PromptRowSelector::UseExistingPrompt { start_row: 5 }
        );
    }

    // Without a terminal to answer the query there is no cursor to compare
    // against, and the state records that honestly.
    #[test]
    fn test_state_before_suspension_records_no_cursor_without_terminal() {
        let mut painter = Painter::new(W::sink());
        painter.handle_resize(80, 8);
        assert_eq!(painter.state_before_suspension().cursor, None);
    }

    // The flush-at-bottom fact is captured against the screen the prompt was
    // suspended on, since whatever runs in between may resize the terminal.
    #[rstest]
    #[case::well_above_bottom(2, 3, false)]
    #[case::reaches_last_row(5, 2, true)]
    // A prompt at the very bottom pushes `final_row` past the last visible row.
    #[case::overshoots_last_row(5, 3, true)]
    fn test_state_before_suspension_records_flush_at_bottom(
        #[case] start_row: u16,
        #[case] required_lines: u16,
        #[case] expected: bool,
    ) {
        let mut painter = Painter::new(W::sink());
        painter.handle_resize(80, 8); // rows 0..=7
        painter.prompt_start_row.mark_verified(start_row);
        painter.last_required_lines = required_lines;

        assert_eq!(
            painter.state_before_suspension().was_flush_at_bottom,
            expected
        );
    }

    // Test writers never answer the cursor-position query (see
    // `W::cursor_position`), which is exactly the terminal-didn't-reply case.
    // Anchoring must then degrade rather than fail the whole `read_line`,
    // and must guess the bottom row: the drift check only repairs a guess
    // that errs high, and the newline printed first has already moved the
    // cursor past any last-known row.
    //
    // The leading hide is #1231's: nothing in the anchor runs with the cursor
    // shown.
    #[test]
    fn test_anchor_prompt_without_answer_assumes_bottom_over_last_known_row() {
        let mut painter = Painter::new(W::capture());
        painter.term_is_dumb = false;
        painter.terminal_size = (20, 10);
        painter.prompt_start_row.mark_verified(4);

        painter.anchor_prompt(None).unwrap();

        assert_eq!(painter.prompt_start_row, PromptStartRow::Stale(9));
        assert_eq!(painter.stdout.captured(), b"\x1b[?25l\r\n");
    }

    /// A prompt near the bottom has little room below it, but the paint
    /// scrolls it up to fit a menu, so menus lay out for the scrolled space.
    #[test]
    fn remaining_lines_after_scroll_ignores_prompt_row() {
        let mut painter = Painter::new(W::sink());
        painter.terminal_size = (20, 10);
        painter.prompt_height = 1;
        painter.prompt_start_row.mark_verified(8);

        assert_eq!(painter.remaining_lines_real(), 1);
        assert_eq!(painter.remaining_lines_after_scroll(), 9);
    }

    #[test]
    fn test_anchor_prompt_without_answer_and_no_row_assumes_bottom() {
        let mut painter = Painter::new(W::capture());
        painter.term_is_dumb = false;
        painter.terminal_size = (20, 10);

        painter.anchor_prompt(None).unwrap();

        assert_eq!(painter.prompt_start_row, PromptStartRow::Stale(9));
        assert_eq!(painter.stdout.captured(), b"\x1b[?25l\r\n");
    }

    /// Regression test for nushell/reedline#1010: a terminal that never
    /// answers cost crossterm's 2s timeout on every prompt.
    #[test]
    fn a_silent_terminal_is_not_asked_for_every_prompt() {
        let mut painter = Painter::new(W::sink());
        painter.term_is_dumb = false;
        painter.terminal_size = (20, 10);

        for _ in 0..5 {
            painter.anchor_prompt(None).unwrap();
        }

        assert_eq!(
            painter.cursor_queries_for_test(),
            usize::from(UNANSWERED_QUERY_LIMIT)
        );
    }

    /// Going silent only drops the wait: the prompt falls back the same way
    /// as after a query that timed out.
    #[test]
    fn a_silent_terminal_anchors_like_a_timed_out_query() {
        let mut painter = Painter::new(W::capture());
        painter.term_is_dumb = false;
        painter.terminal_size = (20, 10);
        painter.query_strikes = silent();

        painter.anchor_prompt(None).unwrap();

        assert_eq!(painter.cursor_queries_for_test(), 0);
        assert_eq!(painter.prompt_start_row, PromptStartRow::Stale(9));
        assert_eq!(painter.stdout.captured(), b"\x1b[?25l\r\n");
    }

    #[test]
    fn one_late_answer_does_not_silence_the_terminal() {
        let mut painter = Painter::new(W::sink());
        painter.term_is_dumb = false;
        painter.terminal_size = (20, 10);

        painter.anchor_prompt(None).unwrap();
        painter.stdout = W::sink_with_cursor_at((0, 4));
        painter.anchor_prompt(None).unwrap();
        painter.stdout = W::sink();
        painter.anchor_prompt(None).unwrap();

        assert_eq!(painter.query_strikes.strikes, 1);
        assert_eq!(painter.cursor_queries_for_test(), 3);
    }

    /// The first paint's drift check follows the anchor query at once. Asking
    /// there again would wait out the same stall and spend the second strike,
    /// so one slow moment would silence the terminal for good.
    #[test]
    fn one_stalled_prompt_spends_one_strike() {
        let mut painter = Painter::new(W::sink());
        painter.term_is_dumb = false;
        painter.terminal_size = (20, 10);

        painter.anchor_prompt(None).unwrap();
        painter.reconcile_stale_anchor();

        assert_eq!(painter.cursor_queries_for_test(), 1);
        assert_eq!(painter.query_strikes.strikes, 1);
        assert!(!painter.query_strikes.is_silent());
        assert_eq!(painter.prompt_start_row, PromptStartRow::Verified(9));

        // The terminal is back for the next prompt, which asks again.
        painter.stdout = W::sink_with_cursor_at((0, 4));
        painter.anchor_prompt(None).unwrap();

        assert_eq!(painter.cursor_queries_for_test(), 2);
        assert_eq!(painter.query_strikes, QueryStrikes::default());
    }

    /// A resize during the stall asks again, and that query goes unanswered
    /// too. It is the same stall, so it must not spend the second strike.
    #[test]
    fn a_resize_during_a_stall_spends_no_second_strike() {
        let mut painter = Painter::new(W::sink());
        painter.term_is_dumb = false;
        painter.terminal_size = (20, 10);

        painter.anchor_prompt(None).unwrap();
        painter.handle_resize(20, 12);
        painter.handle_resize(20, 10);

        assert_eq!(painter.cursor_queries_for_test(), 3);
        assert_eq!(painter.query_strikes.strikes, 1);
        assert!(!painter.query_strikes.is_silent());
    }

    /// A query that fails at once cost no wait, so it is no reason to stop
    /// asking: only a timeout is.
    #[test]
    fn a_query_that_fails_at_once_is_no_strike() {
        let mut painter = Painter::new(W::fail_once_after(usize::MAX));
        painter.term_is_dumb = false;
        painter.terminal_size = (20, 10);

        for _ in 0..3 {
            painter.anchor_prompt(None).unwrap();
        }

        assert_eq!(painter.cursor_queries_for_test(), 3);
        assert_eq!(painter.query_strikes, QueryStrikes::default());
    }

    #[test]
    fn only_a_query_that_waited_counts_as_unanswered() {
        let timeout = || std::io::Error::other("no reply");

        let waited = mark_unanswered(timeout(), Duration::from_secs(2));
        assert_eq!(waited.kind(), ErrorKind::TimedOut);

        let failed_at_once = mark_unanswered(timeout(), Duration::from_millis(3));
        assert_eq!(failed_at_once.kind(), ErrorKind::Other);
    }

    /// The state after [`UNANSWERED_QUERY_LIMIT`] prompts without an answer.
    fn silent() -> QueryStrikes {
        let mut strikes = QueryStrikes::default();
        for _ in 0..UNANSWERED_QUERY_LIMIT {
            strikes.new_prompt();
            strikes.unanswered();
        }
        assert!(strikes.is_silent());
        strikes
    }

    /// A terminal that was only slow for two prompts must not lose its anchor
    /// for the rest of the session: it is asked again after a while.
    #[test]
    fn a_silent_terminal_is_probed_again_and_can_come_back() {
        let mut painter = Painter::new(W::sink());
        painter.term_is_dumb = false;
        painter.terminal_size = (20, 10);
        painter.query_strikes = silent();
        painter.stdout = W::sink_with_cursor_at((0, 4));

        for _ in 1..FIRST_PROBE_AFTER {
            painter.anchor_prompt(None).unwrap();
        }
        assert_eq!(painter.cursor_queries_for_test(), 0, "sat out");

        painter.anchor_prompt(None).unwrap();
        assert_eq!(painter.cursor_queries_for_test(), 1, "the probe");
        assert_eq!(painter.query_strikes, QueryStrikes::default());
        assert_eq!(painter.prompt_start_row, PromptStartRow::Verified(4));
    }

    /// One that never answers pays the wait ever more rarely.
    #[test]
    fn probes_of_a_silent_terminal_back_off() {
        let mut strikes = silent();
        let mut prompts_until_probe = || {
            let mut prompts = 0;
            loop {
                strikes.new_prompt();
                prompts += 1;
                if strikes.should_ask() {
                    strikes.unanswered();
                    return prompts;
                }
            }
        };

        assert_eq!(prompts_until_probe(), FIRST_PROBE_AFTER);
        assert_eq!(prompts_until_probe(), FIRST_PROBE_AFTER * 2);
        assert_eq!(prompts_until_probe(), FIRST_PROBE_AFTER * 4);
        for _ in 0..20 {
            assert!(prompts_until_probe() <= MAX_PROBE_AFTER);
        }
        assert_eq!(prompts_until_probe(), MAX_PROBE_AFTER);
    }

    /// Two prompts in a row without an answer are what it takes.
    #[test]
    fn two_stalled_prompts_silence_the_terminal() {
        let mut painter = Painter::new(W::sink());
        painter.term_is_dumb = false;
        painter.terminal_size = (20, 10);

        for _ in 0..2 {
            painter.anchor_prompt(None).unwrap();
            painter.reconcile_stale_anchor();
        }

        assert_eq!(painter.cursor_queries_for_test(), 2);
        assert!(painter.query_strikes.is_silent());
    }

    /// The frame painter asks nothing when it anchors a prompt, only later,
    /// after a pause. A query that went unanswered there must not keep every
    /// later prompt from asking, and prompts without an answer must add up
    /// to a silent terminal as they do for the streaming painter.
    #[test]
    fn a_prompt_drawn_from_the_cursor_gets_a_query_of_its_own() {
        let mut painter = Painter::new(W::sink());
        painter.term_is_dumb = false;
        painter.terminal_size = (20, 10);
        painter.set_paints_frames(true);

        painter.anchor_prompt(None).unwrap();
        assert!(painter.measure_cursor_position().is_err());
        assert!(
            !painter.query_strikes.should_ask(),
            "resting after the stall"
        );

        painter.anchor_prompt(None).unwrap();
        assert!(
            painter.query_strikes.should_ask(),
            "asked again next prompt"
        );
        assert!(painter.measure_cursor_position().is_err());

        assert_eq!(painter.cursor_queries_for_test(), 2);
        assert!(painter.query_strikes.is_silent());
    }

    /// A soft keyboard sliding in is a resize: on a terminal that never
    /// answers, each toggle must not wait out the timeout again.
    #[test]
    fn a_resize_does_not_ask_a_silent_terminal_every_time() {
        let mut painter = Painter::new(W::sink());
        painter.term_is_dumb = false;
        painter.terminal_size = (20, 10);
        painter.query_strikes = silent();

        painter.handle_resize(20, 12);
        painter.handle_resize(20, 10);

        assert_eq!(painter.cursor_queries_for_test(), 0);
    }

    /// Resizes count towards the next probe like prompts do, so a resize can
    /// be what brings a terminal back.
    #[test]
    fn a_resize_can_be_the_probe_that_brings_a_terminal_back() {
        let mut painter = Painter::new(W::sink_with_cursor_at((0, 4)));
        painter.term_is_dumb = false;
        painter.terminal_size = (20, 10);
        painter.query_strikes = silent();

        for _ in 0..FIRST_PROBE_AFTER {
            painter.handle_resize(20, 12);
        }

        assert_eq!(painter.cursor_queries_for_test(), 1);
        assert_eq!(painter.query_strikes, QueryStrikes::default());
        assert_eq!(
            painter.prompt_start_row,
            PromptStartRow::Resized { cursor_row: 4 }
        );
    }

    #[test]
    fn test_anchor_prompt_term_dumb_assumes_bottom_without_blank_line() {
        let mut painter = Painter::new(W::capture());
        painter.terminal_size = (20, 10);
        painter.term_is_dumb = true;

        painter.anchor_prompt(None).unwrap();

        assert_eq!(painter.prompt_start_row, PromptStartRow::Stale(9));
        assert_eq!(painter.stdout.captured(), b"\x1b[?25l");
    }

    /// Regression test for nushell/reedline#1231, seen across two lines.
    ///
    /// The exit path parks the cursor shown on the row the next prompt takes,
    /// so the next anchor is where it goes hidden again. The hide has to be
    /// the first byte after the exit newline, and the paint's closing Show
    /// the only show after it, so nothing between one line and the next runs
    /// with a bare cursor.
    #[test]
    fn next_anchor_hides_the_cursor_the_exit_path_left_shown() {
        let mut p = make_painter(20, 10, false);
        p.stdout = W::capture();
        let lines = make_lines(TEST_PROMPT, "", "", "pwd", "");
        let paint = |p: &mut Painter| {
            p.repaint_buffer(
                &TestPrompt,
                &lines,
                PromptEditMode::Default,
                None,
                false,
                &None,
            )
            .expect("repaint_buffer failed");
        };

        paint(&mut p);
        p.move_cursor_to_end().expect("move_cursor_to_end failed");
        let exit_end = p.stdout.captured().len();
        p.initialize_prompt_position_with_size((20, 10), None)
            .expect("anchor failed");
        p.prompt_start_row.mark_verified(0);
        paint(&mut p);

        let out = String::from_utf8_lossy(p.stdout.captured()).into_owned();
        let (exit, next) = out.split_at(exit_end);
        assert!(
            exit.ends_with("\x1b[?25h\x1b[J\r\n"),
            "exit path changed what it leaves the cursor as: {exit:?}"
        );
        assert!(
            next.starts_with("\x1b[?25l"),
            "anchor did not hide the cursor before anything else: {next:?}"
        );
        assert!(
            next.matches("\x1b[?25h").count() == 1 && next.ends_with("\x1b[?25h"),
            "cursor shown between the exit newline and the end of the next paint: {next:?}"
        );
    }

    /// The repaint after an external-message commit is what ends the commit's
    /// frame. A write that fails while it draws must not skip that end.
    #[test]
    fn failed_repaint_ends_a_frame_left_open_for_it() {
        let mut painter = make_painter(80, 10, false);
        painter.term_is_dumb = false;
        // Room for the commit and for the reset and the hide that open the
        // paint, so the write that fails is one of the draw's.
        painter.stdout = W::fail_once_after(60);
        painter.prompt_start_row.mark_verified(0);
        painter
            .print_external_message(vec!["one".into()])
            .expect("print_external_message failed");
        assert!(painter.frame_open);

        let lines = make_lines(">", " ", "", "prompt", "");
        assert!(painter
            .repaint_buffer(
                &TestPrompt,
                &lines,
                PromptEditMode::Default,
                None,
                false,
                &None,
            )
            .is_err());

        assert!(painter.stdout.has_failed());
        let output = painter.stdout.captured();
        assert!(output.ends_with(b"\x1b[?2026l"), "{output:?}");
        assert!(!painter.frame_open);
    }

    #[test]
    fn show_cursor_writes_only_after_a_hide_of_its_own() {
        let mut p = Painter::new(W::capture());
        p.term_is_dumb = false;

        p.show_cursor().unwrap();
        assert_eq!(p.stdout.captured(), b"");

        p.anchor_prompt(None).unwrap();
        let before_show = p.stdout.captured().len();
        p.show_cursor().unwrap();
        p.show_cursor().unwrap();
        assert_eq!(&p.stdout.captured()[before_show..], b"\x1b[?25h");
    }

    #[rstest]
    #[case::cursor_on_the_prompt_row(4, 1, 4)]
    #[case::cursor_two_rows_below(7, 3, 5)]
    #[case::prompt_taller_than_the_rows_above(1, 3, 0)]
    fn test_resolve_resize_moves_up_to_the_prompt_start(
        #[case] cursor_row: u16,
        #[case] lines_before_cursor: u16,
        #[case] prompt_row: u16,
    ) {
        let mut row = PromptStartRow::Resized { cursor_row };

        row.resolve_resize(lines_before_cursor);

        assert!(!matches!(row, PromptStartRow::Resized { .. }));
        assert_eq!(row.last_known_row(), prompt_row);
    }

    #[rstest]
    #[case::unverified(PromptStartRow::Unverified)]
    #[case::stale(PromptStartRow::Stale(4))]
    #[case::verified(PromptStartRow::Verified(4))]
    fn test_resolve_resize_leaves_a_prompt_row_alone(#[case] before: PromptStartRow) {
        let mut row = before;

        row.resolve_resize(3);

        assert_eq!(row, before);
    }

    // Output painted between a resize and the next paint (an external message)
    // invalidates the anchor. That must not forget the row is a cursor row.
    #[test]
    fn test_invalidate_keeps_a_resized_cursor_row() {
        let mut row = PromptStartRow::Resized { cursor_row: 7 };

        row.invalidate();

        assert_eq!(row, PromptStartRow::Resized { cursor_row: 7 });
    }

    #[test]
    fn test_repaint_after_resize_anchors_above_the_cursor() {
        let mut p = Painter::new(W::capture());
        p.terminal_size = (20, 10);
        p.term_is_dumb = false;
        p.prompt_start_row = PromptStartRow::Resized { cursor_row: 6 };
        // Two rows through the cursor, so the prompt starts one row up.
        let lines = make_lines("left", "> ", "", "one\ntwo", "");

        p.repaint_buffer(
            &TestPrompt,
            &lines,
            PromptEditMode::Default,
            None,
            false,
            &None,
        )
        .expect("repaint_buffer failed");

        assert_eq!(p.prompt_start_row, PromptStartRow::Verified(5));
    }

    // A measured row raises a `terminal::size()` that under-reports, and leaves
    // one that is already right alone. See nushell/reedline#1205.
    #[rstest]
    #[case::serial_console_assumed_24_rows(24, 40, 41)]
    #[case::stale_winsize(10, 35, 36)]
    #[case::accurate_size_is_untouched(50, 35, 50)]
    #[case::cursor_on_the_real_last_row(50, 49, 50)]
    // `handle_resize(0, 0)` has no fallback, so a height of 0 is reachable.
    #[case::height_never_initialized(0, 0, 1)]
    // Degenerate, but the saturation must not wrap back to 0.
    #[case::last_representable_row(24, u16::MAX, u16::MAX)]
    fn test_measured_cursor_row_raises_believed_screen_height(
        #[case] reported_height: u16,
        #[case] cursor_row: u16,
        #[case] expected_height: u16,
    ) {
        let mut painter = Painter::new(W::sink());
        painter.terminal_size = (80, reported_height);

        painter.grow_screen_height_to_fit_row(cursor_row);

        assert_eq!(painter.screen_height(), expected_height);
    }

    /// Paint `buffer` against a screen believed to be `believed_height` tall,
    /// from a stale anchor at `cursor_row`, the one path where a paint measures
    /// the cursor itself.
    ///
    /// Returns the anchor after each paint, the final believed height, and
    /// whether it took the large-buffer branch.
    fn repaint_from_stale_anchor(
        believed_height: u16,
        cursor_row: u16,
        buffer: &str,
        paints: usize,
    ) -> (Vec<u16>, u16, bool) {
        repaint_from_stale_anchor_at(believed_height, cursor_row, cursor_row, buffer, paints)
    }

    /// As [`repaint_from_stale_anchor`], but with the cached anchor row and the
    /// row the terminal reports set independently.
    fn repaint_from_stale_anchor_at(
        believed_height: u16,
        cursor_row: u16,
        anchor_row: u16,
        buffer: &str,
        paints: usize,
    ) -> (Vec<u16>, u16, bool) {
        let mut painter = Painter::new(W::sink_with_cursor_at((0, cursor_row)));
        painter.terminal_size = (80, believed_height);

        let anchors = (0..paints)
            .map(|_| {
                // Every paint re-enters through the reconcile.
                painter.prompt_start_row = PromptStartRow::Stale(anchor_row);
                let lines = make_lines(TEST_PROMPT, "", "", buffer, "");
                painter
                    .repaint_buffer(
                        &TestPrompt,
                        &lines,
                        PromptEditMode::Default,
                        None,
                        false,
                        &None,
                    )
                    .expect("repaint_buffer failed");
                painter.prompt_start_row.last_known_row()
            })
            .collect();

        (anchors, painter.screen_height(), painter.large_buffer)
    }

    // Regression test for nushell/reedline#1205. The winsize is shorter than the
    // attached window, so the cursor sits below the believed last row; the
    // anchor then fell outside the screen and each repaint walked it up one row.
    //
    // Goes through the real measuring path, so unwiring the fix fails this.
    #[test]
    fn test_prompt_does_not_climb_when_winsize_under_reports() {
        // The kernel says 10 rows; the window has 50. Each paint re-enters
        // through the reconcile, so a climb would show as a descending series.
        let (anchors, height, large_buffer) = repaint_from_stale_anchor(10, 35, "show", 4);

        assert_eq!(anchors, vec![35; 4], "prompt walked up the screen");
        assert_eq!(height, 36, "measured row 35 did not raise the height");
        assert!(!large_buffer);
    }

    // The same under-reporting winsize, arriving as a resize event. A resize
    // records the cursor row and the next paint takes it as verified, so that
    // paint never measures: the recorded row is the only proof of the height.
    #[test]
    fn test_prompt_does_not_climb_after_a_resize_that_under_reports() {
        let mut painter = Painter::new(W::sink_with_cursor_at((0, 35)));
        painter.handle_resize(80, 10);

        let anchors: Vec<u16> = (0..4)
            .map(|_| {
                let lines = make_lines(TEST_PROMPT, "", "", "show", "");
                painter
                    .repaint_buffer(
                        &TestPrompt,
                        &lines,
                        PromptEditMode::Default,
                        None,
                        false,
                        &None,
                    )
                    .expect("repaint_buffer failed");
                painter.prompt_start_row.last_known_row()
            })
            .collect();

        assert_eq!(anchors, vec![35; 4], "prompt walked up the screen");
        assert_eq!(painter.screen_height(), 36);
        assert!(!painter.large_buffer);
    }

    // An accurately reported screen is untouched: the cursor is already inside
    // it, so there is nothing to raise.
    #[test]
    fn test_accurate_winsize_paints_unchanged() {
        let (anchors, height, large_buffer) = repaint_from_stale_anchor(50, 35, "show", 4);

        assert_eq!(anchors, vec![35; 4]);
        assert_eq!(height, 50, "an accurate height must not be inflated");
        assert!(!large_buffer);
    }

    // The growth lands mid-paint, so the rest of that paint must see it. Reading
    // the height first leaves `large_buffer` judging a 13-row buffer against the
    // stale 10 rows, calling it taller than the screen and homing the anchor to 0.
    #[test]
    fn test_growth_is_visible_to_the_rest_of_the_same_paint() {
        let buffer = "line\n".repeat(12);
        let (anchors, height, large_buffer) = repaint_from_stale_anchor(10, 35, &buffer, 1);

        assert_eq!(height, 36);
        assert!(
            !large_buffer,
            "a 13-row buffer is not larger than the 36-row screen just measured"
        );
        // 36 - 35 = 1 row left below the anchor, 13 required, so 12 rows scroll.
        assert_eq!(anchors, vec![23]);
    }

    // Covers the `initialize_prompt_position` call site. Row 60000 exceeds any
    // real terminal, so the assertion holds whatever size is passed in.
    #[rstest]
    #[case::under_reported(80, 10)]
    // `(0, 0)` is substituted with 80x24 before the cursor is measured.
    #[case::unreported(0, 0)]
    fn test_initialize_prompt_position_grows_to_fit_the_cursor(
        #[case] reported_width: u16,
        #[case] reported_height: u16,
    ) {
        let mut painter = Painter::new(W::sink_with_cursor_at((0, 60000)));

        painter
            .initialize_prompt_position_with_size((reported_width, reported_height), None)
            .expect("initialize_prompt_position failed");

        assert_eq!(painter.screen_height(), 60001);
        assert_eq!(painter.prompt_start_row, PromptStartRow::Verified(60000));
    }

    /// The commit never asks the terminal where the cursor is: a query would
    /// split it from the repaint into two frames. A terminal that would
    /// answer row 40 is ignored, and the anchor is the counted row.
    #[test]
    fn external_messages_trust_the_count_over_the_cursor() {
        let mut painter = Painter::new(W::sink_with_cursor_at((0, 40)));
        painter.terminal_size = (80, 10);
        painter.prompt_start_row.mark_verified(2);

        painter
            .print_external_message(vec!["msg".to_string()])
            .expect("print_external_message failed");

        assert_eq!(painter.screen_height(), 10);
        assert_eq!(painter.prompt_start_row, PromptStartRow::Verified(3));
    }

    /// From an anchor nobody checked, such as an unresolved resize, the
    /// count would inherit its error, so the commit asks. The answer wins,
    /// and it can also raise a height the terminal under-reported.
    #[test]
    fn external_messages_from_an_unchecked_anchor_ask_for_the_row() {
        let mut painter = Painter::new(W::sink_with_cursor_at((0, 40)));
        painter.terminal_size = (80, 10);
        painter.term_is_dumb = false;
        painter.prompt_start_row = PromptStartRow::Resized { cursor_row: 2 };

        painter
            .print_external_message(vec!["msg".to_string()])
            .expect("print_external_message failed");

        assert_eq!(painter.screen_height(), 41);
        assert_eq!(painter.prompt_start_row, PromptStartRow::Verified(40));
    }

    /// The fallback closes its own frame, since the query after it has to
    /// get through, and with no answer keeps the count but leaves it `Stale`
    /// for the next paint to check. An unresolved resize is the anchor the
    /// reconcile up front cannot settle.
    #[test]
    fn external_messages_from_an_unresolved_anchor_close_their_frame() {
        let mut p = capturing_painter_anchored_at(5);
        p.prompt_start_row = PromptStartRow::Resized { cursor_row: 5 };
        p.print_external_message(vec!["one".into()])
            .expect("print_external_message failed");
        let out = String::from_utf8_lossy(p.stdout.captured()).into_owned();

        assert!(out.ends_with("\x1b[?2026l"), "{out:?}");
        assert_eq!(p.prompt_start_row, PromptStartRow::Stale(6));
    }

    /// A write that fails mid-commit leaves no repaint to close the frame, so
    /// the commit closes it itself rather than hold the screen.
    #[test]
    fn a_failed_external_message_commit_ends_its_frame() {
        let mut p = capturing_painter_anchored_at(5);
        // Room for the cursor hide and the frame's start, not the erase.
        p.stdout = W::fail_once_after(16);

        assert!(p.print_external_message(vec!["one".into()]).is_err());

        assert!(p.stdout.has_failed());
        let output = p.stdout.captured();
        assert!(output.windows(8).any(|bytes| bytes == b"\x1b[?2026h"));
        assert!(output.ends_with(b"\x1b[?2026l"), "{output:?}");
    }

    /// A painter anchored at `row` whose bytes a test can read back.
    fn capturing_painter_anchored_at(row: u16) -> Painter {
        let mut p = Painter::new(W::capture());
        p.terminal_size = (20, 10);
        p.term_is_dumb = false;
        p.prompt_start_row.mark_verified(row);
        p.prompt_height = 1;
        p
    }

    /// The commit opens a frame before its erase and leaves it open; the
    /// repaint after it closes it, so the two reach the screen as one frame
    /// with no end marker between them for the terminal to draw at.
    #[test]
    fn external_messages_and_the_repaint_share_one_frame() {
        let mut p = capturing_painter_anchored_at(5);
        p.print_external_message(vec!["one".into()])
            .expect("print_external_message failed");
        let commit = String::from_utf8_lossy(p.stdout.captured()).into_owned();

        let begin = commit.find("\x1b[?2026h").expect("no begin marker");
        let erase = commit.find("\x1b[J").expect("no erase");
        assert!(begin < erase, "frame opened after the erase: {commit:?}");
        assert!(
            !commit.contains("\x1b[?2026l"),
            "commit closed its frame: {commit:?}"
        );

        let lines = make_lines(TEST_PROMPT, "", "", "abc", "");
        p.repaint_buffer(
            &TestPrompt,
            &lines,
            PromptEditMode::Default,
            None,
            false,
            &None,
        )
        .expect("repaint_buffer failed");
        let out = String::from_utf8_lossy(p.stdout.captured()).into_owned();

        assert_eq!(out.matches("\x1b[?2026l").count(), 1, "{out:?}");
        assert!(out.ends_with("\x1b[?2026l"), "{out:?}");
    }

    #[test]
    fn term_dumb_external_messages_emit_no_synchronized_update() {
        let mut p = capturing_painter_anchored_at(5);
        p.term_is_dumb = true;
        p.print_external_message(vec!["one".into()])
            .expect("print_external_message failed");
        let out = String::from_utf8_lossy(p.stdout.captured()).into_owned();

        assert!(!out.contains("\x1b[?2026"), "{out:?}");
    }

    /// An empty message is still a row: the terminal spends one on its line
    /// break even though the text has no lines to count.
    #[test]
    fn an_empty_external_message_still_takes_a_row() {
        let mut p = capturing_painter_anchored_at(2);
        p.print_external_message(vec![String::new(), "after".into()])
            .expect("print_external_message failed");

        assert_eq!(p.prompt_start_row, PromptStartRow::Verified(4));
    }

    /// Once the cursor is on the last row a line break scrolls instead of
    /// moving, so the counted anchor stops there whatever the batch size.
    /// The bottom is confirmed here, so the cap is trusted without a query.
    #[test]
    fn external_messages_at_the_bottom_cap_the_anchor_at_the_last_row() {
        let mut p = capturing_painter_anchored_at(9);
        p.bottom_confirmed_at = Some(10);
        p.print_external_message(vec!["a".into(), "b".into(), "c".into()])
            .expect("print_external_message failed");

        assert_eq!(p.prompt_start_row, PromptStartRow::Verified(9));
        let out = String::from_utf8_lossy(p.stdout.captured()).into_owned();
        assert!(
            !out.contains("\x1b[?2026l"),
            "commit closed its frame: {out:?}"
        );
    }

    /// Regression test for nushell/reedline#1206, at the commit.
    ///
    /// A reported height of 10 on a taller window: the batch scrolls past the
    /// believed bottom, but the real cursor is further down. The cap would
    /// anchor the prompt over the messages, so the commit asks, takes the
    /// answer, and grows the height to fit it.
    #[test]
    fn external_messages_past_a_short_reported_bottom_grow_to_fit_the_cursor() {
        let mut p = Painter::new(W::sink_with_cursor_at((0, 40)));
        p.terminal_size = (80, 10);
        p.term_is_dumb = false;
        p.prompt_start_row.mark_verified(9);

        p.print_external_message(vec!["a".into(), "b".into()])
            .expect("print_external_message failed");

        assert_eq!(p.screen_height(), 41);
        assert_eq!(p.prompt_start_row, PromptStartRow::Verified(40));
        assert_eq!(p.bottom_confirmed_at, None);
    }

    /// The first scroll past the bottom asks once; an answer on the last row
    /// confirms the height, and the next batch trusts the cap. The writer is
    /// then swapped for one that would answer row 40, to show no one asks.
    #[test]
    fn external_messages_ask_once_per_height_whether_the_bottom_is_real() {
        let mut p = Painter::new(W::sink_with_cursor_at((0, 9)));
        p.terminal_size = (80, 10);
        p.term_is_dumb = false;
        p.prompt_start_row.mark_verified(9);

        p.print_external_message(vec!["a".into()])
            .expect("print_external_message failed");
        assert_eq!(p.prompt_start_row, PromptStartRow::Verified(9));
        assert_eq!(p.bottom_confirmed_at, Some(10));

        p.stdout = W::sink_with_cursor_at((0, 40));
        p.print_external_message(vec!["b".into()])
            .expect("print_external_message failed");
        assert_eq!(p.prompt_start_row, PromptStartRow::Verified(9));
        assert_eq!(p.screen_height(), 10);
    }

    // Output printed while the tty was yielded can leave the cursor well below
    // the cached anchor. The anchor stays put -- being below it is not evidence
    // of scrolling -- but the row measured is still proof of a taller screen,
    // so the height has to follow the measurement, not just the anchor.
    #[test]
    fn test_growth_follows_a_cursor_below_the_cached_anchor() {
        let (anchors, height, _) = repaint_from_stale_anchor_at(10, 35, 10, "show", 1);

        assert_eq!(anchors, vec![10], "cached anchor should be kept");
        assert_eq!(height, 36, "measured row 35 did not raise the height");
    }

    // The reconcile keeps the cached row when the cursor is only one row above
    // it, so the row measured is not always the row anchored. Growing to fit the
    // measured row alone leaves the anchor level with the believed bottom, where
    // `remaining_lines()` is 0 and the paint scrolls anyway.
    #[test]
    fn test_growth_fits_the_anchor_not_just_the_measured_row() {
        let (anchors, height, _) = repaint_from_stale_anchor_at(10, 34, 35, "show", 4);

        assert_eq!(anchors, vec![35; 4], "anchor was dragged up a row");
        assert_eq!(height, 36);
    }

    fn base_snapshot() -> RenderSnapshot {
        RenderSnapshot {
            screen_width: 20,
            screen_height: 10,
            prompt_start_row: 0,
            prompt_height: 1,
            large_buffer: false,
            prompt_str_left: TEST_PROMPT.to_string(),
            prompt_indicator: "".to_string(),
            before_cursor: "".to_string(),
            after_cursor: "".to_string(),
            first_buffer_col: 2,
            menu_active: false,
            menu_start_row: None,
            status_start_row: None,
            large_buffer_extra_rows_after_prompt: None,
            large_buffer_offset: None,
            right_prompt: None,
        }
    }

    #[test]
    fn test_screen_to_buffer_simple() {
        let mut snapshot = base_snapshot();
        snapshot.before_cursor = "hello world".to_string();

        let painter = Painter::new(W::sink());
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 2, 0), Some(0));
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 3, 0), Some(1));
    }

    #[test]
    fn test_clicks_past_eol_clamps() {
        let mut snapshot = base_snapshot();
        snapshot.before_cursor = "hi".to_string();

        let painter = Painter::new(W::sink());
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 10, 0), Some(2));
    }

    #[test]
    fn test_wrapped_line_mapping() {
        let mut snapshot = base_snapshot();
        snapshot.screen_width = 5;
        snapshot.before_cursor = "abcdef".to_string();

        let painter = Painter::new(W::sink());
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 1, 1), Some(4));
    }

    #[test]
    fn test_multiline_mapping() {
        let mut snapshot = base_snapshot();
        snapshot.before_cursor = "ab\ncd".to_string();

        let painter = Painter::new(W::sink());
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 1, 1), Some(4));
    }

    #[test]
    fn test_large_buffer_skips_lines() {
        let mut snapshot = base_snapshot();
        snapshot.large_buffer = true;
        snapshot.first_buffer_col = 0;
        snapshot.before_cursor = "line1\nline2\nline3".to_string();
        snapshot.large_buffer_extra_rows_after_prompt = Some(1);

        let painter = Painter::new(W::sink());
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 0, 0), Some(6));
    }

    /// The buffer shows a control char escaped, so a click is measured on
    /// what is shown and any column of the escape maps back to the char.
    #[rstest]
    // `> ab^[cd`: `^[` spans columns 4 and 5.
    #[case::esc("ab\x1bcd", &[(4, 2), (5, 2), (6, 3), (7, 4), (8, 5)])]
    // `> a^Mbc`: a lone `\r` no longer returns to the left edge.
    #[case::carriage_return("a\rbc", &[(3, 1), (4, 1), (5, 2), (6, 3)])]
    // `> M-^[x`: a C1 char is two bytes and four columns.
    #[case::c1("\u{9b}x", &[(2, 0), (5, 0), (6, 2)])]
    fn click_maps_through_shown_control_chars(
        #[case] buffer: &str,
        #[case] clicks: &[(u16, usize)],
    ) {
        let mut snapshot = base_snapshot();
        snapshot.before_cursor = buffer.to_string();

        let painter = Painter::new(W::sink());
        for &(column, offset) in clicks {
            assert_eq!(
                painter.screen_to_buffer_offset(&snapshot, column, 0),
                Some(offset),
                "column {column}"
            );
        }
    }

    /// The `\r` of a `\r\n` is the line break's own and draws nothing, so a
    /// CRLF buffer maps clicks like the LF one, one byte further on past the
    /// break. A phantom `^M` would wrap the line that exactly fits the row.
    #[rstest]
    #[case::short("a", "b")]
    #[case::fills_the_row(&"a".repeat(17), "bcd")]
    fn click_after_crlf_maps_like_lf(#[case] first: &str, #[case] second: &str) {
        let painter = Painter::new(W::sink());
        let offsets = |before_cursor: String| {
            let mut snapshot = base_snapshot();
            snapshot.before_cursor = before_cursor;
            (0..2)
                .flat_map(|row| (0..20).map(move |column| (column, row)))
                .map(|(column, row)| painter.screen_to_buffer_offset(&snapshot, column, row))
                .collect::<Vec<_>>()
        };

        let lf = offsets(format!("{first}\n{second}"));
        let crlf = offsets(format!("{first}\r\n{second}"));

        let break_at = first.len();
        let shifted: Vec<_> = lf
            .iter()
            .map(|offset| offset.map(|o| if o > break_at { o + 1 } else { o }))
            .collect();
        assert_eq!(crlf, shifted);
    }

    #[test]
    fn test_click_in_right_prompt_ignored() {
        let mut snapshot = base_snapshot();
        snapshot.before_cursor = "hello".to_string();
        snapshot.right_prompt = Some(RightPromptBounds {
            row: 0,
            start_col: 10,
            end_col: 12,
        });

        let painter = Painter::new(W::sink());
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 10, 0), None);
    }

    #[test]
    fn test_click_in_menu_ignored() {
        let mut snapshot = base_snapshot();
        snapshot.menu_active = true;
        snapshot.menu_start_row = Some(2);

        let painter = Painter::new(W::sink());
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 0, 2), None);
    }

    /// With a menu open the status line takes the row below the cursor, where
    /// the text after the cursor would continue. That text is erased, so a
    /// click there must not land in it.
    #[test]
    fn test_click_in_status_ignored() {
        let mut snapshot = base_snapshot();
        snapshot.before_cursor = "a".to_string();
        snapshot.after_cursor = "\nb".to_string();
        snapshot.menu_active = true;
        snapshot.status_start_row = Some(1);
        snapshot.menu_start_row = Some(2);

        let painter = Painter::new(W::sink());
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 0, 1), None);
        assert_eq!(painter.screen_to_buffer_offset(&snapshot, 2, 0), Some(0));
    }

    fn make_painter(width: u16, height: u16, large_buffer: bool) -> Painter {
        let mut p = Painter::new(W::sink());
        p.terminal_size = (width, height);
        p.term_is_dumb = false;
        p.prompt_start_row.mark_verified(0);
        p.prompt_height = 1;
        p.large_buffer = large_buffer;
        p
    }

    fn make_lines<'a>(
        left: &'a str,
        indicator: &'a str,
        right: &'a str,
        before: &'a str,
        after: &'a str,
    ) -> PromptLines<'a> {
        PromptLines {
            prompt_str_left: Cow::Borrowed(left),
            prompt_str_right: Cow::Borrowed(right),
            prompt_indicator: Cow::Borrowed(indicator),
            before_cursor: before,
            after_cursor: after,
            hint: "",
            right_prompt_on_last_line: false,
            exit_after_cursor: None,
            status: Cow::Borrowed(""),
            footer: Cow::Borrowed(""),
            continuation: Cow::Borrowed(""),
            bare_buffer: None,
        }
    }

    /// Paint once into a capture buffer, returning the bytes emitted, the rows
    /// the paint reserved, and whether it took the large-buffer path.
    ///
    /// `anchor_row` is marked verified so the painter takes the no-drift path
    /// and never queries the real terminal. `large_buffer` comes back so a case
    /// can assert it exercised the path it meant to, since it turns on at
    /// `required_lines >= screen_height` rather than at anything stated here.
    fn capture_repaint(lines: &PromptLines, anchor_row: u16) -> (String, u16, bool) {
        let mut p = Painter::new(W::capture());
        p.terminal_size = (20, 10);
        p.term_is_dumb = false;
        p.prompt_start_row.mark_verified(anchor_row);
        p.prompt_height = 1;
        p.repaint_buffer(
            &TestPrompt,
            lines,
            PromptEditMode::Default,
            None,
            false,
            &None,
        )
        .expect("repaint_buffer failed");
        (
            String::from_utf8_lossy(p.stdout.captured()).into_owned(),
            p.last_required_lines,
            p.large_buffer,
        )
    }

    /// Vi visual has a cursor shape of its own. A config that leaves it unset
    /// keeps the normal-mode shape, which is what visual drew before the slot
    /// existed, so a host that only names `vi_normal` sees no change.
    #[rstest]
    #[case::its_own_shape(Some(SetCursorStyle::SteadyUnderScore), "\x1b[4 q")]
    #[case::unset_follows_vi_normal(None, "\x1b[2 q")]
    fn test_vi_visual_draws_its_own_cursor_shape(
        #[case] vi_visual: Option<SetCursorStyle>,
        #[case] expected: &str,
    ) {
        let mut p = make_painter(20, 10, false);
        p.stdout = W::capture();
        let shapes = Some(CursorConfig {
            vi_normal: Some(SetCursorStyle::SteadyBlock),
            vi_visual,
            ..CursorConfig::default()
        });

        p.repaint_buffer(
            &TestPrompt,
            &make_lines(TEST_PROMPT, "", "", "abc", ""),
            PromptEditMode::Vi(PromptViMode::Visual),
            None,
            false,
            &shapes,
        )
        .expect("repaint_buffer failed");

        let out = String::from_utf8_lossy(p.stdout.captured()).into_owned();
        assert!(out.contains(expected), "cursor shape missing: {out:?}");
    }

    // #1145 made the exit erase unconditional, and `ClearType::FromCursorDown`
    // takes the cursor's own row to the right with it, which is where the right
    // prompt sits. A host that keeps a right prompt on the submitted line
    // (nushell's `TRANSIENT_PROMPT_COMMAND_RIGHT = null`) lost it from the
    // scrollback. See nushell/nushell#19001.
    #[test]
    fn test_the_exit_erase_keeps_the_right_prompt() {
        let mut painter = Painter::new(W::capture());
        painter.terminal_size = (20, 10);
        painter.term_is_dumb = false;
        painter.prompt_start_row.mark_verified(0);
        painter.prompt_height = 1;

        let lines = make_lines("> ", "", "RP", "hi", "");
        painter
            .repaint_buffer(
                &TestPrompt,
                &lines,
                PromptEditMode::Default,
                None,
                true,
                &None,
            )
            .expect("repaint_buffer failed");

        // Only the exit's own output is under test.
        painter.stdout = W::capture();
        painter.move_cursor_to_end().unwrap();

        let out = String::from_utf8_lossy(painter.stdout.captured()).into_owned();
        assert!(
            out.contains("RP"),
            "the exit erase dropped the right prompt: {out:?}"
        );
        let expected = TestPrompt.get_prompt_right_color().prefix().to_string();
        assert!(
            out.contains(&expected),
            "right prompt lost its color: {out:?}"
        );
    }

    // The stored right prompt is what the exit reprints, so a paint that stops
    // rendering one has to clear it. Otherwise the exit paints a right prompt
    // that is no longer on screen.
    #[test]
    fn test_a_paint_without_a_right_prompt_clears_the_stored_one() {
        let mut painter = Painter::new(W::capture());
        painter.terminal_size = (20, 10);
        painter.term_is_dumb = false;
        painter.prompt_start_row.mark_verified(0);
        painter.prompt_height = 1;

        let with_right = make_lines("> ", "", "RP", "hi", "");
        painter
            .repaint_buffer(
                &TestPrompt,
                &with_right,
                PromptEditMode::Default,
                None,
                false,
                &None,
            )
            .expect("repaint_buffer failed");
        assert!(painter.exit_right_prompt.is_some());

        let without_right = make_lines("> ", "", "", "hi", "");
        painter
            .repaint_buffer(
                &TestPrompt,
                &without_right,
                PromptEditMode::Default,
                None,
                false,
                &None,
            )
            .expect("repaint_buffer failed");
        assert!(painter.exit_right_prompt.is_none());
    }

    /// A paint on its own sends no synchronized-update marker, on the small-
    /// and the large-buffer path alike: a multiplexer redraws the whole pane
    /// at each end marker, which flickered on every keystroke (#1302).
    #[rstest]
    #[case::small_buffer("abc", false)]
    #[case::large_buffer("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\nl11", true)]
    fn a_plain_paint_sends_no_frame_marker(#[case] before: &str, #[case] expect_large: bool) {
        let lines = make_lines("> ", "", "", before, "");
        let (out, _, large) = capture_repaint(&lines, 0);

        assert_eq!(large, expect_large);
        assert!(!out.contains("\x1b[?2026"), "{out:?}");
    }

    /// `TERM=dumb` would print the markers as text.
    #[test]
    fn term_dumb_paint_emits_no_synchronized_update() {
        let mut painter = Painter::new(W::capture());
        painter.terminal_size = (20, 10);
        painter.term_is_dumb = true;
        painter.prompt_start_row.mark_verified(0);
        painter.prompt_height = 1;

        let lines = make_lines(TEST_PROMPT, "", "", "abc", "");
        painter
            .repaint_buffer(
                &TestPrompt,
                &lines,
                PromptEditMode::Default,
                None,
                false,
                &None,
            )
            .unwrap();

        let out = String::from_utf8_lossy(painter.stdout.captured());
        assert!(!out.contains("\x1b[?2026"), "{out:?}");
    }

    /// What a terminal ends up in after a byte stream.
    #[derive(Debug)]
    struct Replayed {
        /// Row, column, and whether a wrap is deferred. Compared as a unit,
        /// since a cursor that agrees on two of the three is still ambiguous.
        cursor: (u16, u16, bool),
        /// The highest row a glyph reached, to check against the rows reserved.
        max_written: u16,
        /// Rows right-trimmed and concatenated with no separator, so a case can
        /// state the text it expects without also stating where it wrapped.
        screen: String,
    }

    /// Replay `bytes` into a character grid.
    ///
    /// `save_carries_pending` picks which way DECSC/DECRC treat a deferred wrap,
    /// so the same stream can be read as either kind of terminal would.
    fn replay(bytes: &str, width: u16, save_carries_pending: bool) -> Replayed {
        fn put(r: u16, c: u16, ch: char, width: u16, g: &mut Vec<Vec<char>>) {
            while g.len() <= r as usize {
                g.push(vec![' '; width as usize]);
            }
            g[r as usize][c as usize] = ch;
        }

        let (mut row, mut col, mut pending) = (0u16, 0u16, false);
        let (mut srow, mut scol, mut spend) = (0u16, 0u16, false);
        let mut max_written = 0u16;
        let mut grid: Vec<Vec<char>> = vec![];
        let b: Vec<char> = bytes.chars().collect();
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                '\x1b' if i + 1 < b.len() && b[i + 1] == '7' => {
                    (srow, scol, spend) = (row, col, pending && save_carries_pending);
                    i += 2;
                }
                '\x1b' if i + 1 < b.len() && b[i + 1] == '8' => {
                    (row, col, pending) = (srow, scol, spend);
                    i += 2;
                }
                '\x1b' if i + 1 < b.len() && b[i + 1] == '[' => {
                    let mut j = i + 2;
                    while j < b.len() && !('\x40'..='\x7e').contains(&b[j]) {
                        j += 1;
                    }
                    let params: String = b[i + 2..j.min(b.len())].iter().collect();
                    if j < b.len() && b[j] == 'H' {
                        let mut it = params.split(';');
                        row = it
                            .next()
                            .unwrap_or("1")
                            .parse::<u16>()
                            .unwrap_or(1)
                            .saturating_sub(1);
                        col = it
                            .next()
                            .unwrap_or("1")
                            .parse::<u16>()
                            .unwrap_or(1)
                            .saturating_sub(1);
                        pending = false;
                    } else if j < b.len() && b[j] == 'G' {
                        col = params.parse::<u16>().unwrap_or(1).saturating_sub(1);
                        pending = false;
                    } else if j < b.len() && b[j] == 'J' && matches!(params.as_str(), "" | "0") {
                        // Erase-below (`ED(0)`): rest of this row, then every row
                        // under it. Cells only, so cursor and `max_written` stay
                        // put; `screen` is the one field an erase can move.
                        if let Some(line) = grid.get_mut(row as usize) {
                            for cell in line.iter_mut().skip(col as usize) {
                                *cell = ' ';
                            }
                        }
                        grid.truncate(row as usize + 1);
                    }
                    i = j + 1;
                }
                '\n' => {
                    row += 1;
                    col = 0;
                    pending = false;
                    i += 1;
                }
                '\r' => {
                    col = 0;
                    pending = false;
                    i += 1;
                }
                ch => {
                    if pending {
                        row += 1;
                        col = 0;
                        pending = false;
                    }
                    put(row, col, ch, width, &mut grid);
                    max_written = max_written.max(row);
                    if col + 1 >= width {
                        pending = true;
                    } else {
                        col += 1;
                    }
                    i += 1;
                }
            }
        }
        let screen = grid
            .iter()
            .map(|r| r.iter().collect::<String>().trim_end().to_string())
            .collect();
        Replayed {
            cursor: (row, col, pending),
            max_written,
            screen,
        }
    }

    #[test]
    fn term_dumb_small_buffer_emits_no_save_or_restore_position() {
        let mut painter = Painter::new(W::capture());
        painter.terminal_size = (20, 10);
        painter.term_is_dumb = true;
        painter.prompt_start_row.mark_verified(0);
        painter.prompt_height = 1;

        let lines = make_lines(TEST_PROMPT, "", "", "abc", "xyz");
        painter
            .repaint_buffer(
                &TestPrompt,
                &lines,
                PromptEditMode::Default,
                None,
                false,
                &None,
            )
            .unwrap();

        let out = String::from_utf8_lossy(painter.stdout.captured());
        assert!(!out.contains("\x1b7"), "emitted ESC 7: {out:?}");
        assert!(!out.contains("\x1b8"), "emitted ESC 8: {out:?}");
    }

    #[test]
    fn term_dumb_large_buffer_emits_no_save_or_restore_position() {
        let mut painter = Painter::new(W::capture());
        painter.terminal_size = (20, 10);
        painter.term_is_dumb = true;
        painter.prompt_start_row.mark_verified(0);
        painter.prompt_height = 1;

        let after = "y".repeat(220);
        let lines = make_lines(TEST_PROMPT, "", "", "abc", &after);
        painter
            .repaint_buffer(
                &TestPrompt,
                &lines,
                PromptEditMode::Default,
                None,
                false,
                &None,
            )
            .unwrap();

        assert!(
            painter.large_buffer,
            "setup must exercise large-buffer paint"
        );
        let out = String::from_utf8_lossy(painter.stdout.captured());
        assert!(!out.contains("\x1b7"), "emitted ESC 7: {out:?}");
        assert!(!out.contains("\x1b8"), "emitted ESC 8: {out:?}");
    }

    /// The three assertions below must hold *together*: two earlier fixes for
    /// this bug each satisfied some and broke another, so any one of them alone
    /// passes a broken painter.
    ///
    /// `TEST_PROMPT` is 2 columns of a 20-column terminal, so `n == 18` and `n == 38`
    /// land the cursor exactly on a margin.
    #[rstest]
    #[case(17, "")]
    #[case(18, "")]
    #[case(19, "")]
    #[case(37, "")]
    #[case(38, "")]
    #[case(17, "XYZ")]
    #[case(18, "XYZ")]
    #[case(19, "XYZ")]
    #[case(38, "XYZ")]
    fn a_paint_pins_the_cursor_without_disturbing_the_screen(
        #[case] n: usize,
        #[case] after: &str,
    ) {
        let before = "a".repeat(n);
        let lines = make_lines(TEST_PROMPT, "", "", &before, after);
        let (out, reserved, _) = capture_repaint(&lines, 0);

        let (first, second) = (replay(&out, 20, true), replay(&out, 20, false));

        assert_eq!(
            first.cursor, second.cursor,
            "n={n} after={after:?}: cursor depends on how DECSC treats the \
             pending-wrap flag; emitted {out:?}"
        );
        let written = first.max_written.max(second.max_written);
        assert!(
            written < reserved,
            "n={n} after={after:?}: wrote to row {written} with only {reserved} \
             row(s) reserved; the next erase-below would leave it on screen"
        );
        let expected = format!("> {before}{after}");
        assert_eq!(
            first.screen, expected,
            "n={n} after={after:?}: screen was corrupted"
        );
        assert_eq!(
            second.screen, expected,
            "n={n} after={after:?}: screen was corrupted"
        );
    }

    /// The large-buffer path prints line-skipped text, so the margin has to be
    /// judged from what was emitted rather than from the whole buffer.
    ///
    /// The bulk sits *after* the cursor deliberately: on this 20x10 terminal the
    /// ~200 columns that turn `large_buffer` on would, placed before the cursor,
    /// also fill the screen and put the margin out of reach (see
    /// [`a_paint_that_fills_the_screen_does_not_move_off_it`]). `n == 37` is the
    /// off-margin control.
    #[rstest]
    #[case(38)]
    #[case(58)]
    #[case(78)]
    #[case(37)]
    fn a_large_buffer_paint_pins_the_cursor_too(#[case] n: usize) {
        let before = "a".repeat(n);
        let after = "y".repeat(220);
        let lines = make_lines(TEST_PROMPT, "", "", &before, &after);
        let (out, _reserved, large) = capture_repaint(&lines, 0);
        assert!(large, "n={n}: meant to exercise the large-buffer path");

        let (first, second) = (replay(&out, 20, true), replay(&out, 20, false));
        assert_eq!(
            first.cursor, second.cursor,
            "n={n}: cursor depends on how DECSC treats the pending-wrap flag; \
             emitted {out:?}"
        );
    }

    #[test]
    fn a_wrapped_hint_keeps_the_prompt_visible() {
        let hint = "long ".repeat(80);
        let mut lines = make_lines("prompt", "> ", "", "{", "");
        lines.hint = &hint;
        let (out, _, large) = capture_repaint(&lines, 0);
        assert!(large);

        let mut screen = TestScreen::new(20, 10);
        screen.feed(out.as_bytes());
        assert!(screen.row(0).starts_with("prompt> {"));
        assert_eq!(screen.cursor(), (9, 0));
        assert_eq!(screen.scrolled(), 0);
    }

    /// Regression: `skip_buffer_lines` trimmed the prompt's trailing newline, so
    /// a two-line prompt collapsed onto one row and the input painted over it.
    ///
    /// Content after the cursor stands in for the tall completion menu that
    /// reaches this in practice: both turn `large_buffer` on without adding rows
    /// before the cursor, so `extra_rows` stays 0 and the whole prompt is still
    /// meant to be drawn.
    #[test]
    fn a_large_buffer_keeps_the_prompts_trailing_newline() {
        let after = "y".repeat(200);
        let lines = make_lines("ab\n", TEST_PROMPT, "", "Z", &after);
        let (out, _reserved, large) = capture_repaint(&lines, 0);
        assert!(large, "meant to exercise the large-buffer path");

        let mut screen = TestScreen::new(20, 10);
        screen.feed(out.as_bytes());
        assert_eq!(screen.row(0), "ab", "emitted {out:?}");
        assert!(
            screen.row(1).starts_with("> Zy"),
            "indicator and input left the row below the prompt; emitted {out:?}"
        );
        assert_eq!(screen.cursor(), (3, 1));
    }

    /// The right prompt saves and restores around its own `MoveTo`, and that
    /// save is a second place a deferred wrap can be recorded ambiguously.
    ///
    /// Reaching it needs a *multi-line* left prompt. Placement is judged by
    /// `estimate_right_prompt_line_width`, which for a one-row prompt adds the
    /// indicator and input width and so overflows the margin case out of
    /// existence; past one row it counts only the first line. A short first line
    /// therefore leaves room for the right prompt while the last line still
    /// fills the width, which is exactly when the save happens on the margin.
    #[test]
    fn a_right_prompt_paint_pins_the_cursor_too() {
        // 20 columns: a 2-column first line, a second that fills the width.
        let left = format!("ab\n{}", "x".repeat(20));
        let lines = make_lines(&left, "", "R", "Z", "");
        let (out, reserved, large) = capture_repaint(&lines, 0);
        assert!(!large, "meant to exercise the small-buffer path");

        let (first, second) = (replay(&out, 20, true), replay(&out, 20, false));

        assert_eq!(
            first.cursor, second.cursor,
            "cursor depends on how DECSC treats the pending-wrap flag across the \
             right prompt's save/restore; emitted {out:?}"
        );
        let written = first.max_written.max(second.max_written);
        assert!(
            written < reserved,
            "wrote to row {written} with only {reserved} row(s) reserved"
        );
        // Row 0 is the prompt's first line with `R` in the last cell, row 1 the
        // filled line, row 2 the input. `replay` concatenates right-trimmed rows.
        let expected = format!("ab{}R{}Z", " ".repeat(17), "x".repeat(20));
        assert_eq!(first.screen, expected, "screen was corrupted");
        assert_eq!(second.screen, expected, "screen was corrupted");
    }

    /// The same save, on the large-buffer path, which prints a *skipped* prompt
    /// and so has to judge the margin from that rather than from `lines`.
    ///
    /// The two flags look mutually exclusive and are not: `large_buffer` is
    /// `required_lines >= screen_height` over the whole content, while
    /// `extra_rows` counts only what precedes the cursor. Content after the
    /// cursor therefore turns the large-buffer path on while leaving the prompt
    /// unscrolled, which is the one combination that still paints a right
    /// prompt (`extra_rows > 0` suppresses it).
    #[test]
    fn a_large_buffer_right_prompt_paint_pins_the_cursor_too() {
        let left = format!("ab\n{}", "x".repeat(20));
        // 20x10 terminal: the trailing content pushes `required_lines` past the
        // height without adding rows before the cursor.
        let after = "y".repeat(200);
        let lines = make_lines(&left, "", "R", "Z", &after);
        let (out, _reserved, large) = capture_repaint(&lines, 0);
        assert!(large, "meant to exercise the large-buffer path");

        let (first, second) = (replay(&out, 20, true), replay(&out, 20, false));

        assert_eq!(
            first.cursor, second.cursor,
            "cursor depends on how DECSC treats the pending-wrap flag across the \
             right prompt's save/restore; emitted {out:?}"
        );
        // Asserted against each other rather than a literal: what a large buffer
        // puts on screen is a trimmed window, but it must not differ by terminal.
        assert_eq!(
            first.screen, second.screen,
            "screen depends on the DECSC convention"
        );
    }

    /// Content that fills the screen exactly puts the deferred wrap on a row the
    /// terminal has not scrolled into existence, so there is no row to move to.
    /// Emitting the move anyway gets it clamped to the bottom row's first
    /// column, which is further from the text than the save already was.
    ///
    /// 20x10 terminal, `TEST_PROMPT` is 2 columns, so `n == 198` fills all ten rows.
    #[rstest]
    #[case(198)]
    #[case(218)]
    #[case(238)]
    fn a_paint_that_fills_the_screen_does_not_move_off_it(#[case] n: usize) {
        let before = "a".repeat(n);
        let lines = make_lines(TEST_PROMPT, "", "", &before, "");
        let (out, ..) = capture_repaint(&lines, 0);

        // crossterm encodes MoveTo(0, row) as "\x1b[{row+1};1H"; rows 10 and up
        // are off a ten-row screen.
        for row in 10..=40u16 {
            let escape = format!("\x1b[{};1H", row + 1);
            assert!(
                !out.contains(&escape),
                "n={n}: moved the cursor to row {row} on a ten-row screen; \
                 emitted {out:?}"
            );
        }
    }

    #[test]
    fn repaint_at_row_0_does_not_erase_from_home_cell() {
        // tmux `scroll-on-clear` (default on) copies the whole screen into
        // scrollback when an erase-below is issued at the home cell (0,0).
        // crossterm encodes MoveTo(0,0) as "\x1b[1;1H" and Clear(FromCursorDown)
        // as "\x1b[J", so that contiguous pair is exactly the bug (#1062).
        // Deliberately coupled to crossterm's escape encoding — it's the
        // byte-level contract we care about.
        //
        // Both kinds of paint: one that erases first, since its line reaches
        // the margin of the 20 columns, and one drawn in place.
        for before in [&*"a".repeat(18), "hello"] {
            let (out, ..) = capture_repaint(&make_lines(TEST_PROMPT, "", "RP", before, ""), 0);
            assert!(
                out.contains("\x1b[J"),
                "meant to exercise an erase-below; emitted: {out:?}"
            );
            assert!(
                !out.contains("\x1b[1;1H\x1b[J"),
                "erase-below at home cell (0,0) would make tmux snapshot the prompt to history; emitted: {out:?}"
            );
        }
    }

    #[test]
    fn repaint_below_row_0_still_clears_from_anchor() {
        // Sanity: away from the home cell the plain MoveTo + erase-below is
        // correct (tmux is not triggered), so the workaround must not apply
        // there. MoveTo(0,3) == "\x1b[4;1H".
        //
        // The line reaches the margin of the 20 columns, which keeps this
        // paint on the erase-first path; a shorter one is drawn in place and
        // erases nothing from the anchor.
        let before = "a".repeat(18);
        let (out, ..) = capture_repaint(&make_lines(TEST_PROMPT, "", "RP", &before, ""), 3);
        assert!(
            out.contains("\x1b[4;1H\x1b[J"),
            "expected an erase-below from the anchor row; emitted: {out:?}"
        );
    }

    /// Minimal `Menu` reporting a fixed block of rows. `menu_string` draws them,
    /// `menu_required_lines` books them, and both derive from the same string so
    /// a test cannot describe a menu that draws more rows than it reserved.
    /// It needs `min_rows` of them, one unless a test says otherwise.
    /// Everything else is unreachable in these tests.
    pub(super) struct TestMenu {
        contents: String,
        settings: MenuSettings,
        min_rows: u16,
    }

    impl TestMenu {
        pub(super) fn new(contents: &str) -> Self {
            Self {
                contents: contents.to_string(),
                settings: MenuSettings::default(),
                min_rows: 1,
            }
        }

        pub(super) fn with_min_rows(mut self, min_rows: u16) -> Self {
            self.min_rows = min_rows;
            self
        }
    }

    impl Menu for TestMenu {
        fn settings(&self) -> &MenuSettings {
            &self.settings
        }
        fn menu_string(&self, _available_lines: u16, _use_ansi_coloring: bool) -> String {
            self.contents.clone()
        }
        fn is_active(&self) -> bool {
            true
        }
        fn set_active(&mut self, _active: bool) {}
        fn clear_input(&mut self) {}
        fn menu_event(&mut self, _event: MenuEvent) {
            unimplemented!()
        }
        fn can_quick_complete(&self) -> bool {
            unimplemented!()
        }
        fn can_partially_complete(
            &mut self,
            _values_updated: bool,
            _editor: &mut Editor,
            _completer: &mut dyn Completer,
        ) -> bool {
            unimplemented!()
        }
        fn update_values(&mut self, _editor: &mut Editor, _completer: &mut dyn Completer) {
            unimplemented!()
        }
        fn reset_position(&mut self) {
            unimplemented!()
        }
        fn update_working_details(
            &mut self,
            _editor: &mut Editor,
            _completer: &mut dyn Completer,
            _painter: &Painter,
        ) {
            unimplemented!()
        }
        fn replace_in_buffer(&self, _editor: &mut Editor) {
            unimplemented!()
        }
        fn menu_required_lines(&self, _terminal_columns: u16) -> u16 {
            self.contents.lines().count() as u16
        }
        fn min_rows(&self) -> u16 {
            self.min_rows
        }
        fn get_values(&self) -> &[Suggestion] {
            unimplemented!()
        }
    }

    /// Paint a menu into a capture buffer and return the emitted bytes, with the
    /// menu starting at `menu_start_row` (None exercises the `unwrap_or(0)`).
    fn capture_print_menu(menu: &dyn Menu, menu_start_row: Option<u16>) -> String {
        let mut p = Painter::new(W::capture());
        p.terminal_size = (20, 10);
        let layout = PromptLayout {
            extra_rows: 0,
            extra_rows_after_prompt: 0,
            large_buffer_offset: None,
            right_prompt: None,
            menu_start_row,
            status_start_row: None,
            status_with_footer: false,
            first_buffer_col: 0,
        };
        p.print_menu(menu, false, &layout)
            .expect("print_menu failed");
        String::from_utf8_lossy(p.stdout.captured()).into_owned()
    }

    /// Paint, then leave through the exit path, replaying the whole stream.
    /// Same setup as `capture_repaint`, so the two stay comparable.
    fn capture_repaint_then_exit(lines: &PromptLines, menu: Option<&ReedlineMenu>) -> Replayed {
        let mut p = Painter::new(W::capture());
        p.term_is_dumb = false;
        p.terminal_size = (20, 10);
        p.prompt_start_row.mark_verified(0);
        p.prompt_height = 1;
        reserve_status(&mut p, lines);
        p.repaint_buffer(
            &TestPrompt,
            lines,
            PromptEditMode::Default,
            menu,
            false,
            &None,
        )
        .expect("repaint_buffer failed");
        p.move_cursor_to_end().expect("move_cursor_to_end failed");

        replay(&String::from_utf8_lossy(p.stdout.captured()), 20, false)
    }

    /// Set aside the rows the status line and footer of `lines` take, as the
    /// engine does before each paint.
    pub(super) fn reserve_status(p: &mut Painter, lines: &PromptLines) {
        let width = p.screen_width();
        let room = p.status_room(lines.required_lines(width, false, None));
        p.reserve_status_and_footer_rows(lines.status_rows(width), lines.footer_rows(width), room);
    }

    /// The status line is commentary, like a hint, so the exit path leaves
    /// none of it under the command for the host to print over.
    #[rstest]
    #[case::without_a_menu(None)]
    #[case::above_a_menu(Some("item1\nitem2"))]
    fn exit_erases_the_status_line(#[case] menu_rows: Option<&str>) {
        let menu =
            menu_rows.map(|rows| ReedlineMenu::EngineCompleter(Box::new(TestMenu::new(rows))));
        let lines = make_lines(TEST_PROMPT, "", "", "pwd", "").with_status("status", false);

        let replayed = capture_repaint_then_exit(&lines, menu.as_ref());

        assert_eq!(replayed.screen, "> pwd");
        assert_eq!(replayed.cursor.0, 1);
    }

    /// Regression test for nushell/reedline#1143.
    ///
    /// The exit path is the last thing to touch the screen, so what it leaves
    /// below the cursor is what the host prints over. A menu and a hint both sit
    /// there and neither is user input, so both go; the command stays, as the
    /// record of what was rejected. One bug, two symptoms: `print_small_buffer`
    /// draws menu or hint from the same branch, and the erase used to be gated
    /// on after-cursor text, which is unrelated to either.
    ///
    /// Every case types `pwd`, so the surviving screen is always `"> pwd"`.
    #[rstest]
    #[case::menu_is_erased(Some("item1\nitem2\nitem3"), "pwd", "", "")]
    #[case::hint_is_erased(None, "pwd", "", " --help")]
    // Mid-buffer the erase takes the trailing "d" with it, so this also pins
    // that the after-cursor text is put back afterwards.
    #[case::after_cursor_text_survives(Some("item1\nitem2\nitem3"), "pw", "d", "")]
    #[case::nothing_below_the_cursor_at_all(None, "pwd", "", "")]
    fn exit_erases_below_the_cursor_but_keeps_the_command(
        #[case] menu_rows: Option<&str>,
        #[case] before: &str,
        #[case] after: &str,
        #[case] hint: &str,
    ) {
        let menu =
            menu_rows.map(|rows| ReedlineMenu::EngineCompleter(Box::new(TestMenu::new(rows))));
        let mut lines = make_lines(TEST_PROMPT, "", "", before, after);
        lines.hint = hint;

        let replayed = capture_repaint_then_exit(&lines, menu.as_ref());

        assert_eq!(
            replayed.screen, "> pwd",
            "exit left content below the cursor for the host to print over, or \
             dropped the command it should have kept"
        );
        // Prompt and command occupy row 0 alone once everything below is gone.
        assert_eq!(
            replayed.cursor.0, 1,
            "exit parked the cursor on row {}, not on the first free row",
            replayed.cursor.0
        );
    }

    #[test]
    fn print_menu_at_row_0_does_not_erase_from_home_cell() {
        // Same tmux trigger as the prompt path, latent in print_menu via
        // `menu_start_row.unwrap_or(0)`: a menu drawn at row 0 must not emit the
        // home-cell erase-below (#1062).
        let menu = TestMenu::new("item1\nitem2");
        let out = capture_print_menu(&menu, Some(0));
        assert!(
            !out.contains("\x1b[1;1H\x1b[J"),
            "erase-below at home cell (0,0) would make tmux snapshot to history; emitted: {out:?}"
        );
    }

    #[test]
    fn print_menu_none_start_row_treated_as_row_0() {
        // `unwrap_or(0)` makes a None start row clear from row 0, so it must
        // honour the same guard.
        let menu = TestMenu::new("item1");
        let out = capture_print_menu(&menu, None);
        assert!(
            !out.contains("\x1b[1;1H\x1b[J"),
            "None start row falls back to row 0 and must not erase from home cell; emitted: {out:?}"
        );
    }

    #[test]
    fn print_menu_sends_every_line_break_as_crlf() {
        // Menus join their rows with `\n`. A host's own menu may still send
        // `\r\n`, which must not gain a second `\r`.
        let menu = TestMenu::new("item1\nitem2\r\nitem3\n");
        let out = capture_print_menu(&menu, Some(1));
        assert!(out.ends_with("item1\r\nitem2\r\nitem3"), "emitted: {out:?}");
    }

    /// What reaches the output when `writes` go through a [`W`] one by one.
    fn written_through(writes: &[&str]) -> String {
        let mut writer = W::capture();
        for write in writes {
            writer.write_all(write.as_bytes()).unwrap();
        }
        String::from_utf8(writer.captured().to_vec()).unwrap()
    }

    #[rstest]
    #[case::nothing(&[""], "")]
    #[case::no_line_break(&["abc"], "abc")]
    #[case::line_feed(&["a\nb"], "a\r\nb")]
    #[case::only_a_line_feed(&["\n"], "\r\n")]
    #[case::leading_and_trailing(&["\na\n"], "\r\na\r\n")]
    #[case::blank_line(&["a\n\nb"], "a\r\n\r\nb")]
    #[case::crlf_stays(&["a\r\nb"], "a\r\nb")]
    #[case::mixed(&["a\nb\r\nc\n"], "a\r\nb\r\nc\r\n")]
    #[case::lone_cr_stays(&["a\rb\n"], "a\rb\r\n")]
    #[case::only_the_cr_at_the_lf_counts(&["a\r\r\nb"], "a\r\r\nb")]
    #[case::multibyte_neighbours(&["😇\n日本"], "😇\r\n日本")]
    #[case::line_feed_in_its_own_write(&["a", "\n", "b"], "a\r\nb")]
    #[case::crlf_split_across_writes(&["a\r", "\nb"], "a\r\nb")]
    #[case::cr_then_text_then_lf(&["a\r", "b", "\n"], "a\rb\r\n")]
    #[case::escape_sequence_between(&["a\r", "\x1b[0m", "\n"], "a\r\x1b[0m\r\n")]
    fn writer_sends_every_line_break_as_crlf(#[case] writes: &[&str], #[case] expected: &str) {
        assert_eq!(written_through(writes), expected);
    }

    /// A failure between the `\r` and its `\n` must not leave a second `\r`
    /// behind when the caller tries the `\n` again.
    #[test]
    fn writer_retries_a_line_feed_without_a_second_cr() {
        // Room for the `a` and the `\r`.
        let mut writer = W::fail_once_after(2);
        assert_eq!(writer.write(b"a\nb").unwrap(), 1);
        assert!(writer.write(b"\nb").is_err());
        assert!(writer.has_failed());
        assert_eq!(writer.write(b"\nb").unwrap(), 1);
        assert_eq!(writer.captured(), b"a\r\n");
    }

    #[test]
    fn test_layout_small_buffer_defaults() {
        let painter = make_painter(20, 10, false);
        let lines = make_lines(TEST_PROMPT, "", "", "hello", "");
        let layout = painter.compute_layout(&lines, None, 0, 0);

        assert_eq!(layout.extra_rows, 0);
        assert_eq!(layout.extra_rows_after_prompt, 0);
        assert_eq!(layout.large_buffer_offset, None);
        assert_eq!(layout.first_buffer_col, 2); // TEST_PROMPT is 2 chars wide
        assert_eq!(layout.menu_start_row, None);
    }

    #[test]
    fn test_layout_right_prompt_rendered() {
        let painter = make_painter(40, 10, false);
        let lines = make_lines(TEST_PROMPT, "", "RP", "hi", "");
        let layout = painter.compute_layout(&lines, None, 0, 0);

        let rp = layout
            .right_prompt
            .expect("right prompt should be rendered");
        assert_eq!(rp.row, 0);
        assert_eq!(rp.start_col, 38); // 40 - 2
        assert_eq!(rp.end_col, 40);
    }

    #[test]
    fn test_layout_right_prompt_hidden_for_term_dumb() {
        let mut painter = make_painter(40, 10, false);
        painter.term_is_dumb = true;
        let lines = make_lines(TEST_PROMPT, "", "RP", "hi", "");
        let layout = painter.compute_layout(&lines, None, 0, 0);

        assert!(layout.right_prompt.is_none());
    }

    #[test]
    fn test_layout_right_prompt_hidden_when_input_too_wide() {
        let painter = make_painter(10, 10, false);
        // Prompt TEST_PROMPT (2) + before "12345678" (8) = 10 which equals start_position (10-2=8)
        // input_width(10) > start_position(8) so right prompt should not render
        let lines = make_lines(TEST_PROMPT, "", "RP", "12345678", "");
        let layout = painter.compute_layout(&lines, None, 0, 0);

        assert!(layout.right_prompt.is_none());
    }

    #[test]
    fn test_layout_large_buffer_extra_rows() {
        // Screen is 5 lines tall, buffer content exceeds it.
        // prompt_height(TEST_PROMPT) - 1 = 0
        // prompt_indicator_lines("") = 1, the row it shares with the prompt
        // before_cursor has 7 lines
        // total_lines_before = 0 + 1 + 7 - 1 = 7
        // extra_rows = 7 - 5 = 2
        // extra_rows_after_prompt = 2 - 0 = 2
        let painter = make_painter(20, 5, true);
        let lines = make_lines(TEST_PROMPT, "", "", "l1\nl2\nl3\nl4\nl5\nl6\nl7", "");
        let layout = painter.compute_layout(&lines, None, 0, 0);

        assert_eq!(layout.extra_rows, 2);
        assert_eq!(layout.extra_rows_after_prompt, 2);
        assert_eq!(layout.first_buffer_col, 0); // scrolled, so col 0
    }

    #[test]
    fn test_layout_large_buffer_empty_buffer_does_not_underflow() {
        // A one-line prompt with an empty indicator and an empty buffer once
        // made every line count in the large-buffer math zero:
        // prompt_height(TEST_PROMPT) - 1 = 0
        // prompt_indicator_lines("") = 0, before the indicator's row counted
        // before_cursor_lines("") = 0
        // total_lines_before = 0 + 0 + 0 - 1 used to underflow, independent of
        // screen height. `make_painter(.., true)` forces the large-buffer path.
        let painter = make_painter(120, 24, true);
        let lines = make_lines(TEST_PROMPT, "", "", "", "");
        let layout = painter.compute_layout(&lines, None, 0, 0);

        assert_eq!(layout.extra_rows, 0);
        assert_eq!(layout.extra_rows_after_prompt, 0);
    }

    #[test]
    fn test_layout_right_prompt_suppressed_in_large_buffer() {
        // When extra_rows > 0 the prompt has scrolled off, so right prompt
        // should not be rendered — this was a bug in the old render_snapshot.
        let painter = make_painter(20, 5, true);
        let lines = make_lines(TEST_PROMPT, "", "RP", "l1\nl2\nl3\nl4\nl5\nl6\nl7", "");
        let layout = painter.compute_layout(&lines, None, 0, 0);

        assert!(layout.extra_rows > 0);
        assert!(layout.right_prompt.is_none());
    }

    #[test]
    fn test_layout_large_buffer_no_scroll_keeps_right_prompt() {
        // Large buffer flag set but content fits — extra_rows == 0
        // Right prompt should still render
        let painter = make_painter(20, 10, true);
        let lines = make_lines(TEST_PROMPT, "", "RP", "short", "");
        let layout = painter.compute_layout(&lines, None, 0, 0);

        assert_eq!(layout.extra_rows, 0);
        assert!(layout.right_prompt.is_some());
    }

    #[test]
    fn test_layout_first_buffer_col_with_multiline_prompt() {
        let painter = make_painter(20, 10, false);
        // Multi-line prompt: last line is "$ " (2 chars)
        let lines = make_lines("line1\n$ ", "", "", "hello", "");
        let layout = painter.compute_layout(&lines, None, 0, 0);

        assert_eq!(layout.first_buffer_col, 2);
    }

    #[test]
    fn test_prompt_marker_order_in_small_buffer() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let markers = RecordingMarkers {
            calls: Arc::clone(&calls),
        };

        let mut painter = Painter::new(W::sink());
        painter.term_is_dumb = false;
        painter.terminal_size = (20, 10);
        painter.prompt_start_row.mark_verified(0);
        painter.prompt_height = 1;
        painter.set_semantic_markers(Some(Box::new(markers)));

        let prompt = TestPrompt;
        let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, "", "", "");
        let layout = painter.compute_layout(&lines, None, 0, 0);

        painter
            .print_small_buffer(&prompt, &lines, None, false, &layout)
            .expect("print_small_buffer failed");

        let recorded = calls.lock().expect("marker lock poisoned").clone();
        assert_eq!(
            recorded,
            vec![
                MarkerCall::PromptPrimary,
                MarkerCall::PromptRight,
                MarkerCall::CommandInput
            ]
        );
    }

    const SGR_GREEN: &str = "\x1b[92m"; // DEFAULT_PROMPT_COLOR (LightGreen, palette 10)
    const SGR_CYAN: &str = "\x1b[96m"; // DEFAULT_INDICATOR_COLOR (LightCyan, palette 14)
    const SGR_PURPLE: &str = "\x1b[35m"; // DEFAULT_PROMPT_RIGHT_COLOR (Purple, palette 5)
    const SGR_DEFAULT_FG: &str = "\x1b[39m"; // Color::Default — "terminal foreground"

    /// A prompt whose color methods are set per-test. Rendering is inherited from
    /// `TestPrompt` since these tests only care about the emitted escapes.
    struct ColoredPrompt {
        prompt: Color,
        indicator: Color,
        right: Color,
    }

    impl Prompt for ColoredPrompt {
        fn render_prompt_left(&self) -> Cow<'_, str> {
            TestPrompt.render_prompt_left()
        }
        fn render_prompt_right(&self) -> Cow<'_, str> {
            TestPrompt.render_prompt_right()
        }
        fn render_prompt_indicator(&self, mode: PromptEditMode) -> Cow<'_, str> {
            TestPrompt.render_prompt_indicator(mode)
        }
        fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
            TestPrompt.render_prompt_multiline_indicator()
        }
        fn render_prompt_history_search_indicator(
            &self,
            search: PromptHistorySearch,
        ) -> Cow<'_, str> {
            TestPrompt.render_prompt_history_search_indicator(search)
        }

        fn get_prompt_color(&self) -> Color {
            self.prompt
        }
        fn get_indicator_color(&self) -> Color {
            self.indicator
        }
        fn get_prompt_right_color(&self) -> Color {
            self.right
        }
    }
    /// Like `capture_repaint`, but with configurable ANSI coloring. Also returns
    /// whether the paint took the large-buffer branch, since `repaint_buffer`
    /// recomputes that field and a caller cannot force it.
    fn capture_repaint_ansi(
        prompt: &dyn Prompt,
        lines: &PromptLines,
        use_ansi_coloring: bool,
    ) -> (String, bool) {
        let mut p = Painter::new(W::capture());
        p.term_is_dumb = false;
        p.terminal_size = (20, 10);
        p.prompt_start_row.mark_verified(0);
        p.prompt_height = 1;
        p.repaint_buffer(
            prompt,
            lines,
            PromptEditMode::Default,
            None,
            use_ansi_coloring,
            &None,
        )
        .expect("repaint_buffer failed");
        let large = p.large_buffer;
        (
            String::from_utf8_lossy(p.stdout.captured()).into_owned(),
            large,
        )
    }

    /// Records which palette entries crossterm's `SetForegroundColor` selected
    /// for the pre-migration defaults. crossterm's `Green`/`Cyan` are the
    /// *bright* entries (10/14) — `DarkGreen`/`DarkCyan` are 2/6 — so the
    /// nu-ansi-term replacements have to be the `Light*` variants to keep the
    /// prompt looking the same.
    ///
    /// Green and cyan intentionally re-encode from the 256-color form
    /// (`38;5;10`) to the aixterm form (`92`); both select palette entry 10.
    #[test]
    fn crossterm_defaults_were_the_bright_palette_entries() {
        use crossterm::{
            style::{Color as CtColor, SetForegroundColor},
            Command,
        };

        fn crossterm_sgr(color: CtColor) -> String {
            let mut buf = String::new();
            SetForegroundColor(color)
                .write_ansi(&mut buf)
                .expect("write_ansi failed");
            buf
        }

        for (name, crossterm, palette) in [
            ("prompt", CtColor::Green, 10),
            ("indicator", CtColor::Cyan, 14),
            ("right prompt", CtColor::AnsiValue(5), 5),
        ] {
            assert_eq!(
                crossterm_sgr(crossterm),
                Color::Fixed(palette).prefix().to_string(),
                "{name} default selected a different palette entry than assumed"
            );
        }

        // "Unstyled" has no palette entry; both spellings are SGR 39.
        assert_eq!(
            Color::Default.prefix().to_string(),
            crossterm_sgr(CtColor::Reset)
        );
    }

    /// The trait's default colors reach the terminal as the expected SGR
    /// sequences, on the small-buffer path.
    #[test]
    fn default_prompt_colors_emit_expected_sgr() {
        let (out, _) = capture_repaint_ansi(
            &TestPrompt,
            &make_lines(TEST_PROMPT, "", "RP", "hi", ""),
            true,
        );

        assert!(
            out.contains(SGR_GREEN),
            "left prompt color missing: {out:?}"
        );
        assert!(out.contains(SGR_CYAN), "indicator color missing: {out:?}");
        assert!(
            out.contains(SGR_PURPLE),
            "right prompt color missing: {out:?}"
        );
    }

    /// `Color::Default` must emit an explicit SGR 39, never an empty prefix —
    /// an empty one would let the active color bleed into an unstyled prompt,
    /// which is the starship bug (#1046).
    #[test]
    fn default_color_emits_explicit_foreground_reset() {
        let prompt = ColoredPrompt {
            prompt: Color::Default,
            indicator: Color::Default,
            right: Color::Default,
        };
        let (out, _) =
            capture_repaint_ansi(&prompt, &make_lines(TEST_PROMPT, "", "RP", "hi", ""), true);

        assert!(
            out.contains(SGR_DEFAULT_FG),
            "Color::Default must emit an explicit SGR 39, not nothing: {out:?}"
        );
        assert!(
            !out.contains(SGR_GREEN),
            "no default color should leak through: {out:?}"
        );
    }

    /// `print_large_buffer` has its own three color call sites that the other
    /// capture tests never reach.
    ///
    /// The bulk sits in `after_cursor` so `extra_rows` stays 0 and the right
    /// prompt is still drawn; a tall `before_cursor` would suppress it (see
    /// `test_layout_right_prompt_suppressed_in_large_buffer`).
    #[test]
    fn large_buffer_path_emits_prompt_colors() {
        let tall = "line\n".repeat(15);
        let (out, large) = capture_repaint_ansi(
            &TestPrompt,
            &make_lines(TEST_PROMPT, "", "RP", "hi", &tall),
            true,
        );

        assert!(large, "expected the large-buffer path to be taken");
        assert!(
            out.contains(SGR_GREEN),
            "left prompt color missing: {out:?}"
        );
        assert!(out.contains(SGR_CYAN), "indicator color missing: {out:?}");
        assert!(
            out.contains(SGR_PURPLE),
            "right prompt color missing: {out:?}"
        );
    }

    /// Every color write stays inside its `use_ansi_coloring` guard. Checks the
    /// color sequences only — `repaint_buffer` always emits a leading `\x1b[0m`.
    #[test]
    fn no_prompt_colors_when_ansi_coloring_disabled() {
        let (out, _) = capture_repaint_ansi(
            &TestPrompt,
            &make_lines(TEST_PROMPT, "", "RP", "hi", ""),
            false,
        );

        for sgr in [SGR_GREEN, SGR_CYAN, SGR_PURPLE] {
            assert!(
                !out.contains(sgr),
                "emitted {sgr:?} with coloring disabled: {out:?}"
            );
        }
    }
}
