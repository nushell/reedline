use super::grid::{
    last_mark, same_start, send_the_same, width_of, Cell, Frame, Position, Row, Source,
};
use super::style::CellStyle;
use std::io::{Result, Write};
use std::ops::Range;
use unicode_width::UnicodeWidthChar;

use crossterm::{
    cursor::{MoveDown, MoveTo, MoveToColumn, MoveUp},
    style::Print,
    terminal::{Clear, ClearType},
    QueueableCommand,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Room {
    pub(crate) scroll: u16,
    pub(crate) anchor: u16,
}

/// What it takes to show `visible` rows from screen row `anchor` on a
/// screen `height` rows tall: the rows to scroll first, and the anchor
/// after, moved up by exactly that scroll.
///
/// `visible` is cut to the screen, so the scroll never takes the anchor
/// above row 0 to push blank rows into scrollback.
pub(crate) fn make_room(anchor: u16, visible: u16, height: u16) -> Room {
    // Wider than `u16`: a sum that saturated would scroll too few rows and
    // leave the cursor's below the last one. At most `anchor`, so it fits.
    let below = u32::from(anchor) + u32::from(visible.min(height));
    let scroll = below.saturating_sub(u32::from(height)) as u16;
    let anchor = anchor - scroll;
    Room { scroll, anchor }
}

/// How many rows [`write_frame`] draws of the rows `shown` of `frame` from
/// screen row `anchor` on a screen `height` rows tall: those the frame
/// has, as far as the screen has rows for them.
pub(crate) fn rows_drawn(frame: &Frame, shown: &Range<u16>, anchor: u16, height: u16) -> u16 {
    shown
        .end
        .min(frame.height())
        .saturating_sub(shown.start)
        .min(height.saturating_sub(anchor))
}

/// Where a frame is written: the screen row its first drawn row goes on,
/// and where the terminal's cursor is, if the caller knows.
///
/// With `cursor` the writer reaches every row from the row the cursor is
/// on, see [`Moves`], and `anchor` only says how many rows the screen has
/// room for. Without it every move is to a screen row counted from
/// `anchor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Place {
    /// The screen row of the first row drawn, as far as the caller knows.
    pub(crate) anchor: u16,
    /// The terminal's cursor, its row counted from the first row drawn.
    pub(crate) cursor: Option<Position>,
}

/// What the screen shows from the row a paint starts on: the rows the
/// paint before it drew there, and nothing below them.
///
/// Only the caller knows whether that still holds. It does when nothing
/// has written to the terminal since that paint, the screen has the size
/// it had, and the prompt starts on the row it started on, or on the row
/// the screen was scrolled to since.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OnScreen<'a> {
    /// The frame that paint drew.
    pub(crate) frame: &'a Frame,
    /// The first of its rows that was drawn.
    pub(crate) top: u16,
    /// How many were drawn, see [`rows_drawn`].
    pub(crate) rows: u16,
    /// The semantic marks that may be sent a second time, to tell the
    /// terminal what the cells of a row are when the row that holds the
    /// mark is not written. The mark that starts a prompt is none of them
    /// while it stands for a new prompt.
    pub(crate) resume: &'a [&'a str],
    /// The semantic mark that paint sent last, as [`write_frame`] answered
    /// it: what the terminal takes the next cells for. `None` when it is
    /// not known.
    pub(crate) pen: Option<&'a str>,
}

impl OnScreen<'_> {
    /// The row drawn `offset` rows below the one the paint starts on,
    /// `None` below the rows that were drawn.
    fn row(&self, offset: u16) -> Option<&Row> {
        let drawn = offset < self.rows;
        self.frame
            .rows
            .get(usize::from(self.top) + usize::from(offset))
            .filter(|_| drawn)
    }

    /// Whether the terminal wrapped onto the row `offset` rows below the
    /// one the paint starts on when that paint wrote it, on a screen
    /// `width` columns wide: see [`wraps_onto`].
    fn wrapped_onto(&self, offset: u16, width: u16) -> bool {
        let above = offset.checked_sub(1).and_then(|above| self.row(above));
        match (above, self.row(offset)) {
            (Some(above), Some(row)) => wraps_onto(above, row, width),
            _ => false,
        }
    }
}

