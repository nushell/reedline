//! The grapheme walk that fills a [`Frame`]'s rows.
//!
//! Every decision about which row a grapheme lands on goes through
//! [`advance_grapheme`], the same step the streaming painter maps clicks
//! with, so the frame and the old painter cannot count rows differently.

use crate::painting::{
    frame::{
        grid::{Cell, Position, Source},
        token::{tokens, Token},
    },
    utils::{advance_grapheme, TAB_STOP},
};

use super::grid::{Frame, Row};

/// Lays text out into rows of `width` columns, one `put` at a time.
///
/// `row` and `col` are where the next grapheme would be drawn, before any
/// wrap it still owes. After a grapheme fills a row, `col` equals `width`:
/// the terminal does not wrap until the next grapheme arrives, and neither
/// does the builder.
pub(super) struct Builder {
    width: u16,
    rows: Vec<Row>,
    row: u16,
    col: u16,
}

impl Builder {
    /// An empty walk: one empty row, nothing written.
    pub(super) fn new(width: u16) -> Self {
        Builder {
            width,
            rows: vec![Row::default()],
            row: 0,
            col: 0,
        }
    }

    /// The row the last grapheme was drawn on, before any wrap it owes.
    /// Unlike [`Builder::position`], a filled row is still this row.
    pub(super) fn row(&self) -> u16 {
        self.row
    }

    pub(super) fn rows_drawn(&self) -> u16 {
        if self.col == 0 && self.row != 0 {
            self.row
        } else {
            self.row + 1
        }
    }

    /// Where the next grapheme would start, which is where a cursor placed
    /// now belongs.
    ///
    /// A filled row resolves to the first column of the next one, since
    /// that is where the terminal puts the next grapheme. The row is not
    /// opened: if nothing follows, the frame keeps the full row as its last,
    /// unless [`Builder::frame`] is told the cursor is below it.
    pub(super) fn position(&self) -> Position {
        if self.col >= self.width {
            Position {
                row: self.row.saturating_add(1),
                col: 0,
            }
        } else {
            Position {
                row: self.row,
                col: self.col,
            }
        }
    }

    /// Append `text` that is not the buffer's, as `source`: wrapping at the
    /// width and breaking rows at newlines. Every cell it draws is tagged
    /// `source`, but for the escapes, which are [`Source::Escape`].
    pub(super) fn put(&mut self, text: &str, source: Source) {
        self.walk(text, || source);
    }

    /// Append buffer `text`, like [`Builder::put`], with each grapheme
    /// tagged the next [`Source::Buffer`] index.
    ///
    /// `index` is left past the last one, so a later call numbers on from
    /// there. A newline takes an index but no cell, thus a click maps past
    /// it; an escape takes a cell but no index, thus it shifts no click; a
    /// tab takes one index for all its blanks, see [`Builder::tab`].
    pub(super) fn put_buffer(&mut self, text: &str, index: &mut usize) {
        self.walk(text, || {
            Source::Buffer(std::mem::replace(index, *index + 1))
        });
    }

    /// The walk behind [`Builder::put`] and [`Builder::put_buffer`]:
    /// `source` is asked once for every grapheme of `text`.
    fn walk(&mut self, text: &str, mut source: impl FnMut() -> Source) {
        for token in tokens(text) {
            match token {
                Token::Escape(seq) => self.escape(seq),
                Token::Grapheme(g) => {
                    let source = source();
                    match g {
                        "\n" | "\r\n" => self.newline(),
                        "\t" => self.tab(source),
                        _ => self.glyph(g, source),
                    }
                }
            }
        }
    }

    /// The finished frame, with its cursor at `cursor`.
    ///
    /// The cursor's row is opened if no grapheme reached it, as after a
    /// filled row, so [`Frame::cursor`] always names a row that exists.
    pub(super) fn frame(mut self, cursor: Position, prompt_rows: u16) -> Frame {
        self.ensure_row(cursor.row);
        Frame {
            rows: self.rows,
            cursor,
            prompt_rows,
        }
    }

    /// Draw one grapheme where [`advance_grapheme`] puts it, which may be
    /// the next row, and step past its width.
    fn glyph(&mut self, grapheme: &str, source: Source) {
        let ((row, col), width) = advance_grapheme((self.row, self.col), grapheme, self.width);
        self.ensure_row(row);
        self.rows[row as usize].cells.push(Cell {
            grapheme: String::from(grapheme),
            width,
            source,
        });
        self.row = row;
        self.col = col.saturating_add(width);
    }

    /// Draw a tab as the blanks that reach the next tab stop, counted on
    /// the row it starts on.
    ///
    /// Never as a cell of its own. A terminal only moves its cursor for a
    /// tab and draws nothing, which breaks the two things a frame relies
    /// on: every cell draws over its columns, and a row is as wide as its
    /// cells. Blanks keep both. They wrap at the margin like other text,
    /// where a terminal would stop the tab on the last column. Each of them
    /// carries the tab's `source`, so a click anywhere on a tab of the
    /// buffer finds it.
    fn tab(&mut self, source: Source) {
        let blanks = TAB_STOP - usize::from(self.position().col) % TAB_STOP;
        for _ in 0..blanks {
            self.glyph(" ", source);
        }
    }

    /// Keep `seq` where it was written, as a cell of no width.
    ///
    /// The frame does not interpret escapes yet. Keeping each in place means
    /// the frame writes the bytes in the order the terminal would have
    /// read them. A sequence that arrives while a wrap is owed stays on the
    /// filled row, where the terminal's cursor still is.
    fn escape(&mut self, seq: &str) {
        self.ensure_row(self.row);
        self.rows[self.row as usize].cells.push(Cell {
            grapheme: String::from(seq),
            width: 0,
            source: Source::Escape,
        });
    }

    /// Open empty rows until `row` exists.
    fn ensure_row(&mut self, row: u16) {
        while self.rows.len() <= row as usize {
            self.rows.push(Row::default());
        }
    }

    /// Start the next row, opening it even if nothing is drawn on it.
    fn newline(&mut self) {
        self.col = 0;
        self.row = self.row.saturating_add(1);
        self.ensure_row(self.row);
    }
}
