use super::grid::Frame;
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
        out.queue(MoveTo(0, anchor + i))?;
        let row = &frame.rows[(top + i) as usize];
        let line: String = row.cells.iter().map(|c| c.grapheme.as_str()).collect();
        out.queue(Print(line))?;

        if row.width() < width {
            out.queue(Clear(ClearType::UntilNewLine))?;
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