/// Draw the rows `shown` of `frame` on the screen, the first of them on
/// the row `at` says, and leave the cursor where the frame puts it.
///
/// `shown` is what [`Frame::viewport`] answers: the frame's other rows are
/// not drawn. Of those rows only what fits between that row and the bottom
/// of the screen is drawn. Making room first, by scrolling, is the
/// caller's job, as are flushing and hiding the cursor while drawing.
///
/// Without `on_screen` nothing is known of what the screen holds, so it
/// is cleared from that row down first, and every row is written onto a
/// blank one. A row starts with a move to its first column, but for a row
/// the text wrapped onto: there the terminal wraps, see [`wraps_onto`],
/// and one cell later the writer moves to where the frame has the cursor.
///
/// A row with an [`Aside`](super::grid::Aside), as the right prompt is one,
/// is not written left to right, see [`write_row_with_asides`].
///
/// Every cell is drawn in the style it holds, see [`Styled`]. The terminal
/// has to be in the default style when this starts, which the reset a
/// paint begins with sees to, and is left in it: at the end of every row
/// before anything of it is erased, so that no background goes into the
/// erased cells, and at the end of an aside. A row thus never depends on
/// what was written for the row above, and one that is the first shown of
/// a taller frame is drawn as it would be below the others.
///
/// With `on_screen`, what the screen shows from that row down, only what
/// differs from it is written, see [`OnScreen`]: of a row the cells from
/// the first one that differs, and of a row with asides the stretches that
/// differ, see [`write_row_with_asides`]. A row is cleared to its end
/// where the one on screen was wider, and the rows below are cleared where
/// the frame on screen drew more of them.
///
/// ```text
/// on screen        the frame        written
/// > echo aaaaa|    > echo aaaaa|    nothing
/// aaa         |    aaab        |    `b`, from a move to its column
/// status      |    status      |    nothing
/// ```
///
/// Rows the terminal wrapped from one onto the next are one line to it,
/// and stay one as long as each wrap is as it was. Where a row of them
/// wraps onto the next that did not, or does not any more, all rows of the
/// line, the old line's and the new one's, are erased first and written
/// again: a wrap is made by writing through it, and ended only by erasing
/// the row it leaves from its first column, which is how tmux has it. And
/// a row written up to the margin takes the first cell of the row below
/// along, through the wrap, since a terminal that keeps the wrap with the
/// last cell of a row loses it when that cell is written.
///
/// What is not written does not send the semantic marks it holds either.
/// The terminal takes every cell for what the last mark it was sent said,
/// see [`Pen`], so cells written after some that were skipped may need it
/// told first what they are.
///
/// Where `at` has the cursor the writer reaches every row by moving up or
/// down from the row it is on, see [`Place`]. A paint of all rows then
/// clears the first row from its first column and the rest from the
/// second: a clear to the end of the screen from the home cell makes tmux
/// keep a copy of the whole screen in its history (`scroll-on-clear`), and
/// the writer does not know whether its first row is the screen's.
///
/// Answers the mark sent last, for the [`OnScreen::pen`] of the next
/// paint, `None` when none was sent and none known before.
pub(crate) fn write_frame(
    frame: &Frame,
    shown: Range<u16>,
    at: Place,
    on_screen: Option<&OnScreen<'_>>,
    width: u16,
    height: u16,
    out: &mut impl Write,
) -> Result<Option<String>> {
    let Place { anchor, cursor } = at;
    let top = shown.start;
    let visible = rows_drawn(frame, &shown, anchor, height);
    let row_at = |i: u16| &frame.rows[usize::from(top + i)];
    // Whether row `i` is written through the wrap the row above leaves,
    // and whether the terminal wrapped onto it when it was written last.
    let wraps = |i: u16| (1..visible).contains(&i) && wraps_onto(row_at(i - 1), row_at(i), width);
    let wrapped = |i: u16| on_screen.is_some_and(|screen| screen.wrapped_onto(i, width));
    let joined = |i: u16| wraps(i) || wrapped(i);

    // The rows erased first: all of them without `on_screen`, and with it
    // the rows of every line one of whose wraps is not as it was, the wrap
    // onto the first row below those drawn included.
    let mut erased = vec![on_screen.is_none(); usize::from(visible)];
    for i in 1..=visible {
        if wraps(i) != wrapped(i) {
            erased[usize::from(i - 1)] = true;
            if let Some(below) = erased.get_mut(usize::from(i)) {
                *below = true;
            }
        }
    }
    for i in 1..visible {
        let at = usize::from(i);
        erased[at] |= erased[at - 1] && joined(i);
    }
    for i in (1..visible).rev() {
        let at = usize::from(i);
        erased[at - 1] |= erased[at] && joined(i);
    }
    let mut moves = Moves {
        anchor,
        relative: cursor.is_some(),
        row: cursor.map(|cursor| cursor.row),
        column: cursor.map(|cursor| cursor.col),
    };
    match on_screen {
        None if anchor < height => {
            moves.to(0, 0, out)?;
            // Never an erase-below from the home cell, which makes tmux's
            // `scroll-on-clear` copy the whole screen into scrollback
            // (#1062): the row is cleared to its end and the erase starts a
            // cell in. Also from a cursor whose row is not known, which may
            // be the first.
            if cursor.is_some() || anchor == 0 {
                out.queue(Clear(ClearType::UntilNewLine))?;
                moves.to(1, 0, out)?;
            }
            out.queue(Clear(ClearType::FromCursorDown))?;
        }
        None => {}
        Some(_) => {
            for i in (0..visible).filter(|i| erased[usize::from(*i)]) {
                moves.to(0, i, out)?;
                out.queue(Clear(ClearType::UntilNewLine))?;
            }
        }
    }

    let blank = Row::default();
    let mut pen = Pen {
        sent: on_screen.and_then(|screen| screen.pen).map(str::to_owned),
        resume: on_screen.map(|screen| screen.resume),
    };
    // Whether the row above was written up to its last cell, which leaves
    // the terminal's wrap pending where the row fills the width.
    let mut pending = false;
    // Whether the row above was written and may have run past the margin,
    // see [`may_run_over`]. Written by screen row, the row below is erased
    // before it is written, which takes what ran onto it along. Moves
    // counted from the cursor would be a row off there, and are not made.
    let mut ran_over = false;
    // Whether row `i` is ended by a line break, see [`Moves::newline`]: one
    // that was erased, and that the row below does not wrap onto. Not the
    // last row, where the break could scroll the screen, and not one that
    // may have run onto the row below.
    let breaks = |i: u16, was_erased: bool, ran_over: bool| {
        was_erased && i + 1 < visible && !wraps(i + 1) && !ran_over
    };
    for i in 0..visible {
        if std::mem::take(&mut ran_over) && !wraps(i) {
            moves.to(0, i, out)?;
            out.queue(Clear(ClearType::UntilNewLine))?;
            erased[usize::from(i)] = true;
        }
        let was_erased = erased[usize::from(i)];
        let row = row_at(i);
        // What the screen shows on this row: nothing where it was erased,
        // and below the rows that were drawn.
        let before = on_screen
            .filter(|_| !was_erased)
            .and_then(|screen| screen.row(i))
            .unwrap_or(&blank);
        let through_wrap = std::mem::take(&mut pending) && wraps(i);
        let above = || frame.mark_above(top + i);

        if !row.asides.is_empty() {
            write_row_with_asides(row, before, above(), &mut pen, (&mut moves, i), width, out)?;
            ran_over = !moves.relative && may_run_over(row, width);
            if breaks(i, was_erased, ran_over) {
                moves.newline(i, out)?;
            }
            continue;
        }

        // The first cell to write: the first that differs, or the mark
        // before it, see `Pen::start`. `None` when the screen shows the
        // row. Over a row with asides all of it is written.
        let plain = Some(before).filter(|before| before.asides.is_empty());
        let from = match plain {
            Some(before) => {
                let same = same_start(&row.cells, &before.cells);
                let shows = same == row.cells.len() && same == before.cells.len();
                let from = settled_start(&row.cells, pen.start(&row.cells, same));
                // No move reaches the column past the last one.
                let from = if row.column_of(from) < width { from } else { 0 };
                (!shows).then_some(from)
            }
            None => Some(0),
        };

        let mut styled = Styled::default();
        // The one cell that goes through the terminal's wrap. From the
        // column after it the row is written from a move again, so a
        // terminal that did not wrap where the frame did gets this one
        // cell wrong and not the row.
        let lead = row.cells.first().filter(|_| through_wrap);
        if let Some(first) = lead {
            styled.put([first]);
            // The wrap takes the cursor down to this row.
            moves.wrote(Some(i));
        }
        let Some(from) = from else {
            if let Some(first) = lead {
                out.queue(Print(styled.take_plain()))?;
                pending = first.width == width;
            }
            if breaks(i, was_erased, false) {
                moves.newline(i, out)?;
                pending = false;
            }
            continue;
        };
        // A mark of a row above that is due is sent ahead of the row, not
        // from a column within it: a terminal may take the place a mark
        // arrives at for where the input starts.
        let from = match from {
            0 => 0,
            from if last_mark(&row.cells[..from]).is_none()
                && pen.due(above(), &row.cells[from..]).is_some() =>
            {
                0
            }
            from => from,
        };
        let from = from.max(usize::from(lead.is_some()));
        let column = row.column_of(from);
        if lead.is_some() {
            out.queue(Print(styled.take()))?;
        }
        if lead.is_none() || column < width {
            moves.to(column, i, out)?;
        }

        let cells = &row.cells[from..];
        pen.tell(last_mark(&row.cells[..from]).or_else(above), cells, out)?;
        styled.put(cells);
        out.queue(Print(styled.take_plain()))?;
        pen.wrote(cells);
        moves.wrote(Some(i));
        ran_over = !moves.relative && may_run_over(row, width);
        // Right of the row the screen is blank already, unless what it
        // showed was wider. A row that fills the width is not cleared to
        // its end: the cursor still sits on its last cell, and the clear
        // would erase it.
        if row.width() < width && plain.is_none_or(|before| before.width() > row.width()) {
            out.queue(Clear(ClearType::UntilNewLine))?;
        }
        pending = !breaks(i, was_erased, ran_over);
        if !pending {
            moves.newline(i, out)?;
        }
    }

    // Below a paint the screen is blank, so there is something to clear
    // only where the one before drew more rows than this one.
    let below = anchor + visible;
    if ran_over && below < height {
        moves.to(0, visible, out)?;
        out.queue(Clear(ClearType::UntilNewLine))?;
    }
    if below < height && on_screen.is_some_and(|screen| screen.rows > visible) {
        moves.to(0, visible, out)?;
        out.queue(Clear(ClearType::FromCursorDown))?;
    }

    moves.to(frame.cursor.col, frame.cursor.row.saturating_sub(top), out)?;
    Ok(pen.sent)
}

