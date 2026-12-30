//! The screen as data: [`Frame`] holds [`Row`]s, a row holds [`Cell`]s.
//!
//! Three different numbers name a place in a row, and none stands in for
//! another:
//!
//! ```text
//! cells:     >   ·   a   あ   b
//! slot:      0   1   2   3    4      where the cell is in `Row::cells`
//! column:    0   1   2   3-4  5      where it is drawn on screen
//! index:     -   -   0   1    2      which buffer grapheme it is
//! ```
//!
//! [`Row::column_of`] turns a slot into a column, [`Row::source_at`] a
//! column into the [`Source`] of the cell drawn there, which holds the
//! buffer index. A place in the whole frame, row and column together, is a
//! [`Position`], and [`Frame::hit`] says what is drawn there.

use std::ops::Range;

use super::style::CellStyle;
use super::write::text_of;
use crate::painting::utils::fit_status_rows;

/// A place in the frame: `row` counted from the frame's first row,
/// `col` from the left edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Position {
    pub(crate) row: u16,
    pub(crate) col: u16,
}

/// Where a cell comes from: which part of the paint drew it.
///
/// Everything about what a cell is comes from here, so that a mouse click
/// on it can be turned into what it means: a place in the buffer, the end
/// of it, or nothing. The row a cell is on says nothing of that.
///
/// Only what the layout draws has a variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    /// The left prompt.
    Prompt,
    /// The prompt indicator, or the history search one.
    Indicator,
    /// The multiline indicator drawn after a newline of the buffer.
    Continuation,
    /// A grapheme of the editing buffer, counted from the start of the
    /// buffer, newlines included.
    ///
    /// Not one cell per grapheme: a grapheme drawn as several cells gives
    /// each of them its count, as a tab does with its blanks.
    ///
    /// A count of graphemes and not a byte offset: the buffer text arrives
    /// highlighted and CRLF-coerced, so its bytes are no longer the
    /// editor's, but its graphemes are.
    Buffer(usize),
    /// The end of the buffer: a cell of no width after its last grapheme,
    /// which is what a click past the end of the last line finds, and all
    /// there is to find while the buffer is empty.
    BufferEnd,
    /// The hint after the buffer. A click on it means the end of the buffer.
    Hint,
    /// The status line, on its rows below the buffer.
    Status,
    /// The prompt footer, on its rows below the status line.
    Footer,
    /// The right prompt, up against the right margin of its row. A click
    /// on it is no place in the buffer.
    RightPrompt,
    /// An escape sequence kept where it was written, whichever text it was
    /// in. It takes no column, so no click finds it. Never one that sets a
    /// style: SGR and OSC 8 are the [`CellStyle`] of the cells after them
    /// and leave no cell.
    Escape,
    /// A semantic prompt marker (OSC 133 or 633), which tells the terminal
    /// what the cells written after it are: prompt, right prompt or input.
    /// An escape sequence like any other to a click and to the columns,
    /// and apart from them so that the marks of a frame can be told from
    /// the other sequences kept in it.
    Mark,
    /// A menu, on the rows of its [`MenuArea`]. Which entry of the menu a
    /// cell shows it does not say: the menu drew its rows as text, and only
    /// the menu knows what is where in them. A click is answered from the
    /// area, see [`Frame::hit`].
    Menu,
}

/// What a [`Position`] in the frame points at, as [`Frame::hit`] finds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hit {
    /// A cell drawn on that column.
    On(Source),
    /// Nothing: the position is past the end of its row, whose last cell
    /// is this one.
    After(Source),
}

/// One grapheme on screen, or one of the blanks a tab is drawn as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Cell {
    /// What is drawn. Owned, since a frame is kept after the strings it was
    /// laid out from are gone, for the next paint to compare against.
    pub(super) grapheme: String,
    /// Columns the grapheme takes: 2 for a wide character, 1 for most.
    pub(super) width: u16,
    /// Where the cell comes from. Not drawn.
    pub(super) source: Source,
    /// The style in effect where the cell was put: what it is drawn in,
    /// whatever was written before it and wherever. A cell of no width
    /// holds it too. It draws nothing, but an escape sequence kept in
    /// place may act on the style, as an erase does, so it is sent in the
    /// style it was written in.
    pub(super) style: CellStyle,
}

