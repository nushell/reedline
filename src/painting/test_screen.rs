//! A virtual terminal for painting tests.
//!
//! [`W::capture`](super::W::capture) records the bytes the painter emits, but
//! asserting on escape sequences says nothing about what reaches the screen,
//! and the painter's own layout math cannot serve as the oracle for itself.
//! This feeds those bytes through an independent terminal emulator, so a test
//! can assert on rows, the cursor and scrolling instead.
//!
//! Where real terminals disagree, `vt100` is just one opinion: it keeps a
//! deferred wrap across DECSC/DECRC, and it wraps a wide grapheme early when
//! one column is left (tmux's behavior). A test should assert that the painter
//! stays out of such a case, not on how this emulator resolves it.
//!
//! Tests talk to [`TestScreen`] rather than to `vt100` directly, so the
//! emulator can be swapped by changing this file alone.
//!
//! [`W::screen`](super::W::screen) also answers the painter's cursor queries
//! from one of these, fed only what the painter has flushed, as a terminal
//! behind a buffered writer sees it.

/// Rows kept above the screen; far more than any test scrolls, so
/// [`TestScreen::scrolled`] never undercounts.
const SCROLLBACK: usize = 1000;

/// Mode 2026, synchronized update. `vt100` ignores it, so [`TestScreen`]
/// tracks it itself.
const BEGIN_FRAME: &[u8] = b"\x1b[?2026h";
const END_FRAME: &[u8] = b"\x1b[?2026l";

pub(crate) struct TestScreen {
    parser: vt100::Parser,
    /// How much of the painter's capture has been fed already, so
    /// [`TestScreen::sync`] can be called after every paint.
    consumed: usize,
    /// Whether the bytes fed so far leave a synchronized update open.
    frame_open: bool,
}

impl TestScreen {
    pub(crate) fn new(width: u16, height: u16) -> Self {
        let width = std::num::NonZero::new(width).unwrap();
        let height = std::num::NonZero::new(height).unwrap();
        Self {
            parser: vt100::Parser::new(height, width, SCROLLBACK),
            consumed: 0,
            frame_open: false,
        }
    }

    /// Give the screen another size, as a window that is resized. Nothing
    /// is laid out again as a terminal would: a test feeds what a reflow
    /// leaves.
    pub(crate) fn resize(&mut self, width: u16, height: u16) {
        let width = std::num::NonZero::new(width).unwrap();
        let height = std::num::NonZero::new(height).unwrap();
        self.parser.screen_mut().set_size(height, width);
    }