/// Where the terminal's cursor is while a frame is written, and how the
/// writer gets it to another row.
///
/// A move to a screen row needs the row the frame starts on, which the
/// painter has from asking the terminal, and which is wrong as soon as the
/// terminal moved its rows without telling. A move up or down needs only
/// the row the cursor is on, counted from the frame's first drawn row, and
/// that the writer knows from its own writing: text never leaves its row
/// but through the one wrap the writer makes on purpose, see
/// [`wraps_onto`].
///
/// ```text
/// cursor on row 1, a write on row 3, column 4
/// by screen row:  ESC[<anchor + 4>;5H     wrong when the anchor is
/// from the row:   ESC[2B ESC[5G           right wherever the frame is
/// ```
///
/// The column is set outright, it does not depend on the row. A move to
/// where the cursor is already is not sent, which only a move tells: how
/// far text took the cursor is the terminal's count of its widths, and
/// the writer does not rely on it for more than the row.
struct Moves {
    /// The screen row the frame's first drawn row is on, as far as the
    /// painter knows.
    anchor: u16,
    /// Whether rows are reached from the row the cursor is on. Otherwise
    /// every move is to a screen row, by `anchor`.
    relative: bool,
    /// The row the cursor is on, counted from the frame's first drawn row.
    /// `None` until the first move of a writer that goes by `anchor`.
    row: Option<u16>,
    /// The column the cursor is on, `None` when it is not known.
    column: Option<u16>,
}