impl Cell {
    /// A blank of one column tagged `source`, in `style`: what fills a
    /// run up to its width, and what is left of a wide grapheme where only
    /// one of its columns shows.
    pub(super) fn blank(source: Source, style: CellStyle) -> Self {
        Self {
            grapheme: String::from(" "),
            width: 1,
            source,
            style,
        }
    }
}

/// Columns `cells` take together.
pub(super) fn width_of(cells: &[Cell]) -> u16 {
    cells
        .iter()
        .fold(0, |width, cell| width.saturating_add(cell.width))
}

/// How many rows `range` holds.
pub(crate) fn rows_in(range: &Range<u16>) -> u16 {
    range.end.saturating_sub(range.start)
}

/// A run of cells a row draws apart from its own, from a column of its
/// own: the right prompt up against the right margin, or one row of a
/// sub-frame placed at a column, as a menu that hangs under the cursor.
///
/// ```text
/// > ls -l            12:00         > ls --color=auto -l
/// cells    the gap   aside              item1  item2
///                                  gap  aside
/// ```
///
/// No cell covers a gap between the row's cells and an aside, so a click
/// there is past the end of the row's text, as it is on a row without one.
///
/// An aside is drawn over the row. Where its columns are also columns of
/// the row's own cells, or of an aside put on the row before it, it is the
/// aside that shows and that a click finds, and what is under it is not
/// written. The cells under it stay where they are in [`Row::cells`], so
/// the row is as wide as it was and a click past its end means what it
/// did. [`Row::shown`] is the row as it shows.
///
/// The right prompt is the one aside that is never over anything: the
/// layout puts it only on a row whose cells end at or before its column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Aside {
    /// The column the first of its cells starts on.
    pub(super) column: u16,
    /// How many of the row's [`Row::cells`] are written before these. For
    /// the right prompt the prompt's: it is part of the prompt, and
    /// whatever says that the input starts has to come after it. For a
    /// sub-frame all of them.
    pub(super) after: usize,
    /// Its cells from left to right.
    pub(super) cells: Vec<Cell>,
}

/// A stretch of a row as it shows: cells next to each other from `column`,
/// all of them the row's own or all of one [`Aside`]. See [`Row::shown`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stretch {
    /// The column its first cell starts on.
    pub(super) column: u16,
    /// Its cells, as they are drawn. Not always cells of the row: where an
    /// aside covers one half of a wide grapheme, the other half is a blank
    /// here.
    pub(super) cells: Vec<Cell>,
    /// Which of [`Row::asides`] it is of, `None` for the row's own cells.
    pub(super) aside: Option<usize>,
    /// For the row's own cells, the slot of the first one in it.
    pub(super) slot: usize,
}

impl Stretch {
    /// The column after its last cell.
    pub(super) fn end(&self) -> u16 {
        self.column.saturating_add(width_of(&self.cells))
    }
}

/// Where [`Frame::place`] puts a sub-frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Placement {
    /// On rows of its own from this row down, as wide as the screen, in
    /// place of whatever the frame had from there: the rows of a menu
    /// below the buffer.
    Block(u16),
    /// With its first cell at this place, as wide as it is, over whatever
    /// the rows it reaches hold: a menu hanging under the cursor. Moved
    /// left as far as it takes to end on the right margin.
    Anchored(Position),
}

/// The rectangle of a frame a sub-frame was placed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Rectangle {
    /// The rows of the frame it takes.
    pub(super) rows: Range<u16>,
    /// The column it starts on.
    pub(super) column: u16,
    /// Columns it takes.
    pub(super) width: u16,
}

impl Aside {
    /// Columns the aside takes.
    pub(super) fn width(&self) -> u16 {
        width_of(&self.cells)
    }
}

/// The right prompt of a frame as it was laid out, for the exit path, which
/// draws it again after erasing the row it is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RightPrompt {
    /// Where its first cell is.
    pub(crate) at: Position,
    /// Columns it takes.
    pub(crate) width: u16,
    /// What is sent to draw it there from the default style, which it
    /// ends in: its cells in their styles, without its semantic mark,
    /// which the exit path does not send again.
    pub(crate) text: String,
}

