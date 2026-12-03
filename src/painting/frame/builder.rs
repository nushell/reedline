//! The grapheme walk that fills a [`Frame`]'s rows.
//!
//! Every decision about which row a grapheme lands on goes through
//! [`advance_grapheme`], the same step the streaming painter maps clicks
//! with, so the frame and the old painter cannot count rows differently.

use crate::painting::{
    frame::{
        grid::{Cell, Position, Source},
        style::StyleTracker,
        token::{tokens, Token},
    },
    utils::{advance_grapheme, escape_control, TAB_STOP},
};

use super::grid::{Frame, Row};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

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
    /// The rows a grapheme wrapped off: the line on each goes on below.
    wrapped: Vec<u16>,
    /// What the escape sequences put so far leave in effect, which is the
    /// style of the next cell. One for the whole walk: nothing ends a
    /// style but the text itself, so one that a part leaves open holds for
    /// the next part, as it does in what the streaming painter prints.
    tracker: StyleTracker,
}

impl Builder {
    /// An empty walk: one empty row, nothing written.
    pub(super) fn new(width: u16) -> Self {
        Builder {
            width,
            rows: vec![Row::default()],
            row: 0,
            col: 0,
            wrapped: Vec::new(),
            tracker: StyleTracker::default(),
        }
    }

    /// Whether the text on `row` went on to the next row by wrapping, and
    /// not by a line break. Such a row is full even when a wide grapheme
    /// that did not fit left its last column free.
    pub(super) fn wraps(&self, row: u16) -> bool {
        self.wrapped.contains(&row)
    }

    /// The row the last grapheme was drawn on, before any wrap it owes.
    /// Unlike [`Builder::position`], a filled row is still this row.
    pub(super) fn row(&self) -> u16 {
        self.row
    }