impl Moves {
    /// Put the cursor on `column` of `row`, counted as [`Moves::row`].
    fn to(&mut self, column: u16, row: u16, out: &mut impl Write) -> Result<()> {
        if (self.row, self.column) == (Some(row), Some(column)) {
            return Ok(());
        }
        match self.row.filter(|_| self.relative) {
            None => {
                out.queue(MoveTo(column, self.anchor.saturating_add(row)))?;
            }
            Some(at) => {
                // Neither is sent for no rows: a terminal moves by one then.
                if row > at {
                    out.queue(MoveDown(row - at))?;
                } else if row < at {
                    out.queue(MoveUp(at - row))?;
                }
                if self.column != Some(column) {
                    out.queue(MoveToColumn(column))?;
                }
            }
        }
        self.row = Some(row);
        self.column = Some(column);
        Ok(())
    }

    /// End `row` with a line break, which takes the cursor to the start of
    /// the row below.
    ///
    /// ConPTY remembers of a row that it wrapped, and joins it with the row
    /// below when the window gets wider. An erase does not make it forget,
    /// a line break does.
    fn newline(&mut self, row: u16, out: &mut impl Write) -> Result<()> {
        if self.row != Some(row) {
            self.to(0, row, out)?;
        }
        out.queue(Print("\r\n"))?;
        self.row = Some(row.saturating_add(1));
        self.column = Some(0);
        Ok(())
    }

    /// Take note that text was written, which left the cursor on `row`
    /// and on a column that is not known.
    fn wrote(&mut self, row: Option<u16>) {
        self.row = row.or(self.row);
        self.column = None;
    }
}