    /// Feed bytes that did not come from the painter, such as output a host
    /// printed before the prompt.
    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        self.process(bytes);
    }

    /// Feed whatever `captured` holds beyond what was fed last time. Pass the
    /// whole of [`W::captured`](super::W::captured) after each paint.
    pub(crate) fn sync(&mut self, captured: &[u8]) {
        let consumed = std::mem::replace(&mut self.consumed, captured.len());
        self.process(&captured[consumed..]);
    }

    fn process(&mut self, bytes: &[u8]) {
        let last = |marker: &[u8]| bytes.windows(marker.len()).rposition(|w| w == marker);
        match (last(BEGIN_FRAME), last(END_FRAME)) {
            (Some(begin), Some(end)) => self.frame_open = begin > end,
            (Some(_), None) => self.frame_open = true,
            (None, Some(_)) => self.frame_open = false,
            (None, None) => {}
        }
        self.parser.process(bytes);
    }

    /// Whether a synchronized update is open: a terminal that honors it shows
    /// nothing fed since, and Alacritty and Rio also hold back their input,
    /// so a cursor query goes unanswered until their timeout.
    pub(crate) fn frame_open(&self) -> bool {
        self.frame_open
    }

    /// The text on `row`, trailing blanks trimmed.
    pub(crate) fn row(&self, row: u16) -> String {
        self.rows()
            .into_iter()
            .nth(row.into())
            .unwrap_or_else(|| panic!("row {row} is off the screen"))
    }

    /// Every visible row, trailing blanks trimmed.
    pub(crate) fn rows(&self) -> Vec<String> {
        let (_, width) = self.parser.screen().size();
        self.parser
            .screen()
            .rows(0, width.get())
            .map(|row| row.trim_end().to_owned())
            .collect()
    }

    /// What every cell holds, by row and then column, blanks as empty
    /// strings. Unlike [`TestScreen::rows`] this keeps the columns apart, so
    /// two screens can be compared cell by cell.
    pub(crate) fn cells(&self) -> Vec<Vec<String>> {
        let screen = self.parser.screen();
        let (height, width) = screen.size();
        (0..height.get())
            .map(|row| {
                (0..width.get())
                    .map(|col| {
                        screen
                            .cell(row, col)
                            .map(|cell| cell.contents().trim().to_owned())
                            .unwrap_or_default()
                    })
                    .collect()
            })
            .collect()
    }

    /// Every visible row with the style its cells are drawn in: the text of
    /// the row, and a tag in braces wherever the style changes.
    ///
    /// ```text
    /// {green}~ {cyan}> {}ls {bold red on white}-l
    /// ```
    ///
    /// A row starts in the default style, which is the empty tag `{}`
    /// anywhere else. A tag names the attributes first (`bold`, `dim`,
    /// `italic`, `underline`, `inverse`), then the foreground, then `on` and
    /// the background. The 16 colors go by name, the other indexed ones by
    /// number, and RGB as `#rrggbb`.
    ///
    /// A cell that was erased, or never written, shows as a blank with its
    /// background alone: that is all a terminal keeps of the style an erase
    /// was sent in. A blank that was written keeps its whole style, as any
    /// other grapheme. Blanks in the default style at the end of a row are
    /// trimmed, so a row that ends in blanks of another style shows them,
    /// which is how a color carried into the rest of a row is seen.
    pub(crate) fn styled_rows(&self) -> Vec<String> {
        let screen = self.parser.screen();
        let (height, width) = screen.size();
        (0..height.get())
            .map(|row| {
                let mut cells: Vec<(&str, String)> = (0..width.get())
                    .filter_map(|col| screen.cell(row, col))
                    .filter(|cell| !cell.is_wide_continuation())
                    .map(|cell| match cell.contents() {
                        "" => (" ", style_tag(cell, false)),
                        text => (text, style_tag(cell, true)),
                    })
                    .collect();
                while cells
                    .last()
                    .is_some_and(|(text, style)| text.trim().is_empty() && style.is_empty())
                {
                    cells.pop();
                }
                let mut line = String::new();
                let mut current = String::new();
                for (text, style) in cells {
                    if style != current {
                        line.push_str(&format!("{{{style}}}"));
                        current = style;
                    }
                    line.push_str(text);
                }
                line
            })
            .collect()
    }

    /// For every visible row, whether the terminal wrapped off it onto the
    /// row below itself. Only then does a terminal know the two as one
    /// line, which it joins again when the window gets wider and copies
    /// without a break. No row's text shows it: a row started with a move
    /// reads the same.
    pub(crate) fn wrapped_rows(&self) -> Vec<bool> {
        let screen = self.parser.screen();
        let (height, _) = screen.size();
        (0..height.get())
            .map(|row| screen.row_wrapped(row))
            .collect()
    }

    /// Where the cursor is, as `(column, row)` like the painter and crossterm
    /// count it. The column equals the screen width while a wrap is pending.
    pub(crate) fn cursor(&self) -> (u16, u16) {
        let (row, column) = self.parser.screen().cursor_position();
        (column, row)
    }

    /// The cursor as a terminal reports it to a position query: a pending
    /// wrap reads as the last column, since the report has no column past it.
    pub(crate) fn reported_cursor(&self) -> (u16, u16) {
        let (_, width) = self.parser.screen().size();
        let (column, row) = self.cursor();
        (column.min(width.get() - 1), row)
    }

    /// The rows pushed off the top into scrollback, oldest first, trailing
    /// blanks trimmed.
    pub(crate) fn scrollback_rows(&mut self) -> Vec<String> {
        let total = self.scrolled();
        let (_, width) = self.parser.screen().size();
        let screen = self.parser.screen_mut();
        // With the view `offset` rows up, its top row is the one `offset`
        // rows above the screen.
        let rows = (1..=total)
            .rev()
            .map(|offset| {
                screen.set_scrollback(offset);
                screen
                    .rows(0, width.get())
                    .next()
                    .unwrap_or_default()
                    .trim_end()
                    .to_owned()
            })
            .collect();
        screen.set_scrollback(0);
        rows
    }

    pub(crate) fn cursor_visible(&self) -> bool {
        !self.parser.screen().hide_cursor()
    }

    /// Rows pushed off the top into scrollback since the screen was created.
    pub(crate) fn scrolled(&mut self) -> usize {
        let screen = self.parser.screen_mut();
        // `vt100` only exposes the scrollback length through the view offset,
        // which it clamps to the rows it holds.
        screen.set_scrollback(usize::MAX);
        let rows = screen.scrollback();
        screen.set_scrollback(0);
        rows
    }
}

