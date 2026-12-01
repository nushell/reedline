//! Draws frames on the terminal, relative to its cursor.
//!
//! The painter remembers the frame on screen and where the cursor rests in
//! it. Painting the next one moves up to the first row that changed, rewrites
//! the rows that differ, clears what the last frame left below, and puts the
//! cursor back. Nothing is drawn at an absolute position, so the frame's place
//! on the screen only has to be known when a menu sizes itself or a click
//! needs mapping, and it is asked for only then.

use crate::terminal_extensions::semantic_prompt::{PromptKind, SemanticPromptMarkers};
use crate::{CursorConfig, PromptEditMode};

#[cfg(test)]
use crate::painting::test_screen::TestScreen;

use {
    super::{
        frame::{certain_width, clip, text_width, Frame, Layout},
        utils::{advance_grapheme, escape_control, plain_menu_text},
    },
    crate::{
        painting::PromptLines,
        utils::environment::{term_is_dumb, var_os},
        Prompt,
    },
    crossterm::{
        cursor::{self, MoveDown, MoveTo, MoveToColumn, MoveUp},
        style::{Attribute, Print, SetAttribute},
        terminal::{self, BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate},
        QueueableCommand,
    },
    std::io::{Result, Write},
    std::ops::Range,
    std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    std::time::{Duration, Instant},
    unicode_segmentation::UnicodeSegmentation,
};

/// The writer used by crossterm operations, and the one place a line break
/// gets the form a terminal needs.
///
/// The painter ends its own rows with `\r\n`, but a host's text can reach the
/// terminal with a bare `\n`: an external message, a line printed outside a
/// paint, a semantic marker. A terminal in raw mode only moves down a row for
/// that, so each `\n` goes out as `\r\n` here, and a `\r\n` that arrives as
/// such goes out unchanged. Raw mode keeps `ONLCR` on where it can (see
/// `terminal_extensions::raw_mode`) and the tty would then do the same, but
/// that is Unix only and best effort.
///
/// In production the bytes go to a buffered stderr handle. During tests they
/// can go to a sink, so painting runs normally without spilling escape
/// sequences onto the real terminal: crossterm writes straight to the file
/// descriptor, which bypasses libtest's output capture. A capturing test
/// writer records what a terminal would receive, line breaks as `\r\n`.
pub struct W {
    output: Output,
    /// Whether the last byte written was a `\r`, so a `\n` opening the next
    /// write is known to be the second half of a `\r\n`.
    after_cr: bool,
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
    /// Captures all output into a buffer so tests can assert on the bytes.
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
        }
    }
}

impl W {
    /// The stream the editor draws to, and so the one the terminal modes it switches on for the
    /// drawing, such as mouse reporting, are written to: stderr, which stays the terminal when
    /// stdout is a pipe, as in `nu | tee`.
    pub(crate) fn stream() -> std::io::Stderr {
        std::io::stderr()
    }

    /// Writer targeting the real terminal (buffered [`W::stream`]).
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn terminal() -> Self {
        Output::Terminal(std::io::BufWriter::new(Self::stream())).into()
    }

    /// Writer that discards everything, for tests that exercise painting
    /// without printing to the terminal.
    #[cfg(test)]
    pub(crate) fn sink() -> Self {
        Output::Sink(std::io::sink(), None).into()
    }

    /// Writer that buffers everything written to it.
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

    /// Like [`W::capture`], but drawing on and answering cursor queries from a
    /// `width` by `height` emulated screen.
    #[cfg(test)]
    pub(crate) fn screen(width: u16, height: u16) -> Self {
        Output::Screen(Vec::new(), Box::new(TestScreen::new(width, height))).into()
    }

    /// The screen a [`W::screen`] writer draws on. Panics on any other writer.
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