/// What the terminal takes the cells it is sent for: the semantic mark it
/// was sent last, as far as the writer knows.
///
/// A paint of all rows sends every mark ahead of the cells it is about.
/// One that skips what the screen shows may skip the mark and write cells
/// after it, and the terminal would take them for what the last mark of
/// the paint before said: after a right prompt drawn on its own, the next
/// grapheme typed would be part of the prompt.
///
/// So the mark sent last is kept from one paint to the next, and before
/// cells are written that it does not hold for, the right one is sent.
/// From where it stands in the row if it is among the cells skipped there,
/// which then are written too, see [`Pen::start`]: a terminal may take the
/// place a mark arrives at for where the input starts, so it is not sent
/// from a column further right as long as that can be helped. Where the
/// mark is on a row above it is sent again ahead of the cells, if
/// [`OnScreen::resume`] has it.
struct Pen<'a> {
    /// The mark sent last, `None` when it is not known.
    sent: Option<String>,
    /// The marks that may be sent again, `None` for a paint of all rows,
    /// which sends each where it stands.
    resume: Option<&'a [&'a str]>,
}

impl Pen<'_> {
    /// The slot to write `cells` from when the screen shows the first
    /// `same` of them: `same`, or the slot of the last mark before it when
    /// that is not the one the terminal was sent last.
    fn start(&self, cells: &[Cell], same: usize) -> usize {
        let mark = cells[..same]
            .iter()
            .rposition(|cell| cell.source == Source::Mark)
            .filter(|slot| self.sent.as_deref() != Some(cells[*slot].grapheme.as_str()));
        match mark {
            Some(slot) if self.resume.is_some() && draws_unmarked(&cells[same..]) => slot,
            _ => same,
        }
    }

    /// Send `said`, the mark that holds for `cells` where a paint of all
    /// rows writes them, unless the terminal was sent it last, `cells`
    /// start with a mark of their own, or it may not be sent again.
    fn tell(&mut self, said: Option<&str>, cells: &[Cell], out: &mut impl Write) -> Result<()> {
        if let Some(mark) = self.due(said, cells) {
            out.queue(Print(mark))?;
            self.sent = Some(mark.to_owned());
        }
        Ok(())
    }

    /// The mark [`Pen::tell`] sends ahead of `cells` for `said`, `None`
    /// where it sends none.
    fn due<'m>(&self, said: Option<&'m str>, cells: &[Cell]) -> Option<&'m str> {
        let resume = self.resume.filter(|_| draws_unmarked(cells));
        said.filter(|mark| self.sent.as_deref() != Some(*mark))
            .filter(|mark| resume.is_some_and(|resume| resume.contains(mark)))
    }

    /// Take note of the marks among `cells`, which were written.
    fn wrote(&mut self, cells: &[Cell]) {
        if let Some(mark) = last_mark(cells) {
            self.sent = Some(mark.to_owned());
        }
    }
}

/// Where to write `cells` from, to write the ones from slot `from` on:
/// `from`, or an earlier grapheme whose width terminals do not agree on.
///
/// The frame places every cell by the widths `unicode-width` gives. Where a
/// terminal draws a grapheme wider, all cells after it on the row are
/// further right than the frame has them, and a cell written there with a
/// move lands on top of whatever is drawn in its place:
///
/// ```text
/// frame:    echo 👪 abc|        a move to the column after `c` ...
/// xterm:    echo 👨👩👧 abc|    ... lands in the middle of the emoji
/// ```
///
/// Written from such a grapheme on, the cells after it follow the
/// terminal's own advance, as they did in a paint of the whole row. The
/// cells before it are where the frame has them, as the first one is.
fn settled_start(cells: &[Cell], from: usize) -> usize {
    cells[..from]
        .iter()
        .position(|cell| width_in_dispute(&cell.grapheme))
        .unwrap_or(from)
}

/// Whether terminals disagree on how wide `grapheme` is drawn: one put
/// together from emoji, where a terminal that does not cluster graphemes
/// (xterm, alacritty, tmux, the Linux console) draws each part on its own
/// while kitty, WezTerm and Ghostty draw one. That is a sequence joined by
/// a zero width joiner, a text character turned emoji by VS16, an emoji
/// with a skin tone, a flag and a keycap.
fn width_in_dispute(grapheme: &str) -> bool {
    grapheme.chars().nth(1).is_some()
        && grapheme.chars().any(|c| {
            matches!(c,
                '\u{200d}' // zero width joiner
                | '\u{fe0f}' // VS16
                | '\u{20e3}' // combining keycap
                | '\u{1f1e6}'..='\u{1f1ff}' // regional indicators
                | '\u{1f3fb}'..='\u{1f3ff}' // skin tones
            )
        })
}