/// The rectangle of a frame that a menu is drawn in.
///
/// ```text
/// > ls -l
/// status
/// item1  item2        rows 2..4, from column 0, as wide as the screen
/// item3  item4
/// ```
///
/// A menu is a function from its area to cells: the layout chooses the
/// rectangle, asks the menu for that many rows and puts what it draws there.
/// The rectangle is the menu's whether or not a cell covers a place in it,
/// so a click on the blank end of one of its rows is still a click on the
/// menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MenuArea {
    /// The rows of the frame it takes.
    pub(crate) rows: Range<u16>,
    /// The column it starts on.
    pub(crate) column: u16,
    /// Columns it takes.
    pub(crate) width: u16,
    /// Rows the menu was asked to draw at most, which is what it has to be
    /// told again to say which entry is on one of them.
    pub(crate) asked: u16,
    /// How many of `rows`, from the first, have to stay on screen with the
    /// cursor's row. See [`Frame::viewport`].
    pub(crate) min: u16,
}

impl MenuArea {
    /// Whether `at` is inside the rectangle.
    fn contains(&self, at: Position) -> bool {
        let columns = self.column..self.column.saturating_add(self.width);
        self.rows.contains(&at.row) && columns.contains(&at.col)
    }
}

/// `cells` as a run exactly `width` columns wide: cut where it is wider,
/// with a blank for the half of a wide grapheme the cut leaves, and filled
/// up with blanks tagged `fill`, in the default style, where it is short.
fn fit(cells: Vec<Cell>, width: u16, fill: Source) -> Vec<Cell> {
    let mut run = Vec::with_capacity(cells.len());
    let mut column = 0u16;
    for cell in cells {
        let end = column.saturating_add(cell.width);
        if end > width {
            // What is left of the width is less than this cell takes.
            run.extend((column..width).map(|_| Cell::blank(cell.source, cell.style.clone())));
            column = width;
            break;
        }
        column = end;
        run.push(cell);
    }
    run.extend((column..width).map(|_| Cell::blank(fill, CellStyle::default())));
    run
}

/// `cells` from screen column `column` on: what is left of it is dropped,
/// and a wide grapheme the cut goes through leaves a blank in its style
/// for the half that stays. A cell of no width goes with the columns
/// before it.
///
/// For a row drawn as wide as the screen of which only a rectangle is
/// kept, see [`Placement::Anchored`]. [`fit`] cuts the other side.
pub(super) fn from_column(cells: Vec<Cell>, column: u16) -> Vec<Cell> {
    let mut run = Vec::with_capacity(cells.len());
    let mut at = 0u16;
    for cell in cells {
        let end = at.saturating_add(cell.width);
        if at >= column && (cell.width > 0 || !run.is_empty()) {
            run.push(cell);
        } else if end > column {
            run.extend((column..end).map(|_| Cell::blank(cell.source, cell.style.clone())));
        }
        at = end;
    }
    run
}

/// One screen row: its cells from left to right.
///
/// Wrapping has already happened when a row is built, so a row is never
/// wider than the terminal.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Row {
    pub(super) cells: Vec<Cell>,
    /// What the row draws apart from its cells and over them, in the order
    /// it was put: a later one is over an earlier. See [`Aside`].
    pub(super) asides: Vec<Aside>,
    /// Whether the row goes on from the one above with no line break
    /// between them: its first cell is the grapheme that did not fit there.
    /// The writer lets the terminal wrap onto such a row where it can, see
    /// [`write_frame`](super::write::write_frame), so that the terminal
    /// knows the two rows as one line.
    pub(super) wrapped: bool,
}

/// How many cells `cells` and `other` start with that leave the same on a
/// terminal: grapheme for grapheme, each as wide and in the same style.
///
/// What a cell comes from is not compared, since it is not drawn: the
/// cells of a line stay what they are on screen when a grapheme typed above
/// it moves their buffer index. Two semantic marks are the same whatever
/// they say. Between the cells around it a mark changes only from the one
/// that starts a new prompt to the one of a prompt drawn again, and the
/// cells after it on screen were written as what the first one said.
pub(super) fn same_start(cells: &[Cell], other: &[Cell]) -> usize {
    cells
        .iter()
        .zip(other)
        .take_while(|(cell, other)| {
            (cell.source == Source::Mark && other.source == Source::Mark)
                || (cell.grapheme == other.grapheme
                    && cell.width == other.width
                    && cell.style == other.style)
        })
        .count()
}