/// The style of `cell` as [`TestScreen::styled_rows`] writes it, empty for
/// the default style. Of a cell that is not `written` only the background.
fn style_tag(cell: &vt100::Cell, written: bool) -> String {
    let color = |color: vt100::Color| match color {
        vt100::Color::Default => None,
        vt100::Color::Idx(index) => Some(match index {
            0 => "black".to_owned(),
            1 => "red".to_owned(),
            2 => "green".to_owned(),
            3 => "yellow".to_owned(),
            4 => "blue".to_owned(),
            5 => "purple".to_owned(),
            6 => "cyan".to_owned(),
            7 => "white".to_owned(),
            8 => "bright_black".to_owned(),
            9 => "bright_red".to_owned(),
            10 => "bright_green".to_owned(),
            11 => "bright_yellow".to_owned(),
            12 => "bright_blue".to_owned(),
            13 => "bright_purple".to_owned(),
            14 => "bright_cyan".to_owned(),
            15 => "bright_white".to_owned(),
            other => other.to_string(),
        }),
        vt100::Color::Rgb(r, g, b) => Some(format!("#{r:02x}{g:02x}{b:02x}")),
    };
    let mut words = Vec::new();
    if written {
        let attributes = [
            (cell.bold(), "bold"),
            (cell.dim(), "dim"),
            (cell.italic(), "italic"),
            (cell.underline(), "underline"),
            (cell.inverse(), "inverse"),
        ];
        words.extend(
            attributes
                .into_iter()
                .filter(|(set, _)| *set)
                .map(|(_, name)| name.to_owned()),
        );
        words.extend(color(cell.fgcolor()));
    }
    if let Some(background) = color(cell.bgcolor()) {
        words.push(format!("on {background}"));
    }
    words.join(" ")
}

/// The semantic prompt markers in `bytes`, in the order a terminal gets
/// them, each with the text written after it up to the next one.
///
/// `vt100` drops OSC 133 and 633, so no screen shows where a paint put
/// them, and a test of the markers has to read the bytes. This reads them
/// as a terminal would care: which marker, and which text it is the last
/// marker before. A marker is named by what its sequence holds, as in
/// `133;A;k=i`. The text is what is drawn, without the other escape
/// sequences and without line breaks: the two painters move the cursor in
/// different ways to draw the same thing.
///
/// Text ahead of the first marker comes first, under an empty name.
pub(crate) fn semantic_marks(bytes: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(bytes);
    let mut marks = vec![(String::new(), String::new())];
    let mut rest = &*text;
    while let Some(first) = rest.chars().next() {
        if first != '\x1b' {
            if !matches!(first, '\r' | '\n') {
                if let Some((_, drawn)) = marks.last_mut() {
                    drawn.push(first);
                }
            }
            rest = &rest[first.len_utf8()..];
            continue;
        }
        let sequence = &rest[1..];
        let len = if let Some(payload) = sequence.strip_prefix(']') {
            // An OSC ends in ST or in BEL.
            let (end, terminator) = [("\x1b\\", 2), ("\x07", 1)]
                .into_iter()
                .filter_map(|(ends_in, len)| Some((payload.find(ends_in)?, len)))
                .min()
                .unwrap_or((payload.len(), 0));
            let payload = &payload[..end];
            if payload.starts_with("133;") || payload.starts_with("633;") {
                marks.push((payload.to_owned(), String::new()));
            }
            1 + end + terminator
        } else if let Some(parameters) = sequence.strip_prefix('[') {
            // A CSI ends in its first byte from `@` to `~`.
            let end = parameters
                .find(|c: char| ('\x40'..='\x7e').contains(&c))
                .map_or(parameters.len(), |end| end + 1);
            1 + end
        } else {
            // Any other escape is two bytes: `ESC 7`, `ESC 8`.
            sequence.chars().next().map_or(0, char::len_utf8)
        };
        rest = &sequence[len..];
    }
    if marks.first().is_some_and(|(_, drawn)| drawn.is_empty()) {
        marks.remove(0);
    }
    marks
}