/// Whether a terminal that draws each part of a grapheme of disputed width
/// on its own (see [`width_in_dispute`]) may run `row` past the margin
/// where the frame has it end within it. Such a terminal wraps the rest of
/// the row onto the next one, which moves counted from the cursor do not
/// know of: every row after it would be drawn a row off, paint after
/// paint.
fn may_run_over(row: &Row, width: u16) -> bool {
    let runs_over = |from: u16, cells: &[Cell]| {
        let mut disputed = false;
        let end = cells.iter().fold(u32::from(from), |end, cell| {
            let drawn = if width_in_dispute(&cell.grapheme) {
                disputed = true;
                let apart: usize = cell.grapheme.chars().filter_map(|c| c.width()).sum();
                u32::try_from(apart)
                    .unwrap_or(u32::MAX)
                    .max(u32::from(cell.width))
            } else {
                u32::from(cell.width)
            };
            end.saturating_add(drawn)
        });
        disputed && end > u32::from(width)
    };
    runs_over(0, &row.cells)
        || row
            .asides
            .iter()
            .any(|aside| runs_over(aside.column, &aside.cells))
}

/// Whether any of the rows `shown` of `frame` [`may_run_over`].
pub(crate) fn any_may_run_over(frame: &Frame, shown: &Range<u16>, width: u16) -> bool {
    let rows = usize::from(shown.start)..usize::from(shown.end);
    frame
        .rows
        .get(rows)
        .is_some_and(|rows| rows.iter().any(|row| may_run_over(row, width)))
}

/// Whether `cells` draw something before the first mark among them.
fn draws_unmarked(cells: &[Cell]) -> bool {
    cells
        .iter()
        .find(|cell| cell.width > 0 || cell.source == Source::Mark)
        .is_some_and(|cell| cell.source != Source::Mark)
}

/// Whether `row` can be reached by the terminal's own wrap from `above`,
/// the row drawn right before it on a screen `width` columns wide.
///
/// A terminal knows two rows as one line only when it wrapped from one to
/// the other itself. It joins them again when the window gets wider, and
/// hands them out as one line when they are copied. A row started with a
/// move is a line of its own to it, however full the row above is.
///
/// So where the text of `above` goes on on `row`, see [`Row::wrapped`],
/// the writer starts `row` with no move, and its first cell lands there
/// by the wrap `above` left pending. That needs `above` to leave one:
///
/// - It fills the width. A row a wide grapheme did not fit on is a column
///   short and stays a line of its own: a terminal wraps the grapheme off
///   it, but whether it then takes the rows for one line differs from one
///   terminal to the next, and tmux does not.
/// - Nothing follows its last grapheme that could end the pending wrap. A
///   style and a semantic mark do not, another escape kept as a cell may.
/// - Neither row has an [`Aside`](super::grid::Aside), which is written
///   from moves.
fn wraps_onto(above: &Row, row: &Row, width: u16) -> bool {
    let draws_first = row.cells.first().is_some_and(|cell| cell.width > 0);
    let leaves_wrap = above
        .cells
        .iter()
        .rev()
        .take_while(|cell| cell.width == 0)
        .all(|cell| cell.source != Source::Escape);
    row.wrapped
        && draws_first
        && leaves_wrap
        && above.width() == width
        && above.asides.is_empty()
        && row.asides.is_empty()
}

/// The column after the last cell of `row` that shows: where a terminal
/// takes the line to end when it lays it out again. Blanks in no style at
/// the end are left out, as an erased cell is. Terminals differ on blanks
/// that were written, and a row taken for shorter than it is leaves a row
/// behind above the prompt, where one taken for longer has the prompt
/// drawn over the output above it.
fn extent_of(row: &Row) -> u16 {
    let end_of = |from: u16, cells: &[Cell]| {
        let shows = |cell: &Cell| {
            cell.width > 0
                && (cell.style != CellStyle::default()
                    || !cell.grapheme.trim_matches(' ').is_empty())
        };
        let kept = cells.iter().rposition(shows).map_or(0, |last| last + 1);
        match kept {
            0 => 0,
            kept => from.saturating_add(width_of(&cells[..kept])),
        }
    };
    row.asides
        .iter()
        .map(|aside| end_of(aside.column, &aside.cells))
        .fold(end_of(0, &row.cells), u16::max)
}