/// Whether `cells` and `other` leave the same on a terminal, see
/// [`same_start`].
pub(super) fn send_the_same(cells: &[Cell], other: &[Cell]) -> bool {
    cells.len() == other.len() && same_start(cells, other) == cells.len()
}

/// The last semantic mark among `cells`.
pub(super) fn last_mark(cells: &[Cell]) -> Option<&str> {
    cells
        .iter()
        .rev()
        .find(|cell| cell.source == Source::Mark)
        .map(|cell| cell.grapheme.as_str())
}

impl Row {
    /// Columns the cells of this row take from the left edge: every cell's
    /// width, added up. An [`Aside`] is not among them, nor does one over
    /// the cells take any away.
    pub(super) fn width(&self) -> u16 {
        self.column_of(self.cells.len())
    }

    /// The column the cell at `slot` starts on, which is the width of the
    /// cells before it. A `slot` past the last cell gives the row's width,
    /// the column the next cell would start on.
    ///
    /// `slot` is a place in [`Row::cells`], not a buffer index.
    pub(super) fn column_of(&self, slot: usize) -> u16 {
        width_of(&self.cells[..slot.min(self.cells.len())])
    }

    /// The source of the cell drawn at `column`, `None` when no cell
    /// reaches that column.
    ///
    /// Found by adding up widths, since `column` is no slot: an escape is a
    /// cell of no width, which no column finds, and a wide cell answers for
    /// each column it covers. The cells of an [`Aside`] are looked through
    /// from its own column, so the gap before it finds nothing, and before
    /// the row's own, the last one put first: an aside is drawn over what
    /// was there.
    pub(super) fn source_at(&self, column: u16) -> Option<Source> {
        let within = |cells: &[Cell], mut start: u16| {
            cells.iter().find_map(|cell| {
                let end = start.saturating_add(cell.width);
                let found = (start..end).contains(&column).then_some(cell.source);
                start = end;
                found
            })
        };
        self.asides
            .iter()
            .rev()
            .find_map(|aside| within(&aside.cells, aside.column))
            .or_else(|| within(&self.cells, 0))
    }

    /// The row as it shows, in stretches of cells: the row's own where no
    /// aside is over them, and each aside where no later one is over it.
    /// The row's own first, from the left, then each aside's.
    ///
    /// ```text
    /// cells    a b c d e f g h      an aside of 3 cells on column 2
    /// shown    a b . . . f g h      own, from column 0 and from column 5
    ///              X Y Z            the aside, from column 2
    /// ```
    ///
    /// What is under an aside is not in any stretch: it is not written, so
    /// nothing is drawn twice and no style of the covered text is sent. A
    /// wide grapheme with one column under an aside cannot be drawn by
    /// half, so its other column is a blank in its style. A cell of no
    /// width goes with the cell before it: an escape or a mark kept in
    /// covered text is not sent.
    ///
    /// The row's own cells are also cut where an aside is to be written,
    /// at the slot [`Aside::after`], so that a stretch is written whole.
    pub(super) fn shown(&self) -> Vec<Stretch> {
        let layers = || {
            std::iter::once((None, 0, self.cells.as_slice())).chain(
                self.asides
                    .iter()
                    .enumerate()
                    .map(|(index, aside)| (Some(index), aside.column, aside.cells.as_slice())),
            )
        };
        // Which layer shows on each column: the last one that reaches it.
        let mut owner: Vec<Option<Option<usize>>> = Vec::new();
        for (layer, start, cells) in layers() {
            let width = width_of(cells);
            let end = usize::from(start.saturating_add(width));
            if owner.len() < end {
                owner.resize(end, None);
            }
            for column in &mut owner[usize::from(start).min(end)..end] {
                *column = Some(layer);
            }
        }
        let shows = |layer: Option<usize>, column: u16| {
            owner
                .get(usize::from(column))
                .is_none_or(|owner| owner.is_none_or(|owner| owner == layer))
        };

        let mut stretches: Vec<Stretch> = Vec::new();
        for (layer, start, cells) in layers() {
            let first = stretches.len();
            let mut column = start;
            // Whether the cell before this one shows whole, for the cells
            // of no width after it. Those before the first cell show.
            let mut whole = true;
            // The column after the last cell put, which is where the open
            // stretch of this layer ends. Kept here: asking the stretch
            // adds up its cells for every cell that goes onto it.
            let mut open_end = start;
            let mut put = |stretches: &mut Vec<Stretch>, at: u16, slot: usize, cell: Cell| {
                let cut = layer.is_none() && self.asides.iter().any(|aside| aside.after == slot);
                // Only onto a stretch of this layer, and one that ends here.
                let goes_on = stretches.len() > first && !cut && open_end == at;
                open_end = at.saturating_add(cell.width);
                match stretches.last_mut() {
                    Some(open) if goes_on => open.cells.push(cell),
                    _ => stretches.push(Stretch {
                        column: at,
                        cells: vec![cell],
                        aside: layer,
                        slot,
                    }),
                }
            };
            for (slot, cell) in cells.iter().enumerate() {
                if cell.width == 0 {
                    if whole {
                        put(&mut stretches, column, slot, cell.clone());
                    }
                    continue;
                }
                let columns = column..column.saturating_add(cell.width);
                let mine = columns.clone().filter(|at| shows(layer, *at)).count();
                whole = mine == usize::from(cell.width);
                if whole {
                    put(&mut stretches, column, slot, cell.clone());
                } else {
                    for at in columns.filter(|at| shows(layer, *at)) {
                        let blank = Cell::blank(cell.source, cell.style.clone());
                        put(&mut stretches, at, slot, blank);
                    }
                }
                column = column.saturating_add(cell.width);
            }
        }
        stretches
    }

