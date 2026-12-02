use super::grid::{Cell, Frame};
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
        match &row.aside {
            None => {
                out.queue(Print(text_of(&row.cells)))?;
                if row.width() < width {
                    out.queue(Clear(ClearType::UntilNewLine))?;
                }
            }
            Some(aside) => {
                // The prompt's cells, the aside on its own columns, then
                // back for the rest of the row.
                let (prompt, rest) = row.cells.split_at(aside.after.min(row.cells.len()));
                out.queue(Print(text_of(prompt)))?
                    .queue(MoveTo(aside.column, screen_row))?
                    .queue(Print(text_of(&aside.cells)))?
                    .queue(MoveTo(row.column_of(aside.after), screen_row))?
                    .queue(Print(text_of(rest)))?;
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

/// What `cells` send to the terminal, one after the other.
fn text_of(cells: &[Cell]) -> String {
    cells.iter().map(|cell| cell.grapheme.as_str()).collect()
}