/// How many rows below the first row drawn the cursor is once a terminal
/// has laid a frame out again for `new_width` columns, as terminals do on
/// their own when the window is resized: the reflow.
///
/// The frame is the one on screen, drawn `width` columns wide: `rows` of
/// its rows from `shown.start`, the cursor left at `cursor`, its row
/// counted from the first one drawn. A terminal lays out lines, not rows.
/// Rows it wrapped itself are one line, see [`wraps_onto`], which it cuts
/// again at the new width, and every other row is a line of its own, which
/// takes more rows where it is wider than the screen now. The cursor stays
/// on the cell it was on.
///
/// A terminal that does not reflow leaves the cursor where it was, which
/// this cannot tell. Where terminals differ the count is the lower one,
/// see [`extent_of`]. It is also a row short per row a wide grapheme does
/// not fit the end of, which a terminal wraps a column early: the line is
/// counted by its columns alone.
pub(crate) fn rows_above_cursor_after_reflow(
    frame: &Frame,
    shown: &Range<u16>,
    rows: u16,
    cursor: Position,
    width: u16,
    new_width: u16,
) -> u16 {
    // At the width it was drawn for nothing is laid out again.
    if new_width == 0 || new_width == width {
        return cursor.row;
    }
    let start = usize::from(shown.start).min(frame.rows.len());
    let end = start
        .saturating_add(usize::from(rows))
        .min(frame.rows.len());
    let drawn = &frame.rows[start..end];
    let (columns, new_width) = (u32::from(width), u32::from(new_width));
    let cursor_row = usize::from(cursor.row);
    let mut above = 0u32;
    let mut first = 0;
    while first < drawn.len() {
        // The rows of one line: this row and those the terminal wrapped
        // onto from it.
        let mut end = first + 1;
        while end < drawn.len() && wraps_onto(&drawn[end - 1], &drawn[end], width) {
            end += 1;
        }
        let full_rows = (end - first - 1) as u32;
        let extent = full_rows * columns + u32::from(extent_of(&drawn[end - 1]));
        if (first..end).contains(&cursor_row) {
            let before = (cursor_row - first) as u32 * columns + u32::from(cursor.col);
            // The cells up to the cursor are part of its line, blanks and
            // all: it is on a row only because they were written. At the
            // end of a line that fills its last row the cursor is on that
            // row, not on one after it.
            let line_rows = extent.max(before).div_ceil(new_width).max(1);
            above += (before / new_width).min(line_rows - 1);
            break;
        }
        above += extent.div_ceil(new_width).max(1);
        first = end;
    }
    u16::try_from(above).unwrap_or(u16::MAX)
}