    /// What `column` points at on this row: the cell drawn there, or past
    /// the row's end its last cell. `None` on a row that draws nothing.
    ///
    /// The last cell is looked for among the cells of no width too, since
    /// the cell of a newline and the end of the buffer are such cells, and
    /// past the end of a row is where a click finds them. An escape or a
    /// mark is never it: neither is part of any text. Nor is a cell of an [`Aside`],
    /// which the row's text does not end with.
    pub(super) fn hit(&self, column: u16) -> Option<Hit> {
        self.source_at(column).map(Hit::On).or_else(|| {
            self.cells
                .iter()
                .rev()
                .map(|cell| cell.source)
                .find(|source| !matches!(source, Source::Escape | Source::Mark))
                .map(Hit::After)
        })
    }
}

/// Everything one paint draws, laid out and not yet written: the rows from
/// top to bottom and where the cursor goes.
///
/// Row 0 is the first row of the prompt, wherever on the screen that ends
/// up. A frame knows nothing of the screen it will be drawn on; it can be
/// taller than the screen, and [`Frame::viewport`] says which part to show
/// then.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Frame {
    pub(super) rows: Vec<Row>,
    /// Where the cursor goes. Always names a row that exists in `rows`.
    pub(super) cursor: Position,
    /// Rows the prompt takes, wrapping included. At least 1.
    pub(super) prompt_rows: u16,
    /// The rows of the status line. Empty without one, and then where it
    /// would start: on the row after the prompt, the buffer and the hint.
    ///
    /// This range and `footer` are for the vertical budget only: which rows
    /// are given up first when the screen is too short. What a cell is, it
    /// says itself, see [`Source`].
    pub(super) status: Range<u16>,
    /// The rows of the prompt footer, after the status line's. Empty
    /// without one.
    pub(super) footer: Range<u16>,
    /// Where the menu is drawn, `None` without one. Its rows follow the
    /// footer's, unless it keeps to a rectangle over the lines below the
    /// cursor's: then they start on the row after the cursor's.
    pub(super) menu: Option<MenuArea>,
}

impl Frame {
    /// Rows of the block: the prompt, the buffer and the hint, down to the
    /// cursor's row at least. The status line starts below them.
    pub(crate) fn block_rows(&self) -> u16 {
        self.status.start
    }

    /// The rows of the status line, empty without one.
    #[cfg(test)]
    pub(crate) fn status_rows(&self) -> Range<u16> {
        self.status.clone()
    }

    /// The rows of the prompt footer, empty without one.
    #[cfg(test)]
    pub(crate) fn footer_rows(&self) -> Range<u16> {
        self.footer.clone()
    }