    /// Where the terminal's cursor is, as `(column, row)`.
    ///
    /// The real terminal answers for real, and [`W::screen`] from its emulated
    /// screen. Other test writers answer with what they were given, and
    /// otherwise fail, so the painter takes its "no answer" path instead of
    /// waiting on a tty that will never reply.
    pub(crate) fn cursor_position(&self) -> Result<(u16, u16)> {
        match &self.output {
            Output::Terminal(_) => terminal_cursor_position(),
            #[cfg(test)]
            Output::Sink(_, position) => {
                position.ok_or_else(|| std::io::Error::other("no terminal attached"))
            }
            #[cfg(test)]
            Output::Capture(_) | Output::FailOnce { .. } => {
                Err(std::io::Error::other("no terminal attached"))
            }
            #[cfg(test)]
            Output::Screen(_, screen) => {
                // A real terminal answers a query inside a synchronized update
                // only at its timeout: a stall, so fail the test outright.
                assert!(
                    !screen.frame_open(),
                    "cursor query sent inside a synchronized update"
                );
                Ok(screen.reported_cursor())
            }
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
            Output::Capture(w) | Output::Screen(w, _) => w.write(buf),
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

/// Tells reedline that a completer took the terminal: it ran a program that wrote to the
/// screen or moved the cursor, as an interactive picker such as `fzf --height` does.
///
/// Get one from [`Reedline::terminal_taken_signal`](crate::Reedline::terminal_taken_signal)
/// and hand it to every completer the host supplies, the engine's and each menu's. Calling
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

/// Asks where the cursor is, unless `TERM=dumb` says nothing will answer.
/// Answers still to come to cursor queries that were cut short. crossterm queues every answer
/// and hands the oldest to whichever query reads next.
static OWED_ANSWERS: AtomicUsize = AtomicUsize::new(0);

/// The cursor's position, asked of the terminal.
///
/// Input that stops watching the terminal leaves a wake behind, and a query that polls for its
/// answer while one is pending ends at once. The answer still comes, later, and crossterm then
/// hands it to the next query instead of that query's own: every position measured after that
/// would be the one measured before, and clicks would land rows off. So an answer owed to a
/// query cut short is counted, a later query skips as many answers as are owed, and a query cut
/// short is asked again.
fn terminal_cursor_position() -> Result<(u16, u16)> {
    // A wake that is pending now is taken here rather than by the query, when no input is
    // queued ahead of it.
    let _ = crossterm::event::poll(Duration::ZERO);
    let mut stale = OWED_ANSWERS.load(Ordering::Relaxed);
    for _ in 0..8 {
        let asked = Instant::now();
        match cursor::position() {
            // An earlier query's answer, which leaves this one's owed in its place.
            Ok(_) if stale > 0 => stale -= 1,
            Ok(position) => return Ok(position),
            // Cut short well before crossterm gives up waiting: the answer is on its way.
            Err(_) if asked.elapsed() < CUT_SHORT => {
                OWED_ANSWERS.fetch_add(1, Ordering::Relaxed);
                stale += 1;
            }
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::other(
        "the cursor position query kept being cut short",
    ))
}

/// How soon a failed cursor query must fail to have been cut short rather than gone
/// unanswered: crossterm waits two seconds for an answer.
const CUT_SHORT: Duration = Duration::from_millis(1500);

fn cursor_position_for_term(stdout: &W, is_term_dumb: bool) -> Result<Option<(u16, u16)>> {
    if is_term_dumb {
        Ok(None)
    } else {
        stdout.cursor_position().map(Some)
    }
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

/// What the painter needs to take a prompt back up after the host ran a
/// command in the middle of editing it.
#[derive(Debug, PartialEq, Eq)]
pub struct PainterSuspendedState {
    /// The frame on screen when the painter was suspended.
    frame: Frame,
    /// The cell the cursor sat on then. Only a return to exactly this cell
    /// proves the screen untouched, so a frame without it is never reused.
    cursor: Option<(u16, u16)>,
}

/// How far the terminal may have moved the frame since it was drawn.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Displacement {
    /// The frame is where it was drawn, and the cursor where it was left.
    #[default]
    None,
    /// A resize reflowed it. Its first row is this many rows above the cursor.
    Reflowed(u16),
    /// Something else wrote to the terminal. Where the frame is has to be
    /// measured before the next paint.
    Unknown,
}

/// Where the buffer sits in the last frame, for mapping a click back to it.
#[derive(Debug, Clone)]
pub struct RenderSnapshot {
    /// The raw buffer, as edited.
    buffer: String,
    /// Where the first grapheme of the buffer is drawn, in rows of the frame
    /// as laid out before anything was cut or inserted.
    start: (u16, u16),
    /// Columns the multiline indicator takes at the start of each later line.
    indicator: u16,
    width: u16,
    /// Laid-out row of the cursor, after which `inserted` rows were added.
    cursor_row: u16,
    inserted: u16,
    /// Laid-out rows cut off the top to fit the screen.
    cut: u16,
    /// Rows of the frame the menu takes.
    menu_rows: Option<Range<u16>>,
}

/// What the completion panel is given to draw in.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Room {
    /// Columns a row may take.
    pub(crate) width: u16,
    /// Rows the panel may take.
    pub(crate) rows: u16,
    /// Rows the panel may take without the screen scrolling, the line moving up to make room;
    /// `rows` when that is not known.
    pub(crate) still: u16,
    /// The column the word being completed starts at.
    pub(crate) anchor: u16,
}

/// Implementation of the output to the terminal
pub struct Painter {
    stdout: W,
    terminal_size: (u16, u16),
    /// Cached terminal policy, refreshed on resize.
    term_is_dumb: bool,
    /// The frame on screen; its cursor is where the terminal cursor rests.
    shown: Frame,
    /// Screen row of the first row of `shown`, while it is known.
    origin: Option<u16>,
    /// A measurement of `origin` was asked of the terminal and not answered, which is not
    /// asked again until something makes the origin unknown anew: a terminal that does not
    /// answer would stall every paint for the time it takes to give up.
    unlocated: bool,
    displaced: Displacement,
    /// The frame to leave on screen when editing ends: the prompt and the
    /// buffer, with no hint, status line or menu.
    exit: Frame,
    /// Rows the prompt took in the last paint.
    prompt_height: u16,
    /// What a click needs from the last paint.
    snapshot: Option<RenderSnapshot>,
    /// Optional semantic prompt markers for terminal integration (OSC 133/633)
    semantic_markers: Option<Box<dyn SemanticPromptMarkers>>,
    /// Set by `hide_cursor`, cleared by every Show. See [`Painter::show_cursor`].
    cursor_hidden: bool,
    /// Set by `begin_frame`, cleared by `end_frame`, so a paint ends only a
    /// frame that was opened and a plain one sends no marker at all (#1302).
    frame_open: bool,
    /// Present once the host asked for one: completers then say when they take the
    /// terminal, and the frame's place is trusted otherwise.
    terminal_taken: Option<TerminalTakenSignal>,
    /// How many times the terminal was asked where the cursor is.
    #[cfg(test)]
    cursor_queries: usize,
}

impl Painter {
    pub(crate) fn new(stdout: W) -> Self {
        let term = var_os("TERM");
        Painter {
            stdout,
            terminal_size: (0, 0),
            term_is_dumb: term_is_dumb(term.as_deref()),
            shown: Frame::default(),
            origin: None,
            unlocated: false,
            displaced: Displacement::None,
            exit: Frame::default(),
            prompt_height: 1,
            snapshot: None,
            semantic_markers: None,
            cursor_hidden: false,
            frame_open: false,
            terminal_taken: None,
            #[cfg(test)]
            cursor_queries: 0,
        }
    }

    /// The signal completers mark when they take the terminal, created on the first call.
    pub(crate) fn terminal_taken_signal(&mut self) -> TerminalTakenSignal {
        self.terminal_taken
            .get_or_insert_with(TerminalTakenSignal::default)
            .clone()
    }

    /// Whether completers report taking the terminal through a [`TerminalTakenSignal`].
    /// Without one, any host completer is assumed to take it whenever it runs.
    pub(crate) fn completers_report_taking_the_terminal(&self) -> bool {
        self.terminal_taken.is_some()
    }

    /// Height of the current terminal window.
    ///
    /// A lower bound on the real height: the reported size, raised to fit
    /// rows a cursor query found the cursor on.
    pub fn screen_height(&self) -> u16 {
        self.terminal_size.1
    }

    /// Width of the current terminal window
    pub fn screen_width(&self) -> u16 {
        self.terminal_size.0
    }

    /// Sets the semantic prompt markers for terminal integration (OSC 133/633)
    pub fn set_semantic_markers(&mut self, markers: Option<Box<dyn SemanticPromptMarkers>>) {
        self.semantic_markers = markers;
    }

    /// Returns a reference to the semantic prompt markers, if any
    pub fn semantic_markers(&self) -> Option<&dyn SemanticPromptMarkers> {
        self.semantic_markers.as_deref()
    }

    /// Whether the terminal declared itself `TERM=dumb`, as of construction
    /// or the last resize.
    pub(crate) fn term_is_dumb(&self) -> bool {
        self.term_is_dumb
    }

    /// Asks the terminal where the cursor is. A terminal only reports rows it
    /// has, so the answer is also a floor on the screen height, which outranks
    /// a size reported too small (a serial console at `0x0`, a missed
    /// `SIGWINCH`; nushell/reedline#1205).
    fn measure_cursor(&mut self) -> Result<Option<(u16, u16)>> {
        #[cfg(test)]
        {
            self.cursor_queries += 1;
        }
        let position = cursor_position_for_term(&self.stdout, self.term_is_dumb)?;
        if let Some((_, row)) = position {
            self.terminal_size.1 = self.terminal_size.1.max(row.saturating_add(1));
        }
        Ok(position)
    }

    /// Finds the screen row the frame starts on if it is not known, by asking where the cursor
    /// is: right after a paint it rests on the frame's cursor row. Called once a paint is on
    /// screen and the mouse is wanted, as after a resize, so that mapping a click or a wheel
    /// turn to a row never has to ask the terminal in the middle of a flood of them. A
    /// terminal that does not answer is asked once.
    pub(crate) fn locate(&mut self) {
        if self.origin.is_some()
            || self.unlocated
            || self.displaced != Displacement::None
            || self.term_is_dumb
        {
            return;
        }
        match self.measure_cursor() {
            Ok(Some((_, row))) => self.origin = Some(row.saturating_sub(self.shown.cursor.1)),
            _ => self.unlocated = true,
        }
    }

    /// Checks the row the frame is believed to start on against the terminal's cursor, which
    /// rests on the frame's cursor row between paints, and takes the terminal's word when they
    /// differ: output of another program, a scroll the painter did not see or a reflow can have
    /// moved the frame. Asks the terminal, so a click is the only thing that calls it. Returns
    /// whether the origin was wrong.
    pub(crate) fn verify_origin(&mut self) -> bool {
        if self.displaced != Displacement::None || self.term_is_dumb {
            return false;
        }
        let Ok(Some((_, row))) = self.measure_cursor() else {
            return false;
        };
        let measured = Some(row.saturating_sub(self.shown.cursor.1));
        let wrong = self.origin != measured;
        self.origin = measured;
        wrong
    }

    /// Prepares for a new line editor invocation: reads the screen size and
    /// finds where the prompt goes.
    ///
    /// A prompt suspended for a host command is taken back up where it was
    /// when the cursor returned to the cell it left. Otherwise the frame
    /// starts on the cursor's row, or the next one when the cursor is not at
    /// the start of a row, so output without a final newline stays visible.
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
        // The position measured here already reflects any earlier taking of the terminal.
        if let Some(signal) = &self.terminal_taken {
            signal.take();
        }
        // Terminals mid-start report 0x0; fall back to a classic screen.
        self.terminal_size = if reported_size == (0, 0) {
            (80, 24)
        } else {
            reported_size
        };
        self.displaced = Displacement::None;
        self.shown = Frame::default();
        self.origin = None;
        self.unlocated = false;

        // Hidden before asking, so the bare cursor the exit path left on the
        // new row never shows for a frame while the answer is awaited (#1231).
        self.hide_cursor()?;
        self.stdout.flush()?;

        match self.measure_cursor() {
            Ok(Some(position)) => {
                if let Some(state) = suspended_state.filter(|s| s.cursor == Some(position)) {
                    self.shown = state.frame.clone();
                    self.origin = Some(position.1.saturating_sub(self.shown.cursor.1));
                } else if position.0 > 0 {
                    self.print_crlf()?;
                    self.origin = Some(
                        position
                            .1
                            .saturating_add(1)
                            .min(self.screen_height().saturating_sub(1)),
                    );
                } else {
                    self.origin = Some(position.1);
                }
            }
            // No query was made: do not add a blank line for every prompt.
            Ok(None) => {}
            // The terminal did not answer in time. Start on a row of our own.
            Err(_) => self.print_crlf()?,
        }
        Ok(())
    }

    /// Mark the frame as possibly moved: something other than the painter
    /// wrote to the terminal or moved its cursor (`$EDITOR`, an idle
    /// callback, a host completer). The next paint measures before drawing.
    ///
    /// The frame's place is kept: it is what the measurement is checked
    /// against, and most of the time nothing moved.
    pub(crate) fn invalidate_prompt_start_row(&mut self) {
        self.displaced = Displacement::Unknown;
        self.unlocated = false;
    }

    /// Returns the state necessary before suspending the painter (to run a
    /// host command event), to take the prompt back up afterwards.
    pub fn state_before_suspension(&self) -> PainterSuspendedState {
        PainterSuspendedState {
            frame: self.shown.clone(),
            // One query per suspension is cheap next to whatever the host is
            // about to run, and it turns "might have scrolled" into a fact.
            cursor: cursor_position_for_term(&self.stdout, self.term_is_dumb)
                .ok()
                .flatten(),
        }
    }

    /// Updates the screen size after a resize.
    ///
    /// A terminal that reflows its contents wraps each row of the frame on
    /// its own, since every row ends in a line break. So the frame's first
    /// row is a known number of rows above the cursor, and the next paint
    /// goes there without asking the terminal anything.
    pub(crate) fn handle_resize(&mut self, width: u16, height: u16) {
        self.terminal_size = (width, height);
        let term = var_os("TERM");
        self.term_is_dumb = term_is_dumb(term.as_deref());
        self.origin = None;
        self.unlocated = false;
        if !self.shown.rows.is_empty() && self.displaced != Displacement::Unknown {
            self.displaced = Displacement::Reflowed(self.shown.cursor_row_reflowed(width));
        }
    }

    /// Lays out and draws the prompt, the buffer, the hint, the status line
    /// and the completion panel. `panel` draws the panel's rows in the room it
    /// is given.
    pub(crate) fn repaint_buffer(
        &mut self,
        prompt: &dyn Prompt,
        lines: &PromptLines,
        prompt_mode: PromptEditMode,
        panel: Option<&mut dyn FnMut(Room) -> Vec<String>>,
        use_ansi_coloring: bool,
        cursor_config: &Option<CursorConfig>,
    ) -> Result<()> {
        let (frame, exit, snapshot) = self.compose(prompt, lines, panel, use_ansi_coloring);
        self.exit = exit;
        self.snapshot = Some(snapshot);
        let shape = cursor_config
            .as_ref()
            .and_then(|shapes| shapes.shape_for(&prompt_mode));
        self.paint(frame, shape)
    }

    /// What one paint shows, the frame to leave behind on exit, and where the
    /// buffer is in it.
    fn compose(
        &mut self,
        prompt: &dyn Prompt,
        lines: &PromptLines,
        panel: Option<&mut dyn FnMut(Room) -> Vec<String>>,
        use_ansi_coloring: bool,
    ) -> (Frame, Frame, RenderSnapshot) {
        let (width, height) = self.terminal_size;
        let mut layout = Layout::new(width);

        if let Some(markers) = &self.semantic_markers {
            layout.push(&markers.prompt_start(PromptKind::Primary));
        }
        if use_ansi_coloring {
            layout.push(&prompt.get_prompt_color().prefix().to_string());
        }
        layout.push(&lines.prompt_str_left);
        if use_ansi_coloring {
            layout.push(&prompt.get_indicator_color().prefix().to_string());
        }
        layout.push(&lines.prompt_indicator);
        self.prompt_height = layout.row().saturating_add(1);
        let right_row = if lines.right_prompt_on_last_line {
            layout.row()
        } else {
            0
        };
        if let Some(markers) = &self.semantic_markers {
            layout.push(&markers.command_input_start());
        }
        if use_ansi_coloring {
            layout.push("\x1b[0m");
        }
        layout.mark_cursor();
        let start = layout.cursor().unwrap_or_default();
        // The word being completed starts where the buffer up to it ends. The
        // layout is the one the buffer is drawn with, wrapping included.
        let column_after = |before: &str| {
            let mut upto = layout.clone();
            upto.push(before);
            upto.mark_cursor();
            upto.cursor().unwrap_or(start).0
        };
        let anchor = lines.before_word.as_deref().map_or(start.0, column_after);
        // The status line goes under the text it is about, as the panel goes under its word.
        let status_column = lines.before_status.as_deref().map(column_after);
        layout.push(&lines.before_cursor);
        layout.mark_cursor();
        let cursor_row = layout.row();

        let mut exit = layout.clone();
        exit.push(
            lines
                .exit_after_cursor
                .as_deref()
                .unwrap_or(&lines.after_cursor),
        );

        layout.push(&lines.inline);
        layout.push(&lines.after_cursor);
        // Where the hint starts is part of its row, as a style reset that takes no columns: a
        // row whose text stays while the hint's start moves, as when a word of it is accepted
        // with coloring off, is still drawn again, so that the hint is painted after each lookup.
        if !lines.hint.is_empty() && !self.term_is_dumb {
            layout.push("\x1b[0m");
        }
        layout.push(&lines.hint);

        let right = (!lines.prompt_str_right.is_empty()).then(|| {
            let text = if use_ansi_coloring {
                format!(
                    "{}{}",
                    prompt.get_prompt_right_color().prefix(),
                    lines.prompt_str_right
                )
            } else {
                lines.prompt_str_right.to_string()
            };
            let cols = text_width(&text);
            (text, cols)
        });
        // The sign goes against the right edge of the cursor's row, left of the
        // right prompt when that shares the row. Without room for both the
        // right prompt is the host's and stays, and the sign takes what is left.
        let mut sign = lines.sign.as_ref();
        if let Some((text, cols)) = &right {
            let with_sign = sign
                .filter(|_| right_row == cursor_row)
                .map(|(sign, sign_cols)| (format!("{sign} {text}"), sign_cols + 1 + cols));
            if with_sign.is_some_and(|(both, cols)| layout.place_right(right_row, &both, cols)) {
                sign = None;
            } else {
                layout.place_right(right_row, text, *cols);
            }
            exit.place_right(right_row, text, *cols);
        }
        if let Some((text, cols)) = sign {
            layout.place_right(cursor_row, text, *cols);
        }

        let mut frame = layout.finish();
        let exit = fit(exit.finish(), height, 0);

        // The status line, then the panel, go right under the cursor's row
        // when the panel is open, pushing the rest of the buffer down below
        // them. Without one the status line follows everything.
        let status = (!lines.status.is_empty())
            .then(|| rows_of(&under(&lines.status, status_column, width), width));
        // The footer goes on the last rows of the frame, below everything else,
        // and is the first to give way when they do not fit.
        let footer = (!lines.footer.is_empty()).then(|| rows_of(&lines.footer, width));
        let footer_rows = footer.as_ref().map_or(0, |f| f.rows.len());
        let menu_rows = panel.and_then(|render| {
            let used = usize::from(cursor_row) + 1 + status.as_ref().map_or(0, |s| s.rows.len());
            let room = usize::from(height).saturating_sub(used).max(1);
            // The panel leaves the footer its rows while it keeps enough of its own.
            let footer_kept = footer_rows > 0 && room >= footer_rows + LEAST_PANEL;
            let room = if footer_kept {
                room - footer_rows
            } else {
                room
            };
            // Where the frame is on the screen, as far as it is known without asking, and every
            // row of it, the ones the panel pushes down below it too.
            let all = frame.rows.len()
                + status.as_ref().map_or(0, |s| s.rows.len())
                + if footer_kept { footer_rows } else { 0 };
            let still = self.origin.map_or(room, |origin| {
                usize::from(height).saturating_sub(usize::from(origin) + all.max(used))
            });
            let rows = render(Room {
                width,
                rows: u16::try_from(room).unwrap_or(u16::MAX),
                still: u16::try_from(still.min(room)).unwrap_or(u16::MAX),
                anchor,
            });
            if rows.is_empty() {
                return None;
            }
            // A row as wide as the screen or wider is cut, not wrapped onto rows the
            // panel was not given: one that fills the screen exactly is laid out as
            // wrapping too, a row lower, and the panel would take one row more than its
            // room, scrolling the screen on every paint.
            let rows: Vec<_> = rows
                .into_iter()
                .map(|row| {
                    if text_width(&row) >= width {
                        clip(&row, width.saturating_sub(1).max(1))
                    } else {
                        row
                    }
                })
                .collect();
            let text = rows.join("\n");
            let text = if use_ansi_coloring {
                text
            } else {
                plain_menu_text(&text).into_owned()
            };
            Some(rows_of(&text, width))
        });
        let has_panel = menu_rows.is_some();

        let at = if menu_rows.is_some() {
            usize::from(cursor_row) + 1
        } else {
            frame.rows.len()
        };
        let mut inserted = Frame::default();
        let mut menu_range = None;
        if let Some(status) = status {
            // A status line that would push the cursor off the screen gives
            // way to the buffer.
            if frame.rows.len() + status.rows.len() <= usize::from(height) || menu_rows.is_some() {
                append(&mut inserted, status);
            }
        }
        if let Some(menu_rows) = menu_rows {
            let first = at + inserted.rows.len();
            menu_range = Some(first..first + menu_rows.rows.len());
            append(&mut inserted, menu_rows);
        }
        let added = inserted.rows.len();
        frame.rows.splice(at..at, inserted.rows);
        frame.widths.splice(at..at, inserted.widths);
        if let Some(footer) = footer {
            if frame.rows.len() + footer.rows.len() <= usize::from(height) {
                append(&mut frame, footer);
            }
        }

        let keep_through = if has_panel {
            at + added
        } else {
            usize::from(cursor_row) + 1
        };
        let cut = keep_through
            .saturating_sub(usize::from(height))
            .min(usize::from(cursor_row));
        let frame = fit(frame, height, cut);

        let to_frame = |row: usize| u16::try_from(row.saturating_sub(cut)).unwrap_or(u16::MAX);
        let snapshot = RenderSnapshot {
            buffer: String::new(),
            start,
            indicator: text_width(&prompt.render_prompt_multiline_indicator()),
            width,
            cursor_row,
            inserted: u16::try_from(added).unwrap_or(u16::MAX),
            cut: u16::try_from(cut).unwrap_or(u16::MAX),
            menu_rows: menu_range.map(|r| to_frame(r.start)..to_frame(r.end)),
        };
        (frame, exit, snapshot)
    }

    /// Draws `frame` over the one on screen.
    fn paint(&mut self, frame: Frame, shape: Option<cursor::SetCursorStyle>) -> Result<()> {
        self.settle_displacement()?;
        self.stdout.queue(SetAttribute(Attribute::Reset))?;

        if self.term_is_dumb {
            return self.paint_dumb(frame);
        }

        // No synchronized frame of its own: a paint normally fits the writer's
        // buffer and goes out as one write, and a multiplexer that handles the
        // frame itself redraws the pane at every end marker, which flickered on
        // each keystroke (#1302). A frame `print_external_message` left open is
        // still ended below, even if drawing fails, so a recoverable write error
        // cannot leave updates suspended.
        let painted = self.draw(&frame, shape);
        let ended = self.end_frame().and_then(|()| self.stdout.flush());
        if painted.is_err() {
            self.invalidate_prompt_start_row();
        } else {
            self.shown = frame;
        }
        painted.and(ended)
    }

    /// Brings the screen back to a state the diff can start from.
    ///
    /// Measures, when it has to, so it runs before anything of the paint is queued, and
    /// never inside a synchronized frame: a terminal answers a query there only once it
    /// gives up waiting for the frame to end.
    fn settle_displacement(&mut self) -> Result<()> {
        // A completer that took the terminal may have moved the frame. Left for the next
        // paint while an external message holds a frame open.
        if !self.frame_open
            && self.displaced == Displacement::None
            && self
                .terminal_taken
                .as_ref()
                .is_some_and(TerminalTakenSignal::take)
        {
            self.invalidate_prompt_start_row();
        }
        match std::mem::take(&mut self.displaced) {
            Displacement::None => {}
            Displacement::Reflowed(up) => {
                // Up to the reflowed frame's first row, then clear it all:
                // reflow left its rows at widths no row model can name.
                if up > 0 {
                    self.stdout.queue(MoveUp(up))?;
                }
                self.stdout
                    .queue(Print("\r"))?
                    .queue(Clear(ClearType::FromCursorDown))?;
                self.shown = Frame::default();
            }
            Displacement::Unknown => {
                let expected = self.origin.map(|origin| {
                    (
                        self.shown.cursor.0,
                        origin.saturating_add(self.shown.cursor.1),
                    )
                });
                match self.measure_cursor() {
                    // Without a known place there is nothing to tell a move by,
                    // and drawing over the frame beats leaving a copy behind.
                    Ok(Some(position)) if expected.is_none_or(|e| e == position) => {
                        self.origin = Some(position.1.saturating_sub(self.shown.cursor.1));
                    }
                    // The screen scrolled up under the frame and the cursor was put back
                    // where it rests in it, as a picker that opens below the line leaves
                    // it (#1130): the frame is where the cursor says, and drawn over there.
                    Ok(Some((column, row)))
                        if expected.is_some_and(|(c, r)| c == column && row < r) =>
                    {
                        self.origin = Some(row.saturating_sub(self.shown.cursor.1));
                    }
                    Ok(Some((column, row))) => {
                        // The frame is gone or somewhere else: start a new one
                        // where the cursor is, leaving whatever was written.
                        self.shown = Frame::default();
                        if column > 0 {
                            self.stdout.queue(Print("\r\n"))?;
                        }
                        let row = row.saturating_add(u16::from(column > 0));
                        self.origin = Some(row.min(self.screen_height().saturating_sub(1)));
                    }
                    _ => {
                        self.shown = Frame::default();
                        self.stdout.queue(Print("\r\n"))?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Rewrites the rows of `frame` that differ from the ones on screen, and
    /// puts the cursor where `frame` has it.
    fn draw(&mut self, frame: &Frame, shape: Option<cursor::SetCursorStyle>) -> Result<()> {
        self.hide_cursor()?;
        let shown = std::mem::take(&mut self.shown);
        let first_change = (0..frame.rows.len().max(shown.rows.len()))
            .find(|&row| shown.rows.get(row) != frame.rows.get(row));

        let mut at = usize::from(shown.cursor.1);
        if let Some(first) = first_change {
            // Moving within rows already on screen never scrolls. Rows past
            // them are reached with line breaks, which scroll at the bottom.
            let reachable = first.min(shown.rows.len().saturating_sub(1));
            self.move_rows(at, reachable)?;
            at = reachable;
            for (row, text) in frame.rows.iter().enumerate().skip(first) {
                while at < row {
                    self.stdout.queue(Print("\r\n"))?;
                    at += 1;
                }
                if shown.rows.get(row) != Some(text) {
                    self.draw_row(text, frame.widths.get(row).copied().unwrap_or(0))?;
                }
            }
            if shown.rows.len() > frame.rows.len() {
                // The first row the new frame leaves out is still on screen,
                // so moving there never scrolls.
                let first_left = frame.rows.len();
                self.move_rows(at, first_left)?;
                self.stdout
                    .queue(Print("\r"))?
                    .queue(Clear(ClearType::FromCursorDown))?;
                at = first_left;
            }
            if let Some(origin) = self.origin {
                let bottom = usize::from(origin) + frame.rows.len();
                let scrolled = bottom.saturating_sub(usize::from(self.screen_height()));
                self.origin =
                    Some(origin.saturating_sub(u16::try_from(scrolled).unwrap_or(u16::MAX)));
            }
        }
        self.move_rows(at, usize::from(frame.cursor.1))?;
        self.stdout.queue(MoveToColumn(frame.cursor.0))?;
        if let Some(shape) = shape {
            self.stdout.queue(shape)?;
        }
        self.stdout.queue(cursor::Show)?;
        self.cursor_hidden = false;
        Ok(())
    }

    /// Draws `text`, a row `width` columns wide, over the row the cursor is on.
    ///
    /// Over the old text where every terminal agrees on where the new text ends, then
    /// erasing behind it, so a terminal that draws partway through shows text that was
    /// there or is about to be, never a blank row (#1302). Rows are closed with a style
    /// reset, so the erase fills with the plain background. A row that fills the screen
    /// covers every cell and needs no erase, which there would take the last glyph with
    /// the pending wrap. A row whose width some terminal may count differently is erased
    /// first, where a wrong width costs nothing.
    fn draw_row(&mut self, text: &str, width: u16) -> Result<()> {
        self.stdout.queue(Print("\r"))?;
        if !certain_width(text) {
            self.stdout
                .queue(Clear(ClearType::UntilNewLine))?
                .queue(Print(text))?;
        } else if width < self.screen_width() {
            self.stdout
                .queue(Print(text))?
                .queue(Clear(ClearType::UntilNewLine))?;
        } else {
            self.stdout.queue(Print(text))?;
        }
        Ok(())
    }

    /// A `TERM=dumb` terminal takes no cursor movement, so only the cursor's
    /// row is drawn, over itself.
    fn paint_dumb(&mut self, frame: Frame) -> Result<()> {
        let row = usize::from(frame.cursor.1);
        let text = frame.rows.get(row).map(String::as_str).unwrap_or_default();
        let previous = self
            .shown
            .widths
            .get(usize::from(self.shown.cursor.1))
            .copied()
            .unwrap_or(0);
        let width = frame.widths.get(row).copied().unwrap_or(0);
        let pad = " ".repeat(usize::from(previous.saturating_sub(width)));
        let before: String = text
            .graphemes(true)
            .scan(0u16, |cols, g| {
                *cols += text_width(g);
                (*cols <= frame.cursor.0).then_some(g)
            })
            .collect();
        self.stdout
            .queue(Print(format!("\r{text}{pad}\r{before}")))?;
        self.shown = frame;
        self.stdout.flush()
    }

    /// Moves the cursor from frame row `from` to frame row `to`, both on
    /// screen.
    fn move_rows(&mut self, from: usize, to: usize) -> Result<()> {
        let distance = |a: usize, b: usize| u16::try_from(a - b).unwrap_or(u16::MAX);
        if to < from {
            self.stdout.queue(MoveUp(distance(from, to)))?;
        } else if to > from {
            self.stdout.queue(MoveDown(distance(to, from)))?;
        }
        Ok(())
    }

    /// What a click needs to be mapped to the buffer, with `buffer` the
    /// buffer as edited.
    pub(crate) fn render_snapshot(&self, buffer: &str) -> Option<RenderSnapshot> {
        let mut snapshot = self.snapshot.clone()?;
        snapshot.buffer = buffer.to_owned();
        Some(snapshot)
    }

    /// The row of the frame a screen `row` is, when the frame's place on the
    /// screen is known: it is kept so, and never asked of the terminal here (see
    /// [`Painter::locate`] and [`Painter::verify_origin`]).
    pub(crate) fn frame_row(&self, row: u16) -> Option<u16> {
        row.checked_sub(self.origin?)
    }

    /// Rows the menu took in the last paint, relative to the frame.
    pub(crate) fn menu_rows(snapshot: &RenderSnapshot) -> Option<Range<u16>> {
        snapshot.menu_rows.clone()
    }

    /// Maps a click at screen (`column`, `row`) to a byte offset in the
    /// buffer, walking the buffer as the layout drew it. `None` outside the
    /// buffer: in the prompt, on the status line or in the menu.
    pub(crate) fn screen_to_buffer_offset(
        &self,
        snapshot: &RenderSnapshot,
        column: u16,
        row: u16,
    ) -> Option<usize> {
        let frame_row = self.frame_row(row)?;
        if snapshot
            .menu_rows
            .as_ref()
            .is_some_and(|rows| rows.contains(&frame_row))
        {
            return None;
        }
        let laid_out = frame_row.saturating_add(snapshot.cut);
        let target = if laid_out > snapshot.cursor_row {
            let past = laid_out - snapshot.cursor_row;
            if past <= snapshot.inserted {
                return None;
            }
            laid_out - snapshot.inserted
        } else {
            laid_out
        };

        let width = snapshot.width.max(1);
        let (mut col, mut at) = snapshot.start;
        let mut end = (col, at);
        for (offset, grapheme) in snapshot.buffer.grapheme_indices(true) {
            if grapheme == "\n" || grapheme == "\r\n" {
                if at == target && column >= col {
                    return Some(offset);
                }
                at = at.saturating_add(1);
                col = snapshot.indicator;
                end = (col, at);
                continue;
            }
            for shown in escape_control(grapheme).graphemes(true) {
                let ((r, c), cols) = advance_grapheme((at, col), shown, width);
                (at, col) = (r, c);
                if cols > 0 && at == target && column >= col && column < col.saturating_add(cols) {
                    return Some(offset);
                }
                col = col.saturating_add(cols);
            }
            end = (col, at);
        }
        (end.1 == target && column >= end.0).then_some(snapshot.buffer.len())
    }

    /// Prints `line` and a line break below the frame's place, for a host
    /// writing outside of a paint.
    pub(crate) fn paint_line(&mut self, line: &str) -> Result<()> {
        // Invalidated up front: a partial write can still displace the cursor.
        self.invalidate_prompt_start_row();
        self.stdout.queue(Print(line))?.queue(Print("\r\n"))?;
        self.stdout.flush()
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
    /// a paint. Writes nothing when the cursor is already shown, so a host
    /// that hid it on purpose keeps it hidden.
    pub(crate) fn show_cursor(&mut self) -> Result<()> {
        if !self.cursor_hidden {
            return Ok(());
        }
        self.stdout.queue(cursor::Show)?;
        self.cursor_hidden = false;
        self.stdout.flush()
    }

    /// Goes to the beginning of the next line. Also works in raw mode.
    pub(crate) fn print_crlf(&mut self) -> Result<()> {
        self.stdout.queue(Print("\r\n"))?;
        self.stdout.flush()
    }

    /// Clears the screen; the next frame starts on its first row.
    pub(crate) fn clear_screen(&mut self) -> Result<()> {
        self.stdout
            .queue(Clear(ClearType::All))?
            .queue(MoveTo(0, 0))?
            .flush()?;
        self.restart_at_top();
        Ok(())
    }

    /// Clears the screen and the scrollback.
    pub(crate) fn clear_scrollback(&mut self) -> Result<()> {
        self.stdout
            .queue(Clear(ClearType::All))?
            .queue(Clear(ClearType::Purge))?
            .queue(MoveTo(0, 0))?
            .flush()?;
        self.restart_at_top();
        Ok(())
    }

    fn restart_at_top(&mut self) {
        self.shown = Frame::default();
        self.displaced = Displacement::None;
        self.origin = Some(0);
    }

    /// Leaves the prompt and the buffer on screen, without the hint, status
    /// line or menu, and parks the cursor on the row below them for whatever
    /// the host prints next. Text the cursor had not reached stays, so a
    /// rejected command remains as the record of what was aborted (#1143).
    pub(crate) fn move_cursor_to_end(&mut self) -> Result<()> {
        let exit = std::mem::take(&mut self.exit);
        if !exit.rows.is_empty() {
            self.paint(exit, None)?;
            let last = self.shown.rows.len() - 1;
            self.move_rows(usize::from(self.shown.cursor.1), last)?;
        }
        if let Some(origin) = self.origin {
            let rows = u16::try_from(self.shown.rows.len()).unwrap_or(u16::MAX);
            self.origin = Some(
                origin
                    .saturating_add(rows)
                    .min(self.screen_height().saturating_sub(1)),
            );
        }
        self.shown = Frame::default();
        self.print_crlf()
    }

    /// Commits `messages` to the screen in place of the frame, one row per
    /// line, so they scroll into history like output printed at a quiet
    /// prompt. The caller repaints the frame below them.
    ///
    /// The synchronized frame opened here is left open for that repaint, so
    /// the messages and the prompt under them show as one frame.
    pub(crate) fn print_external_message(&mut self, messages: Vec<String>) -> Result<()> {
        self.settle_displacement()?;
        self.begin_frame()?;
        self.hide_cursor()?;
        let shown = std::mem::take(&mut self.shown);
        if !shown.rows.is_empty() {
            self.move_rows(usize::from(shown.cursor.1), 0)?;
            self.stdout
                .queue(Print("\r"))?
                .queue(Clear(ClearType::FromCursorDown))?;
        }
        let width = self.screen_width().max(1);
        let mut rows = 0u16;
        for line in messages.iter().flat_map(|message| message_lines(message)) {
            self.stdout.queue(Print(line))?.queue(Print("\r\n"))?;
            rows = rows.saturating_add(text_width(line).div_ceil(width).max(1));
        }
        if let Some(origin) = self.origin {
            self.origin = Some(
                origin
                    .saturating_add(rows)
                    .min(self.screen_height().saturating_sub(1)),
            );
        }
        Ok(())
    }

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

    /// How many times the painter has asked the terminal where the cursor is.
    #[cfg(test)]
    pub(crate) fn cursor_queries_for_test(&self) -> usize {
        self.cursor_queries
    }

    /// Whether the frame's place is trusted, with nothing to measure before the next
    /// paint.
    #[cfg(test)]
    pub(crate) fn prompt_anchor_is_verified_for_test(&self) -> bool {
        self.displaced == Displacement::None && self.origin.is_some()
    }

    #[cfg(test)]
    pub(crate) fn cursor_hidden_for_test(&self) -> bool {
        self.cursor_hidden
    }

    /// Pins the frame's place on the screen, for tests that cannot answer a
    /// cursor query.
    #[cfg(test)]
    pub(crate) fn force_prompt_anchored_for_test(&mut self, row: u16) {
        self.origin = Some(row);
        self.displaced = Displacement::None;
        if self.terminal_size == (0, 0) {
            self.terminal_size = (80, 24);
        }
    }

    /// What the virtual terminal under [`W::screen`] shows, row by row.
    #[cfg(test)]
    pub(crate) fn screen_rows_for_test(&mut self) -> Vec<String> {
        self.stdout.terminal_screen().rows()
    }

    /// Where the virtual terminal's cursor is, as `(column, row)`.
    #[cfg(test)]
    pub(crate) fn screen_cursor_for_test(&mut self) -> (u16, u16) {
        self.stdout.terminal_screen().cursor()
    }

    /// How the cell at `column` of screen `row` is drawn: dim, underlined, reversed.
    #[cfg(test)]
    pub(crate) fn screen_cell_style_for_test(
        &mut self,
        row: u16,
        column: u16,
    ) -> Option<(bool, bool, bool)> {
        self.stdout.terminal_screen().cell_style(row, column)
    }

    /// The rows the exit path would leave on screen.
    #[cfg(test)]
    pub(crate) fn exit_after_cursor_for_test(&self) -> Option<String> {
        (!self.exit.rows.is_empty()).then(|| self.exit.rows.join("\n"))
    }

    /// Where the buffer starts in the last frame, `(column, row)`.
    #[cfg(test)]
    pub(crate) fn buffer_start_for_test(&self) -> Option<(u16, u16)> {
        self.snapshot.as_ref().map(|snapshot| snapshot.start)
    }
}

/// The fewest rows the completion panel keeps for itself before it takes the
/// footer's rows.
const LEAST_PANEL: usize = 4;

/// The least of a status that is worth leaving where it points, in columns.
const LEAST_STATUS: u16 = 24;

/// `status` moved right so that its text starts at `column`, its own indent counted in, and cut
/// at the edge of a screen `width` columns wide with an ellipsis, so that what it is about
/// stays what it points at. Near the right edge, where less than [`LEAST_STATUS`] columns would
/// be left for it, it ends before `column` instead, with a leader that runs to `column` and
/// turns up there: `╰ table<a, b> ──╯`, under the text it is about.
fn under(status: &str, column: Option<u16>, width: u16) -> std::borrow::Cow<'_, str> {
    let Some(column) = column else {
        return std::borrow::Cow::Borrowed(status);
    };
    let (first, rest) = match status.split_once('\n') {
        Some((first, rest)) => (first.trim_end_matches('\r'), Some(rest)),
        None => (status, None),
    };
    let indent = u16::try_from(first.len() - first.trim_start_matches(' ').len()).unwrap_or(0);
    let edge = width.saturating_sub(1);
    let body = text_width(first).saturating_sub(indent);
    let room = edge.saturating_sub(column);
    let (start, leader) = if room >= body.min(LEAST_STATUS) {
        (column, None)
    } else if column >= indent + body + 3 {
        // Ends two columns short of the column, a space then the leader, which turns up at it.
        let start = column - body - 3;
        (start, Some(column))
    } else {
        (edge.saturating_sub(body.min(LEAST_STATUS)), None)
    };
    let shift = start.saturating_sub(indent);
    let mut row =
        super::prompt_lines::ellipsize(&format!("{}{first}", " ".repeat(usize::from(shift))), edge);
    if let Some(column) = leader {
        let end = start + body;
        let line = format!(
            "{}╯",
            "─".repeat(usize::from(column.saturating_sub(end + 1)))
        );
        row.push(' ');
        row.push_str(&if first.contains('\x1b') {
            format!("\x1b[2m{line}\x1b[0m")
        } else {
            line
        });
    }
    match rest {
        Some(rest) => std::borrow::Cow::Owned(format!("{row}\r\n{rest}")),
        None => std::borrow::Cow::Owned(row),
    }
}

/// `text` laid out on rows of their own, `width` columns wide.
fn rows_of(text: &str, width: u16) -> Frame {
    let mut layout = Layout::new(width);
    layout.push(text);
    let mut frame = layout.finish();
    // A text ending in a line break leaves an empty row it never fills.
    if frame.rows.len() > 1
        && frame.rows.last().is_some_and(String::is_empty)
        && text.ends_with('\n')
    {
        frame.rows.pop();
        frame.widths.pop();
    }
    frame
}

fn append(frame: &mut Frame, more: Frame) {
    frame.rows.extend(more.rows);
    frame.widths.extend(more.widths);
}

/// `frame` cut to at most `height` rows, starting `cut` rows in, with the
/// cursor kept on screen.
fn fit(mut frame: Frame, height: u16, cut: usize) -> Frame {
    let height = usize::from(height.max(1));
    let cursor_row = usize::from(frame.cursor.1);
    let cut = cut
        .min(cursor_row)
        .max((cursor_row + 1).saturating_sub(height));
    frame.rows.drain(..cut);
    frame.widths.drain(..cut);
    frame.rows.truncate(height);
    frame.widths.truncate(height);
    frame.cursor.1 = u16::try_from(cursor_row - cut).unwrap_or(u16::MAX);
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_goes_under_its_text_as_far_as_it_fits() {
        assert_eq!(under("  ls {flags}", None, 40), "  ls {flags}");
        // Its text, after its own indent, starts at the column.
        assert_eq!(
            under("  ls {flags}", Some(10), 40),
            " ".repeat(10) + "ls {flags}"
        );
        // Near the edge it ends before the column, which a leader turns up at.
        assert_eq!(under("  ls {flags}", Some(15), 20), "  ls {flags} ──╯");
        assert_eq!(under("  ls {flags}", Some(1), 40), "  ls {flags}");
    }

    #[test]
    fn a_status_stays_at_what_it_points_at_and_is_cut_at_the_edge() {
        // Room enough for a good part of it: it starts at the column, and an ellipsis ends it.
        let cut = under("  ╰ a long status that goes on", Some(10), 40);
        assert_eq!(cut, " ".repeat(10) + "╰ a long status that goes on");
        // Less room than that and it moves left to keep a readable part, cut at the edge.
        let cut = under("  ╰ a long status that goes on and on and on", Some(20), 40);
        assert!(
            cut.starts_with(&" ".repeat(15)) && cut.ends_with('…'),
            "{cut:?}"
        );
        assert_eq!(text_width(&cut), 39);
    }

    #[test]
    fn a_status_near_the_edge_leads_back_to_what_it_points_at() {
        // The text must start well left of the column, and a leader runs back to it.
        let led = under("  ╰ table<a, b>", Some(35), 40);
        let at = led.find('╯').map(|at| led[..at].chars().count());
        assert_eq!(at, Some(35), "{led:?}");
        assert!(led.contains("table<a, b> ─"), "{led:?}");
    }
    use crate::painting::frame::Layout;
    use pretty_assertions::assert_eq;
    use proptest::prelude::*;

    fn frame_of(width: u16, text: &str, cursor_at: usize) -> Frame {
        let mut layout = Layout::new(width);
        let cursor_at = text.floor_char_boundary(cursor_at.min(text.len()));
        layout.push(&text[..cursor_at]);
        layout.mark_cursor();
        layout.push(&text[cursor_at..]);
        layout.finish()
    }

    /// The screen's rows from `origin` down, as many as asked for.
    fn screen_rows(painter: &mut Painter, origin: u16, rows: usize) -> Vec<String> {
        let screen = painter.stdout.terminal_screen();
        (0..rows)
            .map(|row| screen.row(origin + u16::try_from(row).unwrap_or(u16::MAX)))
            .collect()
    }

    fn painter_on(width: u16, height: u16) -> Painter {
        let mut painter = Painter::new(W::screen(width, height));
        painter
            .initialize_prompt_position_with_size((width, height), None)
            .expect("initialize");
        painter
    }

    fn plain(frame: &Frame) -> Vec<String> {
        frame
            .rows
            .iter()
            .map(|row| {
                crate::painting::utils::strip_ansi(row)
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    /// The anchor the panel is given when the word being completed starts
    /// `before` bytes into `line`, which ends at the cursor.
    fn anchor_of(width: u16, line: &str, before: usize) -> (u16, u16) {
        let mut painter = painter_on(width, 10);
        let prompt = crate::DefaultPrompt::new(
            crate::DefaultPromptSegment::Empty,
            crate::DefaultPromptSegment::Empty,
        );
        let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, line, "", "")
            .with_before_word(line[..before].to_owned());
        let mut anchor = None;
        let mut render = |room: Room| {
            anchor = Some(room.anchor);
            vec!["panel".to_owned()]
        };
        painter
            .repaint_buffer(
                &prompt,
                &lines,
                PromptEditMode::Default,
                Some(&mut render),
                false,
                &None,
            )
            .expect("paint");
        let start = painter.buffer_start_for_test().expect("buffer start");
        (anchor.expect("panel asked"), start.0)
    }

    /// Paints a one-row panel under `line` on `painter`.
    fn paint_with_panel(painter: &mut Painter, line: &str) {
        let prompt = crate::DefaultPrompt::new(
            crate::DefaultPromptSegment::Empty,
            crate::DefaultPromptSegment::Empty,
        );
        let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, line, "", "");
        let mut render = |_: Room| vec!["panel".to_owned()];
        painter
            .repaint_buffer(
                &prompt,
                &lines,
                PromptEditMode::Default,
                Some(&mut render),
                false,
                &None,
            )
            .expect("paint");
    }

    #[test]
    fn a_resize_loses_the_frames_place_and_the_paint_after_it_finds_it_again() {
        let (width, height) = (40, 12);
        let mut painter = painter_on(width, height);
        // Output above the prompt: the frame starts on row 3.
        painter.stdout.terminal_screen().feed(b"a\r\nb\r\nc\r\n");
        painter
            .initialize_prompt_position_with_size((width, height), None)
            .expect("initialize");
        paint_with_panel(&mut painter, "cat");
        assert_eq!(painter.frame_row(4), Some(1));

        painter.handle_resize(width, height);
        assert_eq!(painter.origin, None);
        assert_eq!(painter.frame_row(4), None, "mapping a row never asks");
        paint_with_panel(&mut painter, "cat");
        assert_eq!(painter.origin, None, "painting does not ask either");

        painter.locate();
        assert_eq!(painter.frame_row(4), Some(1));
        painter.origin = Some(7);
        painter.locate();
        assert_eq!(painter.origin, Some(7), "a known place is left alone");
    }

    #[test]
    fn a_terminal_that_does_not_answer_is_asked_to_locate_the_frame_once() {
        let mut painter = Painter::new(W::capture());
        painter.terminal_size = (40, 12);
        paint_with_panel(&mut painter, "cat");
        painter.locate();
        assert_eq!((painter.origin, painter.unlocated), (None, true));

        // It is a fresh start that asks again.
        painter.handle_resize(40, 12);
        assert!(!painter.unlocated);
    }

    #[test]
    fn a_press_corrects_a_place_that_is_wrong_and_leaves_a_right_one() {
        let (width, height) = (40, 12);
        let mut painter = painter_on(width, height);
        painter.stdout.terminal_screen().feed(b"a\r\nb\r\n");
        painter
            .initialize_prompt_position_with_size((width, height), None)
            .expect("initialize");
        paint_with_panel(&mut painter, "cat");
        assert_eq!(painter.origin, Some(2));

        assert!(!painter.verify_origin(), "right as it was");
        assert_eq!(painter.origin, Some(2));

        // Something scrolled the screen under the painter's feet.
        painter.origin = Some(5);
        assert!(painter.verify_origin());
        assert_eq!(painter.origin, Some(2));
        assert_eq!(painter.frame_row(3), Some(1));

        painter.origin = None;
        assert!(painter.verify_origin(), "an unknown place is found");
        assert_eq!(painter.origin, Some(2));

        // With no answer there is nothing to correct by.
        let mut deaf = Painter::new(W::capture());
        deaf.origin = Some(4);
        assert!(!deaf.verify_origin());
        assert_eq!(deaf.origin, Some(4));
    }

    #[test]
    fn a_panel_that_scrolls_the_screen_is_found_where_it_was_drawn() {
        // Output fills the screen, so the prompt starts on its last row and the panel scrolls
        // the screen up to make room.
        let (width, height) = (40, 12);
        let mut painter = Painter::new(W::screen(width, height));
        for row in 0..height {
            painter
                .stdout
                .terminal_screen()
                .feed(format!("out {row}\r\n").as_bytes());
        }
        painter
            .initialize_prompt_position_with_size((width, height), None)
            .expect("initialize");
        let prompt = crate::DefaultPrompt::new(
            crate::DefaultPromptSegment::Basic("rule\ninfo".to_owned()),
            crate::DefaultPromptSegment::Empty,
        );
        let line = "cat ta";
        let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, line, "", "")
            .with_before_word("cat ".to_owned());
        let mut render = |_: Room| (0..6).map(|row| format!("panel {row}")).collect::<Vec<_>>();
        painter
            .repaint_buffer(
                &prompt,
                &lines,
                PromptEditMode::Default,
                Some(&mut render),
                false,
                &None,
            )
            .expect("paint");
        let snapshot = painter.snapshot.clone().expect("a snapshot");
        let menu = Painter::menu_rows(&snapshot).expect("the panel's rows");
        for screen_row in 0..height {
            let text = painter.stdout.terminal_screen().row(screen_row);
            let Some(drawn) = text.trim().strip_prefix("panel ") else {
                continue;
            };
            let found = painter
                .frame_row(screen_row)
                .and_then(|row| row.checked_sub(menu.start));
            assert_eq!(
                found.map(|row| row.to_string()),
                Some(drawn.to_owned()),
                "screen row {screen_row} shows {text:?}"
            );
        }
    }

    #[test]
    fn the_panel_anchors_at_the_start_of_the_word() {
        let (anchor, start) = anchor_of(40, "git ch", 4);
        assert_eq!(anchor, start + 4);
        let (anchor, start) = anchor_of(40, "git", 0);
        assert_eq!(anchor, start);
    }

    #[test]
    fn the_anchor_follows_the_wrap_of_the_buffer() {
        // A 20-column screen wraps the line, so the word starts on the second
        // row, where the first column is the screen's, not the prompt's.
        let (_, start) = anchor_of(20, "x", 0);
        let line = "0123456789012345678901234 word";
        let at = line.find("word").expect("word");
        let (anchor, _) = anchor_of(20, line, at);
        assert_eq!(anchor, (start + u16::try_from(at).expect("small")) % 20);
    }

    /// The words a panel lists in the tests of small screens, each with a
    /// description too long for them.
    fn wordy_completions() -> crate::Completions {
        ["checkout", "cherry-pick", "clone"]
            .into_iter()
            .map(|value| crate::Suggestion {
                value: value.to_owned(),
                description: Some(format!("{value} goes on to describe itself at length")),
                span: crate::Span::new(3, 5),
                ..crate::Suggestion::default()
            })
            .collect::<Vec<_>>()
            .into()
    }

    /// What the frame of `git ch` is on a `width` column screen, under a status
    /// line of one long row and the default panel listing the words of
    /// [`wordy_completions`] with a preview of two long rows. Also the rows
    /// the panel drew and the sign, if one was asked for.
    fn small_screen_frame(painter: &mut Painter, width: u16, sign: bool) -> (Frame, usize) {
        use crate::{DefaultPanel, Panel, Preview, View};
        let prompt = crate::DefaultPrompt::new(
            crate::DefaultPromptSegment::Empty,
            crate::DefaultPromptSegment::Empty,
        );
        let status = "the status line has a good deal more to say than a screen has room for";
        let mut lines = PromptLines::new(&prompt, PromptEditMode::Default, None, "git ch", "", "")
            .with_status(status, width, false);
        if sign {
            let mark = crate::Sign {
                text: "✗".into(),
                ..crate::Sign::default()
            };
            lines = lines.with_sign(&mark, false);
        }
        let completions = wordy_completions();
        let preview = Preview::from(vec![
            "a first row of the preview that is long".to_owned(),
            "and a second one".to_owned(),
        ]);
        let mut panel = DefaultPanel::default();
        let mut drawn = 0;
        let mut render = |room: Room| {
            let rows = panel.render(&View {
                completions: &completions,
                selected: Some(0),
                anchor: room.anchor,
                width: room.width,
                rows: room.rows.min(8),
                list_rows: room.rows.min(8),
                still_rows: u16::MAX,
                preview: Some(&preview),
                unfolded: false,
                list_offset: 0,
                list_scrolloff: 0,
                preview_offset: 0,
                pick: None,
                use_ansi_coloring: false,
            });
            drawn = rows.len();
            rows
        };
        let (frame, _, _) = painter.compose(&prompt, &lines, Some(&mut render), false);
        (frame, drawn)
    }

    #[test]
    fn at_30_and_50_columns_nothing_is_wider_than_the_screen_or_wraps() {
        for width in [30, 50] {
            let mut painter = painter_on(width, 16);
            let (frame, panel_rows) = small_screen_frame(&mut painter, width, true);

            // The buffer, the status line cut to one row, then the panel's.
            assert_eq!(
                frame.rows.len(),
                2 + panel_rows,
                "{width}: {:?}",
                plain(&frame)
            );
            assert!(frame.widths.iter().all(|&cols| cols <= width), "{width}");
            let rows = plain(&frame);
            assert!(rows[1].ends_with('…'), "{width}: {rows:?}");
            assert!(rows[2].starts_with("> checkout"), "{width}: {rows:?}");
            assert!(rows[0].ends_with('✗'), "the sign: {rows:?}");
            for row in &rows {
                assert!(text_width(row) <= width, "{width}: {row:?}");
            }
        }
    }

    #[test]
    fn a_panel_row_wider_than_the_screen_is_cut_not_wrapped() {
        let mut painter = painter_on(20, 10);
        let prompt = crate::DefaultPrompt::new(
            crate::DefaultPromptSegment::Empty,
            crate::DefaultPromptSegment::Empty,
        );
        let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, "ls", "", "");
        let mut render = |_: Room| vec!["x".repeat(50), "short".to_owned()];

        let (frame, _, _) = painter.compose(&prompt, &lines, Some(&mut render), false);

        // Cut short of the last column, which a row filling it would wrap from.
        assert_eq!(
            plain(&frame),
            vec!["> ls", "x".repeat(19).as_str(), "short"]
        );

        // A last row that would fill the screen takes no row more than the panel was given.
        let mut render = |_: Room| vec!["short".to_owned(), "y".repeat(20)];
        let (frame, _, _) = painter.compose(&prompt, &lines, Some(&mut render), false);
        assert_eq!(frame.rows.len(), 3, "{:?}", plain(&frame));
    }

    #[test]
    fn a_screen_that_shrinks_gets_the_frame_again_at_its_new_width() {
        let mut painter = painter_on(50, 16);
        let (wide, _) = small_screen_frame(&mut painter, 50, true);
        painter.paint(wide.clone(), None).expect("paint");

        // A terminal that reflows wraps each 50 column row onto two of 30.
        let reflowed: Vec<String> = plain(&wide)
            .iter()
            .flat_map(|row| {
                let chars: Vec<char> = row.chars().collect();
                chars
                    .chunks(30)
                    .map(|chunk| chunk.iter().collect::<String>())
                    .collect::<Vec<_>>()
            })
            .collect();
        let screen = painter.stdout.terminal_screen();
        screen.resize(30, 16);
        // The cursor is on the buffer's row, where the frame left it.
        let (column, row) = wide.cursor;
        let text = reflowed.join("\r\n");
        let at = format!("\x1b[{};{}H", row + 1, column + 1);
        screen.feed(format!("\x1b[2J\x1b[1;1H{text}{at}").as_bytes());
        painter.handle_resize(30, 16);

        let (narrow, panel_rows) = small_screen_frame(&mut painter, 30, true);
        painter.paint(narrow.clone(), None).expect("paint");

        let expected = plain(&narrow);
        assert_eq!(expected.len(), 2 + panel_rows);
        assert_eq!(screen_rows(&mut painter, 0, expected.len()), expected);
        let below = screen_rows(&mut painter, expected.len() as u16, 16 - expected.len());
        assert!(below.iter().all(String::is_empty), "{below:?}");
    }

    #[test]
    fn a_shorter_frame_clears_what_the_last_one_left() {
        let mut painter = painter_on(20, 10);
        painter
            .paint(frame_of(20, "one\ntwo\nthree", 3), None)
            .expect("paint");
        painter.paint(frame_of(20, "one", 3), None).expect("paint");
        assert_eq!(screen_rows(&mut painter, 0, 3), vec!["one", "", ""]);
        assert_eq!(painter.stdout.terminal_screen().cursor(), (3, 0));
    }

    #[test]
    fn an_unchanged_row_is_not_written_again() {
        let mut painter = Painter::new(W::capture());
        painter.force_prompt_anchored_for_test(0);
        painter
            .paint(frame_of(20, "prompt> abc\nstatus", 11), None)
            .expect("paint");
        let before = painter.captured_for_test().len();
        painter
            .paint(frame_of(20, "prompt> abc\nstatus!", 11), None)
            .expect("paint");
        let written = String::from_utf8_lossy(&painter.captured_for_test()[before..]).into_owned();
        assert!(
            !written.contains("prompt>"),
            "rewrote an unchanged row: {written:?}"
        );
        assert!(written.contains("status!"));
    }

    #[test]
    fn a_resize_finds_the_frame_by_its_reflow() {
        let mut painter = painter_on(20, 10);
        painter.stdout.terminal_screen().feed(b"output\r\n");
        painter.force_prompt_anchored_for_test(1);
        painter
            .paint(frame_of(20, "prompt> 0123456789ab\nnext", 25), None)
            .expect("paint");
        // A reflowing terminal wraps the 20-column row onto two of 12.
        let screen = painter.stdout.terminal_screen();
        screen.resize(12, 10);
        screen.feed(b"\x1b[2J\x1b[1;1Houtput\r\nprompt> 0123\r\n456789ab\r\nnext");
        painter.handle_resize(12, 10);
        painter.paint(frame_of(12, "p> x", 4), None).expect("paint");
        let rows = screen_rows(&mut painter, 0, 3);
        assert_eq!(rows, vec!["output", "p> x", ""]);
    }

    #[test]
    fn external_messages_land_above_the_next_frame() {
        let mut painter = painter_on(20, 10);
        painter
            .paint(frame_of(20, "> ls\nstatus", 4), None)
            .expect("paint");
        painter
            .print_external_message(vec!["done\n".into()])
            .expect("print");
        painter
            .paint(frame_of(20, "> ls\nstatus", 4), None)
            .expect("paint");
        assert_eq!(
            screen_rows(&mut painter, 0, 3),
            vec!["done", "> ls", "status"]
        );
    }

    #[test]
    fn exit_keeps_the_buffer_and_drops_the_decorations() {
        let mut painter = painter_on(20, 10);
        painter.exit = frame_of(20, "> ls", 4);
        painter
            .paint(frame_of(20, "> ls -la\nstatus\nmenu", 4), None)
            .expect("paint");
        painter.move_cursor_to_end().expect("exit");
        assert_eq!(screen_rows(&mut painter, 0, 3), vec!["> ls", "", ""]);
        assert_eq!(painter.stdout.terminal_screen().cursor(), (0, 1));
    }

    #[test]
    fn an_invalidated_frame_that_did_not_move_is_drawn_over() {
        let mut painter = painter_on(20, 10);
        painter
            .paint(frame_of(20, "> git ch", 8), None)
            .expect("paint");
        painter.invalidate_prompt_start_row();
        painter
            .paint(frame_of(20, "> git ch\nmenu", 8), None)
            .expect("paint");
        assert_eq!(
            screen_rows(&mut painter, 0, 3),
            vec!["> git ch", "menu", ""]
        );
    }

    #[test]
    fn an_invalidated_frame_that_moved_starts_again_below() {
        let mut painter = painter_on(20, 10);
        painter.paint(frame_of(20, "> ls", 4), None).expect("paint");
        painter.invalidate_prompt_start_row();
        // Something else printed and left the cursor elsewhere.
        painter.stdout.terminal_screen().feed(b"\r\nfrom a picker");
        painter.paint(frame_of(20, "> ls", 4), None).expect("paint");
        assert_eq!(
            screen_rows(&mut painter, 0, 3),
            vec!["> ls", "from a picker", "> ls"]
        );
    }

    #[test]
    fn fit_keeps_the_cursor_row_on_screen() {
        // The cursor is after `e`: the rows above it are kept for context.
        let fitted = fit(frame_of(10, "a\nb\nc\nd\ne\nf", 9), 3, 0);
        assert_eq!(fitted.rows, vec!["c", "d", "e"]);
        assert_eq!(fitted.cursor, (1, 2));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(96))]

        /// Whatever sequence of frames is painted, the screen shows the last
        /// one where the painter says it is, nothing below it, and the cursor
        /// in its place.
        #[test]
        fn the_screen_shows_the_last_frame(
            texts in prop::collection::vec(("[a-z😀 \n\t]{0,40}", 0usize..48), 1..6),
            width in 4u16..24,
            output in 0usize..16,
        ) {
            let height = 12;
            let mut painter = Painter::new(W::screen(width, height));
            // Output above the prompt, so frames that outgrow the screen
            // scroll it away.
            painter
                .stdout
                .terminal_screen()
                .feed("out\r\n".repeat(output).as_bytes());
            painter
                .initialize_prompt_position_with_size((width, height), None)
                .expect("initialize");
            let mut last = Frame::default();
            for (text, cursor) in &texts {
                let frame = fit(frame_of(width, text, *cursor), height, 0);
                last = frame.clone();
                painter.paint(frame, None).expect("paint");
            }
            let origin = painter.origin.expect("origin is tracked");
            let expected = plain(&last);
            prop_assert_eq!(screen_rows(&mut painter, origin, expected.len()), expected.clone());
            let below_start = origin + u16::try_from(expected.len()).unwrap_or(0);
            let below = usize::from(height.saturating_sub(below_start));
            prop_assert!(screen_rows(&mut painter, below_start, below).iter().all(String::is_empty));
            let screen = painter.stdout.terminal_screen();
            let (col, row) = screen.cursor();
            prop_assert_eq!((col, row - origin), last.cursor);
            prop_assert!(screen.cursor_visible());
            // Every row of output is either still above the frame or was
            // scrolled into history, never overwritten.
            let kept = screen.rows().iter().take(usize::from(origin)).filter(|r| *r == "out").count();
            prop_assert_eq!(kept + screen.scrolled().min(output), output);
        }
    }
}

/// Painter tests asserting on what reaches the screen, through [`TestScreen`],
/// for what the line painter's screen tests pinned and the frame painter keeps.
#[cfg(test)]
mod screen_tests {
    use super::*;
    use crate::PromptHistorySearch;
    use pretty_assertions::assert_eq;
    use std::borrow::Cow;

    /// A prompt drawing fixed strings.
    #[derive(Default)]
    struct FixedPrompt {
        left: &'static str,
        indicator: &'static str,
        right: &'static str,
        right_on_last_line: bool,
    }

    impl FixedPrompt {
        fn new(left: &'static str, indicator: &'static str) -> Self {
            Self {
                left,
                indicator,
                ..Self::default()
            }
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
            "".into()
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

    /// What one paint draws: the buffer around the cursor, a hint, a status
    /// line, a footer and the rows of a panel, with or without styling.
    #[derive(Default, Clone, Copy)]
    struct Paint<'a> {
        before: &'a str,
        after: &'a str,
        hint: &'a str,
        status: &'a str,
        footer: &'a str,
        panel: &'a [&'a str],
        color: bool,
    }

    impl<'a> Paint<'a> {
        fn line(before: &'a str) -> Self {
            Self {
                before,
                ..Self::default()
            }
        }
    }

    /// A painter on a `width` by `height` screen, its frame starting on the
    /// first row.
    fn painter_on(width: u16, height: u16) -> Painter {
        let mut painter = Painter::new(W::screen(width, height));
        // Pinned rather than read from `TERM`, which differs between a
        // developer's shell and CI.
        painter.term_is_dumb = false;
        painter
            .initialize_prompt_position_with_size((width, height), None)
            .expect("initialize");
        painter
    }

    fn paint(painter: &mut Painter, prompt: &FixedPrompt, paint: Paint) {
        let width = painter.screen_width();
        let lines = PromptLines::new(
            prompt,
            PromptEditMode::Default,
            None,
            paint.before,
            paint.after,
            paint.hint,
        )
        .with_status(paint.status, width, paint.color)
        .with_footer(paint.footer, width, paint.color);
        let mut render = |room: Room| {
            paint
                .panel
                .iter()
                .take(usize::from(room.rows))
                .map(|row| (*row).to_owned())
                .collect()
        };
        let panel: Option<&mut dyn FnMut(Room) -> Vec<String>> = if paint.panel.is_empty() {
            None
        } else {
            Some(&mut render)
        };
        painter
            .repaint_buffer(
                prompt,
                &lines,
                PromptEditMode::Default,
                panel,
                paint.color,
                &None,
            )
            .expect("paint");
    }

    fn rows(painter: &mut Painter) -> Vec<String> {
        painter.stdout.terminal_screen().rows()
    }

    /// Drawing `second` over `first` must leave what `second` leaves on a blank
    /// screen: a paint that no longer erases first has to remove whatever of the
    /// old one it does not cover, or it stays for good.
    fn assert_nothing_left_over(
        size: (u16, u16),
        prompt: &FixedPrompt,
        first: Paint,
        second: Paint,
    ) {
        let mut over = painter_on(size.0, size.1);
        paint(&mut over, prompt, first);
        paint(&mut over, prompt, second);
        let mut blank = painter_on(size.0, size.1);
        paint(&mut blank, prompt, second);

        assert_eq!(rows(&mut over), rows(&mut blank));
        let (over, blank) = (
            over.stdout.terminal_screen(),
            blank.stdout.terminal_screen(),
        );
        assert_eq!(over.cursor(), blank.cursor());
        assert!(over.cursor_visible());
    }

    /// A terminal may draw after any byte of a paint (#1302). Whenever it does,
    /// every cell must hold what it held before `second` or what it holds after:
    /// cut anywhere, the screen shows text that was there or is about to be,
    /// never a blank where both had some.
    ///
    /// The cursor is not part of this. It is hidden for the length of a paint, so
    /// a screen drawn halfway still lacks it.
    fn assert_no_tear(size: (u16, u16), prompt: &FixedPrompt, first: Paint, second: Paint) {
        let mut painter = painter_on(size.0, size.1);
        paint(&mut painter, prompt, first);
        let old = painter.stdout.terminal_screen().cells();
        let start = painter.stdout.captured().len();
        paint(&mut painter, prompt, second);
        let new = painter.stdout.terminal_screen().cells();
        let captured = painter.stdout.captured().to_vec();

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
    fn assert_drawn_in_place(size: (u16, u16), prompt: &FixedPrompt, first: Paint, second: Paint) {
        assert_nothing_left_over(size, prompt, first, second);
        assert_no_tear(size, prompt, first, second);
    }

    #[test]
    fn typing_draws_in_place() {
        let prompt = FixedPrompt::new("> ", "");
        assert_drawn_in_place((20, 6), &prompt, Paint::line("ab"), Paint::line("abc"));
    }

    // The prompt of the recording in #1302: two rows, the buffer on the second.
    #[test]
    fn typing_under_a_two_row_prompt_draws_in_place() {
        let prompt = FixedPrompt::new("⬢ ~\n", "$ ");
        assert_drawn_in_place((20, 6), &prompt, Paint::line("jfa"), Paint::line("jfav"));
    }

    #[test]
    fn a_shorter_line_draws_in_place() {
        let prompt = FixedPrompt::new("> ", "");
        assert_drawn_in_place(
            (20, 6),
            &prompt,
            Paint::line("a longer line"),
            Paint::line("short"),
        );
    }

    #[test]
    fn fewer_lines_draw_in_place() {
        let prompt = FixedPrompt::new("> ", "");
        let second = Paint {
            after: "\ntwo",
            ..Paint::line("one")
        };
        assert_drawn_in_place(
            (20, 8),
            &prompt,
            Paint::line("first\nsecond line\nthird"),
            second,
        );
    }

    #[test]
    fn a_hint_going_away_draws_in_place() {
        let prompt = FixedPrompt::new("> ", "");
        let first = Paint {
            hint: "t status\n--short",
            ..Paint::line("gi")
        };
        assert_drawn_in_place((20, 6), &prompt, first, Paint::line("gix"));
    }

    #[test]
    fn a_closed_panel_draws_in_place() {
        let prompt = FixedPrompt::new("> ", "");
        let first = Paint {
            panel: &["m1", "m2"],
            ..Paint::line("pw")
        };
        assert_drawn_in_place((20, 8), &prompt, first, Paint::line("pwd"));
    }

    #[rstest::rstest]
    #[case::on_the_first_row(false)]
    #[case::on_the_last_row(true)]
    fn a_right_prompt_draws_in_place(#[case] on_last_line: bool) {
        let prompt = FixedPrompt::new("abc\n", "> ").with_right("RIGHT", on_last_line);
        assert_drawn_in_place((20, 6), &prompt, Paint::line("longer"), Paint::line("hi"));
    }

    // The buffer reaching the right prompt hides it, and a shorter one brings it
    // back: its cells change hands between the two.
    #[rstest::rstest]
    #[case::hidden("hi", "0123456789abcd")]
    #[case::shown_again("0123456789abcd", "hi")]
    fn a_right_prompt_hidden_and_shown_draws_in_place(#[case] first: &str, #[case] second: &str) {
        let prompt = FixedPrompt::new("> ", "").with_right("RIGHT", false);
        assert_drawn_in_place((20, 6), &prompt, Paint::line(first), Paint::line(second));
    }

    // Terminals disagree on how wide an ambiguous-width character is, so a row
    // holding one is erased before it is drawn, as is a right prompt of such
    // characters. A line reaching the margin covers its row and is drawn over.
    // Either way nothing of the old paint is left behind.
    #[rstest::rstest]
    #[case::a_line_reaching_the_margin("", "abcdefgh", false)]
    #[case::an_ambiguous_width("", "\u{a7} 1", true)]
    #[case::an_uncertain_right_prompt("\u{e0a0}", "hi", true)]
    fn a_paint_that_is_not_certain_of_its_widths_leaves_nothing_behind(
        #[case] right: &'static str,
        #[case] second: &str,
        #[case] erased_first: bool,
    ) {
        let prompt = FixedPrompt::new("> ", "").with_right(right, false);
        let first = Paint::line("one\ntwo\nthree");
        assert_nothing_left_over((10, 6), &prompt, first, Paint::line(second));

        let mut painter = painter_on(10, 6);
        paint(&mut painter, &prompt, first);
        let start = painter.stdout.captured().len();
        paint(&mut painter, &prompt, Paint::line(second));
        let out = String::from_utf8_lossy(&painter.stdout.captured()[start..]).into_owned();
        assert_eq!(out.contains("\r\x1b[K> "), erased_first, "{out:?}");
    }

    // The status line and the footer follow the buffer directly without a panel,
    // so they are drawn over in place with it, and rows they no longer take are
    // erased.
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
        #[values(false, true)] color: bool,
    ) {
        let prompt = FixedPrompt::new("> ", "");
        let paint = |(before, status, footer)| Paint {
            status,
            footer,
            color,
            ..Paint::line(before)
        };
        assert_drawn_in_place((20, 8), &prompt, paint(first), paint(second));
    }

    /// A paint on its own sends no synchronized-update marker, a buffer taller
    /// than the screen included: a multiplexer redraws the whole pane at each end
    /// marker, which flickered on every keystroke (#1302).
    #[rstest::rstest]
    #[case::small_buffer("abc")]
    #[case::large_buffer("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10")]
    fn a_plain_paint_sends_no_frame_marker(#[case] before: &str) {
        let prompt = FixedPrompt::new("> ", "");
        let mut painter = painter_on(20, 5);
        paint(&mut painter, &prompt, Paint::line(before));
        paint(&mut painter, &prompt, Paint::line(before));
        let out = String::from_utf8_lossy(painter.stdout.captured()).into_owned();
        assert!(!out.contains("\x1b[?2026"), "{out:?}");
    }

    /// The messages and the paint after them show as one frame: the frame the
    /// commit opens is ended by that paint, and only by it.
    #[test]
    fn the_paint_after_an_external_message_ends_its_frame() {
        let prompt = FixedPrompt::new("> ", "");
        let mut painter = painter_on(20, 6);
        paint(&mut painter, &prompt, Paint::line("ls"));
        let start = painter.stdout.captured().len();
        painter
            .print_external_message(vec!["one".into()])
            .expect("print_external_message");
        assert!(painter.frame_open);
        paint(&mut painter, &prompt, Paint::line("ls"));
        assert!(!painter.frame_open);
        let out = String::from_utf8_lossy(&painter.stdout.captured()[start..]).into_owned();
        assert_eq!(out.matches("\x1b[?2026h").count(), 1, "{out:?}");
        assert_eq!(out.matches("\x1b[?2026l").count(), 1, "{out:?}");
        assert!(out.ends_with("\x1b[?2026l"), "{out:?}");
        assert!(!painter.stdout.terminal_screen().frame_open());
        assert_eq!(rows(&mut painter)[..2], ["one", "> ls"]);
    }

    /// The repaint after an external-message commit is what ends the commit's
    /// frame. A write that fails while it draws must not skip that end.
    #[test]
    fn failed_repaint_ends_a_frame_left_open_for_it() {
        let mut painter = Painter::new(W::fail_once_after(30));
        painter.term_is_dumb = false;
        painter.terminal_size = (80, 10);
        painter
            .print_external_message(vec!["one".into()])
            .expect("print_external_message");
        assert!(painter.frame_open);

        let prompt = FixedPrompt::new("> ", "");
        let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, "prompt", "", "");
        assert!(painter
            .repaint_buffer(&prompt, &lines, PromptEditMode::Default, None, false, &None)
            .is_err());
        assert!(painter.stdout.has_failed());
        assert!(
            painter.stdout.captured().ends_with(b"\x1b[?2026l"),
            "{:?}",
            String::from_utf8_lossy(painter.stdout.captured())
        );
        assert!(!painter.frame_open);
    }

    /// What reaches the output when `writes` go through a [`W`] one by one.
    fn written_through(writes: &[&str]) -> String {
        let mut writer = W::capture();
        for write in writes {
            writer.write_all(write.as_bytes()).unwrap();
        }
        String::from_utf8(writer.captured().to_vec()).unwrap()
    }

    #[rstest::rstest]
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

    /// A host line with bare line feeds still starts each of its lines at the
    /// first column.
    #[test]
    fn a_line_printed_outside_a_paint_returns_the_carriage() {
        let mut painter = painter_on(20, 6);
        painter.paint_line("one\ntwo").expect("paint_line");
        assert_eq!(rows(&mut painter)[..3], ["one", "two", ""]);
    }

    // An empty indicator still shares the prompt's last row with the buffer's
    // first line. Counted as no row at all, the line painter started its
    // viewport one row early and scrolled the screen on every paint (#1338).
    #[rstest::rstest]
    #[case::no_indicator("> ", "")]
    #[case::an_indicator("", "> ")]
    fn large_buffer_stays_on_screen_whatever_the_indicator(
        #[case] left: &'static str,
        #[case] indicator: &'static str,
    ) {
        let prompt = FixedPrompt::new(left, indicator);
        let mut painter = painter_on(10, 3);
        paint(&mut painter, &prompt, Paint::line("1\n2\n3\n4\n5"));
        let scrolled_by_first_paint = painter.stdout.terminal_screen().scrolled();
        paint(&mut painter, &prompt, Paint::line("1\n2\n3\n4\n5"));

        let screen = painter.stdout.terminal_screen();
        assert_eq!(screen.scrolled(), scrolled_by_first_paint);
        assert_eq!(screen.rows(), ["3", "4", "5"]);
        assert_eq!(screen.cursor(), (1, 2));
    }

    // A buffer ending in a line break leaves the cursor at the start of the row
    // it opens, a large one too.
    #[rstest::rstest]
    #[case::ends_in_a_newline("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\n")]
    #[case::ends_in_a_crlf("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\r\n")]
    fn large_buffer_ending_in_a_line_break_leaves_the_cursor_at_column_zero(#[case] buffer: &str) {
        let prompt = FixedPrompt::new("> ", "");
        let mut painter = painter_on(20, 5);
        paint(&mut painter, &prompt, Paint::line(buffer));
        let screen = painter.stdout.terminal_screen();
        assert_eq!(screen.cursor(), (0, 4));
        assert_eq!(screen.rows()[3], "l8");
    }

    // A hint that wraps past the bottom of the screen is cut there, and the
    // prompt stays on screen (#1295).
    #[test]
    fn a_wrapped_hint_keeps_the_prompt_visible() {
        let prompt = FixedPrompt::new("prompt", "> ");
        let hint = "long ".repeat(80);
        let mut painter = painter_on(20, 10);
        paint(
            &mut painter,
            &prompt,
            Paint {
                hint: &hint,
                ..Paint::line("{")
            },
        );
        let screen = painter.stdout.terminal_screen();
        assert!(screen.row(0).starts_with("prompt> {"));
        assert_eq!(screen.cursor(), (9, 0));
        assert_eq!(screen.scrolled(), 0);
    }

    #[test]
    fn the_footer_goes_below_the_status_line() {
        let prompt = FixedPrompt::new("> ", "");
        let mut painter = painter_on(20, 6);
        paint(
            &mut painter,
            &prompt,
            Paint {
                status: "status",
                footer: "f1\nf2",
                ..Paint::line("ls")
            },
        );
        assert_eq!(rows(&mut painter), ["> ls", "status", "f1", "f2", "", ""]);
    }

    #[test]
    fn the_footer_is_drawn_without_a_status_line() {
        let prompt = FixedPrompt::new("> ", "");
        let mut painter = painter_on(20, 4);
        paint(
            &mut painter,
            &prompt,
            Paint {
                footer: "footer",
                ..Paint::line("ls")
            },
        );
        assert_eq!(rows(&mut painter), ["> ls", "footer", "", ""]);
    }

    /// One row free below the buffer: the status line keeps it.
    #[test]
    fn the_footer_gives_way_to_the_status_line_first() {
        let prompt = FixedPrompt::new("> ", "");
        let mut painter = painter_on(20, 2);
        paint(
            &mut painter,
            &prompt,
            Paint {
                status: "status",
                footer: "footer",
                ..Paint::line("ls")
            },
        );
        assert_eq!(rows(&mut painter), ["> ls", "status"]);
    }

    /// With the panel open the footer still takes the last rows, under the
    /// panel, and the panel leaves them to it while it keeps rows enough.
    #[test]
    fn the_footer_goes_below_the_panel() {
        let prompt = FixedPrompt::new("> ", "");
        let entries: Vec<String> = (0..20).map(|row| format!("p{row}")).collect();
        let entries: Vec<&str> = entries.iter().map(String::as_str).collect();
        let mut painter = painter_on(20, 10);
        paint(
            &mut painter,
            &prompt,
            Paint {
                status: "status",
                footer: "f1",
                panel: &entries,
                ..Paint::line("ls")
            },
        );
        assert_eq!(
            rows(&mut painter),
            ["> ls", "status", "p0", "p1", "p2", "p3", "p4", "p5", "p6", "f1"]
        );
    }

    /// A panel that would keep fewer rows than it needs takes the footer's.
    #[test]
    fn a_panel_short_of_rows_takes_the_footers() {
        let prompt = FixedPrompt::new("> ", "");
        let entries: Vec<String> = (0..20).map(|row| format!("p{row}")).collect();
        let entries: Vec<&str> = entries.iter().map(String::as_str).collect();
        let mut painter = painter_on(20, 6);
        paint(
            &mut painter,
            &prompt,
            Paint {
                footer: "f1\nf2",
                panel: &entries,
                ..Paint::line("ls")
            },
        );
        assert_eq!(rows(&mut painter), ["> ls", "p0", "p1", "p2", "p3", "p4"]);
    }

    /// A mark left from before a line started costs nothing: measuring the
    /// frame's place for the new line already reflects it.
    #[test]
    fn a_mark_before_the_line_starts_is_already_measured() {
        let mut painter = Painter::new(W::screen(30, 6));
        painter.term_is_dumb = false;
        let signal = painter.terminal_taken_signal();
        signal.took_terminal();
        painter
            .initialize_prompt_position_with_size((30, 6), None)
            .expect("initialize");
        let measured = painter.cursor_queries_for_test();
        paint(&mut painter, &FixedPrompt::new("> ", ""), Paint::line("c"));
        assert_eq!(painter.cursor_queries_for_test(), measured);
    }

    /// A completer that ran a picker scrolled the screen up and put the cursor
    /// back on the line, as `fzf --height` does (#1130). Its mark makes the next
    /// paint ask once where the frame is, and the frame is drawn there, once.
    #[rstest::rstest]
    #[case::marked(true, 1)]
    #[case::unmarked(false, 0)]
    fn a_marked_signal_finds_the_frame_where_the_picker_left_it(
        #[case] marked: bool,
        #[case] queries: usize,
    ) {
        let prompt = FixedPrompt::new("> ", "");
        let mut painter = Painter::new(W::screen(30, 6));
        painter.term_is_dumb = false;
        let signal = painter.terminal_taken_signal();
        painter.host_output_for_test(b"\r\n\r\n\r\n\r\n");
        painter
            .initialize_prompt_position_with_size((30, 6), None)
            .expect("initialize");
        paint(&mut painter, &prompt, Paint::line("c"));
        assert_eq!(painter.origin, Some(4));

        // Three rows of room made at the bottom, the cursor back on the line.
        painter.host_output_for_test(b"\x1b[6;1H\n\n\n\x1b[2;4H");
        if marked {
            signal.took_terminal();
        }
        let before = painter.cursor_queries_for_test();
        paint(&mut painter, &prompt, Paint::line("cr"));

        assert_eq!(painter.cursor_queries_for_test() - before, queries);
        let rows = rows(&mut painter);
        assert_eq!(rows[1], "> cr", "{rows:?}");
        assert_eq!(
            rows.iter().filter(|row| row.starts_with("> ")).count(),
            1,
            "{rows:?}"
        );
        // Only a measurement learns where the frame went.
        assert_eq!(painter.origin, Some(if marked { 1 } else { 4 }));
    }
}