/// `marks`, as [`semantic_marks`] read them from one painter, with the
/// `redraw=0` taken off the OSC 133 prompt starts, so the frame painter's
/// compare equal to the streaming painter's.
///
/// Only the frame painter sends it, see
/// [`SemanticPromptMarkers::reflowed_prompt_start`](crate::SemanticPromptMarkers::reflowed_prompt_start).
/// So every OSC 133 prompt start must carry it when `frames` is set, and
/// none when it is not.
pub(crate) fn without_redraw(
    mut marks: Vec<(String, String)>,
    frames: bool,
) -> Vec<(String, String)> {
    for (mark, _) in marks
        .iter_mut()
        .filter(|(mark, _)| mark.starts_with("133;A"))
    {
        match mark.strip_suffix(";redraw=0") {
            Some(plain) if frames => *mark = plain.to_owned(),
            None if !frames => {}
            _ => panic!("frames: {frames}, a prompt start of {mark:?}"),
        }
    }
    marks
}

#[cfg(test)]
mod tests {
    use super::{semantic_marks, TestScreen};
    use pretty_assertions::assert_eq;

    /// What a 12 by 2 screen shows of `bytes`, styles included.
    fn styled(bytes: &str) -> Vec<String> {
        let mut screen = TestScreen::new(12, 2);
        screen.feed(bytes.as_bytes());
        screen.styled_rows()
    }

    #[test]
    fn a_tag_stands_wherever_the_style_changes() {
        assert_eq!(
            styled("\x1b[32m~ \x1b[36m> \x1b[0mls \x1b[1;31;47m-l\x1b[0m\r\nplain"),
            ["{green}~ {cyan}> {}ls {bold red on white}-l", "plain"]
        );
    }

    #[test]
    fn a_tag_names_the_attributes_then_the_colors() {
        assert_eq!(
            styled("\x1b[2;3;4;7;94ma\x1b[0;38;5;208mb\x1b[0;48;2;255;136;0mc"),
            [
                "{dim italic underline inverse bright_blue}a{208}b{on #ff8800}c",
                ""
            ]
        );
    }

    #[test]
    fn a_wide_grapheme_is_one_cell_and_a_style_runs_on_over_a_row_break() {
        assert_eq!(styled("\x1b[31mあb\r\nc\x1b[0m"), ["{red}あb", "{red}c"]);
    }

    /// The blanks a clear leaves keep the background it was sent in and
    /// nothing else of the style, where blanks that were written keep all.
    #[test]
    fn an_erased_cell_keeps_only_its_background() {
        assert_eq!(
            styled("\x1b[1;31;44mab\x1b[K\x1b[0m\r\n\x1b[1;31mcd  \x1b[K\x1b[0m"),
            ["{bold red on blue}ab{on blue}          ", "{bold red}cd  "]
        );
    }

    #[test]
    fn blanks_in_the_default_style_are_trimmed_from_the_end_of_a_row() {
        assert_eq!(styled("ab  \x1b[31m\x1b[0m  "), ["ab", ""]);
    }

    fn marks(bytes: &str) -> Vec<(String, String)> {
        semantic_marks(bytes.as_bytes())
    }

    fn pair(mark: &str, text: &str) -> (String, String) {
        (mark.to_owned(), text.to_owned())
    }

    #[test]
    fn each_marker_comes_with_the_text_after_it() {
        assert_eq!(
            marks("\x1b]133;A;k=i\x1b\\> \x1b]133;B\x1b\\ls"),
            [pair("133;A;k=i", "> "), pair("133;B", "ls")]
        );
    }

    #[test]
    fn other_escapes_and_line_breaks_are_no_text() {
        assert_eq!(
            marks("\x1b[0m\x1b[?25l\x1b[2;1H\x1b]633;A\x07\x1b[31m>\x1b[0m \x1b7\x1b[1;9HR\x1b8\r\nあ"),
            [pair("633;A", "> Rあ")]
        );
    }

    #[test]
    fn text_before_the_first_marker_has_no_name_and_other_osc_is_skipped() {
        assert_eq!(
            marks("out\x1b]0;title\x07\x1b]133;B\x1b\\"),
            [pair("", "out"), pair("133;B", "")]
        );
        assert_eq!(marks(""), []);
    }
}