    /// The rectangle the menu is drawn in, `None` without a menu.
    pub(crate) fn menu_area(&self) -> Option<&MenuArea> {
        self.menu.as_ref()
    }

    /// Where the cursor goes.
    pub(crate) fn cursor(&self) -> Position {
        self.cursor
    }

    /// Rows the prompt draws on, wrapping included. At least 1.
    pub(crate) fn prompt_rows(&self) -> u16 {
        self.prompt_rows
    }

    /// Draw the rows of a sub-frame, `rows`, into the frame where
    /// `placement` says, and return the rectangle it takes.
    ///
    /// A sub-frame is `width` columns wide, laid out apart from the frame,
    /// so its cells hold its own styles and none of the frame's. It goes in
    /// as a run of cells per row:
    ///
    /// - As a [`Placement::Block`], on rows of its own. They are the cells
    ///   of those rows and take the place of every row the frame had from
    ///   there down. The rectangle is as wide as the screen.
    /// - As a [`Placement::Anchored`], as an [`Aside`] on each row it
    ///   reaches, over what the row holds. Rows the frame does not have
    ///   yet are opened. Each run is made `width` columns wide with blanks
    ///   tagged `fill`, so the rectangle is whole and nothing of the row
    ///   shows through a short line of it.
    ///
    /// An anchored sub-frame that would run past the right margin of a
    /// screen `screen_width` columns wide is moved left until it ends on
    /// the margin, as the IDE menu moves its box. One wider than the screen
    /// starts on column 0 and is cut at the margin.
    pub(super) fn place(
        &mut self,
        rows: Vec<Row>,
        (width, fill): (u16, Source),
        placement: Placement,
        screen_width: u16,
    ) -> Rectangle {
        let height = u16::try_from(rows.len()).unwrap_or(u16::MAX);
        match placement {
            Placement::Block(first) => {
                self.rows.resize_with(usize::from(first), Row::default);
                self.rows.extend(rows);
                Rectangle {
                    rows: first..first.saturating_add(height),
                    column: 0,
                    width: screen_width,
                }
            }
            Placement::Anchored(at) => {
                let width = width.min(screen_width);
                let column = at.col.min(screen_width - width);
                let last = usize::from(at.row) + rows.len();
                if self.rows.len() < last {
                    self.rows.resize_with(last, Row::default);
                }
                for (row, drawn) in self.rows[usize::from(at.row)..].iter_mut().zip(rows) {
                    let after = row.cells.len();
                    row.asides.push(Aside {
                        column,
                        after,
                        cells: fit(drawn.cells, width, fill),
                    });
                }
                Rectangle {
                    rows: at.row..at.row.saturating_add(height),
                    column,
                    width,
                }
            }
        }
    }

    /// The right prompt, when the layout found room for it.
    pub(crate) fn right_prompt(&self) -> Option<RightPrompt> {
        self.rows
            .iter()
            .zip(0..=u16::MAX)
            .find_map(|(row, number)| {
                let aside = row.asides.iter().find(|aside| {
                    aside
                        .cells
                        .iter()
                        .any(|cell| cell.source == Source::RightPrompt)
                })?;
                Some(RightPrompt {
                    at: Position {
                        row: number,
                        col: aside.column,
                    },
                    width: aside.width(),
                    text: text_of(
                        aside
                            .cells
                            .iter()
                            .filter(|cell| cell.source != Source::Mark),
                    ),
                })
            })
    }

    /// The semantic mark the terminal was last sent when row `row` starts,
    /// had every row above it been written: the last one among their
    /// cells. `None` without marks, and for the first row.
    ///
    /// For a paint that starts below the first row, as one of a buffer
    /// taller than the screen. The rows it skips hold the mark that says
    /// the input starts, and the terminal has to be told before the first
    /// cell of the buffer it does get.
    pub(crate) fn mark_above(&self, row: u16) -> Option<&str> {
        self.rows
            .iter()
            .take(usize::from(row))
            .rev()
            .find_map(|row| last_mark(&row.cells))
    }

    /// Rows the frame needs on screen: the length of `rows` as a `u16`.
    pub(crate) fn height(&self) -> u16 {
        u16::try_from(self.rows.len()).unwrap_or(u16::MAX)
    }