/// Draw `row`, which has asides, on a screen `width` columns wide. `at` is
/// the writer's cursor and the row to draw on, counted as [`Moves::row`].
///
/// The row is written in the stretches it shows as, see [`Row::shown`],
/// each from a move to its own column unless the cursor is there already.
/// What an aside covers is not written at all.
///
/// ```text
/// > ls -l            12:00        prompt, right prompt, buffer
/// 1 1 3 3 3   gap    2 2 2 2 2    the order written
/// ```
///
/// The row's own cells go out in their order, and an aside before the
/// first of them it is not after, see `Aside::after`. For the right
/// prompt that is between the prompt and the buffer, which the semantic
/// marks need: the mark that the input starts has to follow all of the
/// prompt, and reach the terminal with the cursor on the buffer's first
/// column. A sub-frame is written after all of the row's own cells.
///
/// A move changes no style, so a style the row's own cells are in holds
/// across one, and is ended only by the first cell drawn in another. An
/// aside ends in the default style.
///
/// What no stretch covers is erased last, in the default style: a gap by
/// as many cells as it has (`ECH`), since clearing to the end of the row
/// would take along what is written right of it, and the rest of the row
/// from the last column covered.
///
/// With `before`, the row the screen shows here, a stretch the screen
/// shows on the same column is not written, and one of the row's own
/// cells is written from the first cell that differs. With a right prompt
/// that leaves the prompt and the right prompt alone when a grapheme is
/// typed. Only what the row before covered is erased, which is nothing
/// of a row that was erased or never drawn.
///
/// `above` is the mark the rows above leave, see [`Frame::mark_above`].
fn write_row_with_asides(
    row: &Row,
    before: &Row,
    above: Option<&str>,
    pen: &mut Pen<'_>,
    at: (&mut Moves, u16),
    width: u16,
    out: &mut impl Write,
) -> Result<()> {
    let (moves, screen_row) = at;
    let mut stretches = row.shown();
    // An aside before the row's own cells it is not after, in the order
    // the asides were put. Stable, so the stretches of one stay in order.
    stretches.sort_by_key(|stretch| match stretch.aside {
        Some(index) => (row.asides[index].after, 0, index),
        None => (stretch.slot, 1, 0),
    });

    let mut styled = Styled::default();
    // Whether a stretch was written.
    let mut wrote = false;
    // The stretches the screen shows on this row.
    let before = before.shown();
    for stretch in &stretches {
        let on_screen = || {
            let shown = before.iter();
            shown.filter(|shown| shown.column == stretch.column)
        };
        if on_screen().any(|shown| send_the_same(&shown.cells, &stretch.cells)) {
            continue;
        }
        let same = on_screen()
            .find(|shown| shown.aside.is_none() && stretch.aside.is_none())
            .map_or(0, |shown| same_start(&stretch.cells, &shown.cells));
        let column_of = |slot: usize| {
            stretch
                .column
                .saturating_add(width_of(&stretch.cells[..slot]))
        };
        let from = Some(settled_start(
            &stretch.cells,
            pen.start(&stretch.cells, same),
        ))
        .filter(|from| column_of(*from) < width)
        .unwrap_or(0);
        moves.to(column_of(from), screen_row, out)?;

        // The row's own cells written before this stretch, as far as they
        // are not its own.
        let ahead = match stretch.aside {
            Some(index) => row.asides[index].after,
            None => stretch.slot,
        };
        let said = last_mark(&stretch.cells[..from])
            .or_else(|| last_mark(&row.cells[..ahead.min(row.cells.len())]))
            .or(above);
        let cells = &stretch.cells[from..];
        pen.tell(said, cells, out)?;
        styled.put(cells);
        out.queue(Print(match stretch.aside {
            Some(_) => styled.take_plain(),
            None => styled.take(),
        }))?;
        pen.wrote(cells);
        moves.column = Some(stretch.end()).filter(|end| *end < width);
        wrote = true;
    }
    out.queue(Print(styled.take_plain()))?;

    // What is covered, from the left, and the columns between. Those are
    // blank already where the row before covered none of them.
    let was_covered = |from: u16, to: u16| {
        before
            .iter()
            .any(|stretch| stretch.column < to && stretch.end() > from)
    };
    let mut covered: Vec<(u16, u16)> = stretches
        .iter()
        .map(|stretch| (stretch.column, stretch.end()))
        .filter(|(start, end)| start < end)
        .collect();
    covered.sort_unstable();
    let mut reached = 0;
    for (start, end) in covered {
        if start > reached && was_covered(reached, start) {
            moves.to(reached, screen_row, out)?;
            out.queue(Print(format!("\x1b[{}X", start - reached)))?;
        }
        reached = reached.max(end);
    }
    if reached < width && was_covered(reached, width) {
        moves.to(reached, screen_row, out)?;
        out.queue(Clear(ClearType::UntilNewLine))?;
    }
    // One stretch follows another on the column the first ended on. Past
    // the row that column is not relied on, see `Moves`.
    if wrote {
        moves.wrote(None);
    }
    Ok(())
}

/// What a run of cells sends to the terminal, built up a cell at a time:
/// each cell after the change from the style the terminal draws in to the
/// cell's own, see [`CellStyle::write_change_to`].
///
/// ```text
/// cells:  a (plain)   b (red)    c (red)   d (bold)       e (plain)
/// sent:   a           ESC[31m b  c         ESC[0m ESC[1m d  ESC[0m e
/// ```
///
/// A cell that sends nothing, as the cell of a newline, changes no style.
/// Starts with the terminal in the default style.
#[derive(Default)]
struct Styled {
    /// What is sent, as far as it has not been taken.
    text: String,
    /// The style the terminal draws in after `text`.
    drawn: CellStyle,
}

impl Styled {
    /// Add `cells`, one after the other.
    fn put<'a>(&mut self, cells: impl IntoIterator<Item = &'a Cell>) {
        for cell in cells {
            if cell.grapheme.is_empty() {
                continue;
            }
            if self.drawn != cell.style {
                self.drawn.write_change_to(&cell.style, &mut self.text);
                self.drawn = cell.style.clone();
            }
            self.text.push_str(&cell.grapheme);
        }
    }

    /// What was added since the last take, with the terminal left in the
    /// style of the last cell: for what goes on after a move.
    fn take(&mut self) -> String {
        std::mem::take(&mut self.text)
    }

    /// As [`Styled::take`], with the terminal back in the default style
    /// after it: for the end of a row or of an aside.
    fn take_plain(&mut self) -> String {
        let plain = CellStyle::default();
        self.drawn.write_change_to(&plain, &mut self.text);
        self.drawn = plain;
        self.take()
    }
}

/// What `cells` send to a terminal in the default style, one after the
/// other, each in its style, and the terminal back in the default after.
pub(super) fn text_of<'a>(cells: impl IntoIterator<Item = &'a Cell>) -> String {
    let mut styled = Styled::default();
    styled.put(cells);
    styled.take_plain()
}
