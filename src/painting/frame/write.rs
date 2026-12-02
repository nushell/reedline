use super::grid::{Cell, Frame};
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
/// A row with an [`Aside`](super::grid::Aside), the right prompt, is not
/// written left to right: the aside goes out after the cells of the prompt
/// and before the rest of the row, each of the two from a move to its own
/// column.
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
        out.queue(MoveTo(0, screen_row))?;
        let row = &frame.rows[(top + i) as usize];
        let mut styled = Styled::default();
        match &row.aside {
            None => {
                styled.put(&row.cells);
                out.queue(Print(styled.take_plain()))?;
                if row.width() < width {
                    out.queue(Clear(ClearType::UntilNewLine))?;
                }
            }
            Some(aside) => {
                // The prompt's cells, the aside on its own columns, then
                // back for the rest of the row.
                let (prompt, rest) = row.cells.split_at(aside.after.min(row.cells.len()));
                // A move changes no style, so the prompt's is ended only
                // by the first cell of the aside that is drawn in another.
                styled.put(prompt);
                out.queue(Print(styled.take()))?
                    .queue(MoveTo(aside.column, screen_row))?;
                styled.put(&aside.cells);
                out.queue(Print(styled.take_plain()))?
                    .queue(MoveTo(row.column_of(aside.after), screen_row))?;
                styled.put(rest);
                out.queue(Print(styled.take_plain()))?;
                // Clearing to the end of the row would take the aside
                // along, so only the gap before it is erased, by as many
                // cells as it has. The cursor stays where the row ended.
                let gap = aside.column.saturating_sub(row.width());
                if gap > 0 {
                    out.queue(Print(format!("\x1b[{gap}X")))?;
                }
            }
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