    /// What `at` points at, for click mapping: see [`Row::hit`]. `None`
    /// below the last row and on a row that draws nothing.
    ///
    /// Anywhere inside the [`MenuArea`] the answer is the menu, also where
    /// none of its cells is: the rectangle is the menu's, and which entry
    /// is at a place in it only the menu can say.
    pub(crate) fn hit(&self, at: Position) -> Option<Hit> {
        if self.menu.as_ref().is_some_and(|area| area.contains(at)) {
            return Some(Hit::On(Source::Menu));
        }
        self.rows.get(at.row as usize)?.hit(at.col)
    }

    /// The rows to show on a screen of `screen_rows` rows, which are always
    /// rows next to each other.
    ///
    /// One row must stay visible: the cursor's. The others are given up in
    /// this order, and none of a later step goes while one of an earlier
    /// step is still shown:
    ///
    /// 1. the footer, all its rows at once
    /// 2. the status line, all its rows at once
    /// 3. the rows of the block below the cursor's, from the bottom
    /// 4. the rows of the block above the cursor's, from the top
    ///
    /// The status line and the footer are commentary on the block, so they
    /// are the first to go, and each is shown whole or not at all. They are
    /// shown only with a row to spare below them: `Painter::status_room`
    /// counts their room on those terms, and the engine asks the host for a
    /// status line on the same count. Among the two the footer gives way
    /// first, see [`fit_status_rows`].
    ///
    /// The block alone may fill the screen. Taller than that, it keeps its
    /// top for as long as the cursor's row fits below it, so the prompt
    /// stays while it can, and what does not fit below the cursor is cut.
    /// Rows are skipped from the top only to bring the cursor's row onto
    /// the last screen row.
    ///
    /// ```text
    /// a block of 2 rows, a status line of 1, a footer of 2
    ///   screen of 6  ->  0..5   all of it, and a row to spare
    ///   screen of 5  ->  0..3   the footer is given up
    ///   screen of 3  ->  0..2   and the status line
    ///
    /// a block of 6 rows
    ///   screen of 5, cursor on row 0  ->  0..5   row 5 is cut
    ///   screen of 5, cursor on row 5  ->  1..6   row 0 is skipped
    /// ```
    ///
    /// With no screen at all the answer is empty, and starts on the
    /// cursor's row.
    ///
    /// # With a menu
    ///
    /// The first [`MenuArea::min`] rows of the menu have to stay as well,
    /// below the cursor's row. The layout has seen to the rest already,
    /// since it needs the screen's height to choose the menu's area: the
    /// status line and the footer are in the frame only where they leave
    /// the menu its rows, nothing of the block is below the cursor's row,
    /// and the menu was asked for no more rows than fit. What is left to
    /// give up here are rows of the block above the cursor's, from the top,
    /// and only for the menu's minimum:
    ///
    /// ```text
    /// a block of 6 rows with the cursor on the last, a menu of 2 that
    /// both have to stay
    ///   screen of 9  ->  0..8   all of it
    ///   screen of 5  ->  3..8   rows 0 to 2 are skipped
    /// ```
    ///
    /// On a screen too short for the cursor's row and that minimum, the
    /// cursor's row stays and the menu is cut from the bottom.
    pub(crate) fn viewport(&self, screen_rows: u16) -> Range<u16> {
        let rows = rows_in;
        if let Some(menu) = &self.menu {
            let must_show = menu
                .rows
                .start
                .saturating_add(menu.min.min(rows(&menu.rows)));
            let top = must_show.saturating_sub(screen_rows).min(self.cursor.row);
            return top..self.height().min(top.saturating_add(screen_rows));
        }
        let block = self.block_rows();

        let room = screen_rows.saturating_sub(block).saturating_sub(1);
        let (status, footer) = fit_status_rows(rows(&self.status), rows(&self.footer), room);
        if status > 0 || footer > 0 {
            // The footer follows the status line, or the block without one.
            return 0..block.saturating_add(status).saturating_add(footer);
        }

        let top = self
            .cursor
            .row
            .saturating_add(1)
            .saturating_sub(screen_rows)
            .min(self.cursor.row);
        top..block.min(top.saturating_add(screen_rows))
    }
}