    /// How many cells row `row` holds so far, 0 for a row not opened yet.
    pub(super) fn cells_on(&self, row: u16) -> usize {
        self.rows
            .get(usize::from(row))
            .map_or(0, |row| row.cells.len())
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
    /// `source`, but for the escapes that stay cells, which are
    /// [`Source::Escape`]. See [`Builder::escape`].
    pub(super) fn put(&mut self, text: &str, source: Source) {
        self.walk(text, || source);
    }

    /// Put `text` on rows of its own from row `first` down, as
    /// [`Builder::put`] does, and return the rows it took. Empty `text`
    /// takes none and leaves the walk where it is.
    ///
    /// For what is drawn below everything before it whatever column that
    /// ended on, as the status line is below the buffer.
    ///
    /// Such rows start plain: they come from a source of their own, the
    /// status line or the footer, which did not turn on what the text
    /// before them left on. Otherwise a hint that ends without a reset
    /// colors the status line.
    pub(super) fn put_rows(&mut self, first: u16, text: &str, source: Source) -> Range<u16> {
        if text.is_empty() {
            return first..first;
        }
        self.row = first;
        self.col = 0;
        self.ensure_row(first);
        self.tracker = StyleTracker::default();
        self.put(text, source);
        first..self.row.saturating_add(1)
    }

    /// Append buffer `text` that arrives as it is drawn, like
    /// [`Builder::put`], with each grapheme tagged the next
    /// [`Source::Buffer`] index.
    ///
    /// `index` is left past the last one, so a later call numbers on from
    /// there. A newline takes an index and a cell of no width, see
    /// [`Builder::newline_cell`]; an escape takes no index, thus it shifts
    /// no click, whether it is kept as a cell or sets a style; a tab takes
    /// one index for all its blanks, see [`Builder::tab`].
    ///
    /// The indices are the editor's only while every grapheme of the buffer
    /// is drawn as itself. Text holding control characters has to come
    /// through [`Builder::put_raw`].
    pub(super) fn put_buffer(&mut self, text: &str, index: &mut usize) {
        self.walk(text, || {
            Source::Buffer(std::mem::replace(index, *index + 1))
        });
    }

    /// Append buffer `text` as the editor holds it, each grapheme tagged
    /// the next [`Source::Buffer`] index, and `index` left past the last.
    ///
    /// Nothing in `text` is an escape sequence. A control character is
    /// drawn in caret notation, as [`escape_control`] shows it (`^A`,
    /// `^[`, `M-^X`), and every cell of that form carries the character's
    /// one index: a click on either half finds the character, and the
    /// text after it keeps its own count. A tab is its blanks, see
    /// [`Builder::tab`].
    ///
    /// A line break in `text` is drawn as [`Builder::newline_cell`] without
    /// a visible cell. A caller with more to say about a break, as the
    /// layout has, puts the text line by line.
    pub(super) fn put_raw(&mut self, text: &str, index: &mut usize) {
        for grapheme in text.graphemes(true) {
            match grapheme {
                "\n" | "\r\n" => {
                    self.newline_cell(index, false);
                    self.newline();
                }
                _ => self.put_grapheme(grapheme, std::mem::replace(index, *index + 1)),
            }
        }
    }

    /// Draw `text`, one grapheme of the buffer or a part of one, as cells
    /// that all carry `index`: a control character in caret notation and a
    /// tab as its blanks, see [`Builder::put_raw`].
    ///
    /// A part, since the buffer arrives in styled runs and a run may end
    /// inside a grapheme. Each part is drawn where its run puts it, and
    /// whatever graphemes it makes on its own are cells of the one the
    /// editor counts. No line break is in `text`.
    pub(super) fn put_grapheme(&mut self, text: &str, index: usize) {
        let source = Source::Buffer(index);
        for grapheme in text.graphemes(true) {
            match grapheme {
                "\t" => self.tab(source),
                _ => {
                    for shown in escape_control(grapheme).graphemes(true) {
                        self.glyph(shown, source);
                    }
                }
            }
        }
    }

    /// Draw the cell of a buffer newline on the row the newline ends, with
    /// the next [`Source::Buffer`] index, without starting the next row.
    ///
    /// A newline draws nothing, but it is a place in the buffer: the end of
    /// its line. Its cell is what a click past the end of the line finds,
    /// and on an empty line the only buffer cell there is. It has no width,
    /// unless `shown`: then it is the blank a selection over the newline
    /// shows on, one column wide like any blank. Either way it is the one
    /// cell of that newline.
    pub(super) fn newline_cell(&mut self, index: &mut usize, shown: bool) {
        let source = Source::Buffer(std::mem::replace(index, *index + 1));
        if shown {
            self.glyph(" ", source);
        } else {
            self.mark(source);
        }
    }

    /// Mark the end of the buffer where the walk stands, as a cell of no
    /// width tagged [`Source::BufferEnd`].
    pub(super) fn buffer_end(&mut self) {
        self.mark(Source::BufferEnd);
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
                        "\n" | "\r\n" => {
                            // Only a newline of the buffer is a place a
                            // click can mean.
                            if matches!(source, Source::Buffer(_)) {
                                self.mark(source);
                            }
                            self.newline();
                        }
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
    ///
    /// All its rows are the block's: the status line and the footer take
    /// none, until the layout says which they put.
    pub(super) fn frame(mut self, cursor: Position, prompt_rows: u16) -> Frame {
        self.ensure_row(cursor.row);
        let height = u16::try_from(self.rows.len()).unwrap_or(u16::MAX);
        Frame {
            rows: self.rows,
            cursor,
            prompt_rows,
            status: height..height,
            footer: height..height,
            menu: None,
        }
    }

    /// Drop every row from row `rows` down, with all that was put on them,
    /// and leave the walk on the last row kept.
    ///
    /// For what an open menu displaces: the text below the cursor's row,
    /// and a status line or a footer that turned out to leave the menu no
    /// room. Rows put after this start from where [`Builder::put_rows`] is
    /// told to.
    pub(super) fn keep_rows(&mut self, rows: u16) {
        self.rows.truncate(usize::from(rows).max(1));
        self.row = self.row.min(rows.saturating_sub(1));
    }

    /// Draw one grapheme where [`advance_grapheme`] puts it, which may be
    /// the next row, and step past its width.
    fn glyph(&mut self, grapheme: &str, source: Source) {
        let ((row, col), width) = advance_grapheme((self.row, self.col), grapheme, self.width);
        self.ensure_row(row);
        if row != self.row {
            self.wrapped.push(self.row);
            self.rows[row as usize].wrapped = true;
        }
        self.rows[row as usize].cells.push(Cell {
            grapheme: String::from(grapheme),
            width,
            source,
            style: self.tracker.style(),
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

    /// Take the escape sequence `seq` into the walk. One that sets a style,
    /// SGR or an OSC 8 hyperlink, goes into the style of the cells after
    /// it, see [`StyleTracker::apply`], and leaves no cell. Any other is
    /// kept where it was written, as a cell of no width.
    ///
    /// The frame does not interpret escapes beyond that. Keeping such a
    /// sequence in place means the frame writes it where the terminal
    /// would have read it. One that arrives while a wrap is owed stays on
    /// the filled row, where the terminal's cursor still is.
    pub(super) fn escape(&mut self, seq: &str) {
        if self.tracker.apply(seq) {
            return;
        }
        self.ensure_row(self.row);
        self.rows[self.row as usize].cells.push(Cell {
            grapheme: String::from(seq),
            width: 0,
            source: Source::Escape,
            style: self.tracker.style(),
        });
    }

    /// Take every escape sequence in `escapes`, each as [`Builder::escape`]
    /// takes one: what turns the style of a run on or off, which may be
    /// several sequences. Nothing in it is drawn.
    pub(super) fn escapes(&mut self, escapes: &str) {
        for token in tokens(escapes) {
            match token {
                Token::Escape(seq) | Token::Grapheme(seq) => self.escape(seq),
            }
        }
    }

    /// Keep the semantic marker `seq` where the walk stands, as a cell of
    /// no width tagged [`Source::Mark`]. Like an escape it stays on a
    /// filled row.
    pub(super) fn semantic_mark(&mut self, seq: &str) {
        self.ensure_row(self.row);
        self.rows[self.row as usize].cells.push(Cell {
            grapheme: String::from(seq),
            width: 0,
            source: Source::Mark,
            style: self.tracker.style(),
        });
    }

    /// Leave a cell that draws nothing and takes no column on the row the
    /// walk stands on, tagged `source`: a place a click can resolve to
    /// where there is no glyph. Like an escape it stays on a filled row.
    fn mark(&mut self, source: Source) {
        self.ensure_row(self.row);
        self.rows[self.row as usize].cells.push(Cell {
            grapheme: String::new(),
            width: 0,
            source,
            style: self.tracker.style(),
        });
    }

    /// Open empty rows until `row` exists.
    fn ensure_row(&mut self, row: u16) {
        while self.rows.len() <= row as usize {
            self.rows.push(Row::default());
        }
    }

    /// Start the next row, opening it even if nothing is drawn on it.
    pub(super) fn newline(&mut self) {
        self.col = 0;
        self.row = self.row.saturating_add(1);
        self.ensure_row(self.row);
    }
}
