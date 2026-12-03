use super::grid::{Cell, Frame, Row, Source};
use super::style::CellStyle;
use std::io::{Result, Write};
use std::ops::Range;

use crossterm::{
    cursor::MoveTo,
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
    let scroll = anchor
        .saturating_add(visible.min(height))
        .saturating_sub(height);
    let anchor = anchor - scroll;
    Room { scroll, anchor }
}

/// Draw the rows `shown` of `frame` on the screen, the first of them on
/// screen row `anchor`, and leave the cursor where the frame puts it.
///
/// `shown` is what [`Frame::viewport`] answers: the frame's other rows are
/// not drawn. Of those rows only what fits between `anchor` and the bottom
/// of the screen is drawn, and the rows below are cleared. Making room
/// first, by scrolling, is the caller's job, as are flushing and hiding
/// the cursor while drawing.
/// A row that fills the width is not cleared to its end: the terminal's
/// cursor still sits on its last cell, and the clear would erase it.
///
/// Every row starts with a move to its first column, but for a row the
/// text wrapped onto: there the terminal wraps, see [`wraps_onto`], and
/// one cell later the writer moves to where the frame has the cursor.
///
/// A row with an [`Aside`](super::grid::Aside), as the right prompt is one,
/// is not written left to right, see [`write_row_with_asides`].
///
/// Every cell is drawn in the style it holds, see [`Styled`]. The terminal
/// has to be in the default style when this starts, which the reset a
/// paint begins with sees to, and is left in it: at the end of every row
/// before the row is cleared or its gap erased, so that no background
/// goes into the cleared cells, and at the end of an aside. A row thus
/// never depends on what was written for the row above, and one that is
/// the first shown of a taller frame is drawn as it would be below the
/// others.
pub(crate) fn write_frame(
    frame: &Frame,
    shown: Range<u16>,
    anchor: u16,
    width: u16,
    height: u16,
    out: &mut impl Write,
) -> Result<()> {
    let top = shown.start;
    let visible = shown
        .end
        .min(frame.height())
        .saturating_sub(top)
        .min(height.saturating_sub(anchor));

    for i in 0..visible {
        let screen_row = anchor + i;
        let row = &frame.rows[(top + i) as usize];
        let soft = i > 0 && wraps_onto(&frame.rows[(top + i - 1) as usize], row, width);
        if !soft {
            out.queue(MoveTo(0, screen_row))?;
        }
        if row.asides.is_empty() {
            let mut styled = Styled::default();
            let mut cells = row.cells.as_slice();
            if let (true, Some((first, rest))) = (soft, cells.split_first()) {
                // The one cell that goes through the terminal's wrap. From
                // the column after it the row is written from a move again,
                // so a terminal that did not wrap where the frame did gets
                // this one cell wrong and not the row.
                styled.put([first]);
                out.queue(Print(styled.take()))?;
                if first.width < width {
                    out.queue(MoveTo(first.width, screen_row))?;
                }
                cells = rest;
            }
            styled.put(cells);
            out.queue(Print(styled.take_plain()))?;
            if row.width() < width {
                out.queue(Clear(ClearType::UntilNewLine))?;
            }
        } else {
            write_row_with_asides(row, screen_row, width, out)?;
        }
    }

    let below = anchor + visible;
    if below < height {
        out.queue(MoveTo(0, below))?
            .queue(Clear(ClearType::FromCursorDown))?;
    }

    out.queue(MoveTo(
        frame.cursor.col,
        anchor.saturating_add(frame.cursor.row).saturating_sub(top),
    ))?;
    Ok(())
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

/// Draw `row`, which has asides, on screen row `screen_row`, from the
/// cursor on its first column, on a screen `width` columns wide.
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
fn write_row_with_asides(
    row: &Row,
    screen_row: u16,
    width: u16,
    out: &mut impl Write,
) -> Result<()> {
    let mut stretches = row.shown();
    // An aside before the row's own cells it is not after, in the order
    // the asides were put. Stable, so the stretches of one stay in order.
    stretches.sort_by_key(|stretch| match stretch.aside {
        Some(index) => (row.asides[index].after, 0, index),
        None => (stretch.slot, 1, 0),
    });

    let mut styled = Styled::default();
    // The column the terminal's cursor is on. None once a stretch ended on
    // the margin, where the terminal still owes its wrap.
    let mut cursor = Some(0);
    for stretch in &stretches {
        if cursor != Some(stretch.column) {
            out.queue(MoveTo(stretch.column, screen_row))?;
        }
        styled.put(&stretch.cells);
        out.queue(Print(match stretch.aside {
            Some(_) => styled.take_plain(),
            None => styled.take(),
        }))?;
        cursor = Some(stretch.end()).filter(|end| *end < width);
    }
    out.queue(Print(styled.take_plain()))?;

    // What is covered, from the left, and the columns between.
    let mut covered: Vec<(u16, u16)> = stretches
        .iter()
        .map(|stretch| (stretch.column, stretch.end()))
        .filter(|(start, end)| start < end)
        .collect();
    covered.sort_unstable();
    let mut reached = 0;
    for (start, end) in covered {
        if start > reached {
            if cursor != Some(reached) {
                out.queue(MoveTo(reached, screen_row))?;
            }
            out.queue(Print(format!("\x1b[{}X", start - reached)))?;
            cursor = Some(reached);
        }
        reached = reached.max(end);
    }
    if reached < width {
        if cursor != Some(reached) {
            out.queue(MoveTo(reached, screen_row))?;
        }
        out.queue(Clear(ClearType::UntilNewLine))?;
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
