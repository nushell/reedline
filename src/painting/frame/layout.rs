//! What one paint draws, as the painter has it, and the layout that turns
//! it into a [`Frame`].

use super::{
    builder::Builder,
    grid::{
        from_column, rows_in, width_of, Aside, Frame, MenuArea, Placement, Position, Row, Source,
    },
};
use crate::{painting::utils::fit_status_rows, MenuPlacement};
use unicode_segmentation::UnicodeSegmentation;

/// A run of the buffer in one style, as the editor holds it.
///
/// The text stays apart from the escapes that style it, so the layout can
/// tell a control character of the buffer, which it draws in caret notation,
/// from an escape sequence of the highlighter, which is the style of the
/// run's cells.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Span {
    /// The escapes that turn the style on, before each line of the run.
    /// Empty for none.
    pub(crate) prefix: String,
    /// The run itself, unescaped: control characters and line breaks as
    /// they are in the buffer.
    pub(crate) text: String,
    /// The escapes that turn the style off again, after each line.
    pub(crate) suffix: String,
    /// Whether a newline in this run shows as a blank cell at the end of
    /// its line, which is how a selection over the newline is seen. That
    /// blank is then the newline's own cell, and never a space of the
    /// buffer: a space is in `text`.
    pub(crate) newline_shows: bool,
}

impl Span {
    /// A run without a style.
    pub(crate) fn plain(text: String) -> Self {
        Self {
            text,
            ..Self::default()
        }
    }
}

/// The semantic prompt markers of one paint, as the escape sequences the
/// terminal gets. The layout puts each in its place as a cell of no width.
///
/// ```text
/// prompt  left prompt  indicator  [right  right prompt]  input  buffer
/// continuation  multiline indicator  input  buffer ...
/// ```
#[derive(Debug, Clone, Copy)]
pub(crate) struct Marks<'a> {
    /// Before the first cell of the prompt. Which one, the full start of a
    /// prompt or the marker of a repaint, is the painter's to choose: it
    /// knows whether the terminal holds the mark of this prompt already.
    pub(crate) prompt: &'a str,
    /// Where the input starts: after the prompt with its right prompt, and
    /// after each continuation.
    pub(crate) input: &'a str,
    /// Before the continuation that follows a newline of the buffer.
    pub(crate) continuation: &'a str,
    /// Before the right prompt.
    pub(crate) right: &'a str,
}

/// An open menu as the layout needs it: the rows it asks for, and a way to
/// have it drawn once the layout knows the rows it gets.
///
/// A menu is a function from its area to cells. The layout chooses the
/// area, calls `draw` with it, and lays the text that comes back out as
/// cells of that area, see [`layout`]. Nothing here is a menu itself, so
/// the layout stays free of whatever a menu needs to draw.
#[derive(Clone, Copy)]
pub(crate) struct MenuSlot<'a> {
    /// Rows the menu books, `Menu::menu_required_lines`. The status line
    /// and the footer are drawn only where they leave these free, and the
    /// area has them while the screen does.
    pub(crate) wanted: u16,
    /// Rows of the menu that stay on screen whatever the block above it
    /// takes, `Menu::min_rows`. No more than it books.
    pub(crate) min: u16,
    /// The menu drawn into an area of so many rows and columns, as text:
    /// its rows separated by `\n`, colored by escape sequences, as
    /// `Menu::menu_string` returns it. Rows past the area are not drawn.
    pub(crate) draw: &'a dyn Fn(u16, u16) -> String,
    /// The first column and the width of the rectangle the menu keeps to,
    /// `MenuPlacement::Anchored`, for a menu that is drawn over the lines
    /// below the cursor's. `None` for one that takes whole rows.
    pub(crate) columns: Option<(u16, u16)>,
}

impl MenuSlot<'_> {
    /// The columns of `placement` as [`MenuSlot::columns`] holds them:
    /// those of a rectangle that takes any, `None` for a menu on rows of
    /// its own. The one place the two are told apart, for the paint and
    /// for what is measured ahead of it.
    pub(crate) fn columns_of(placement: MenuPlacement) -> Option<(u16, u16)> {
        match placement {
            MenuPlacement::Anchored { column, width } if width > 0 => Some((column, width)),
            MenuPlacement::Anchored { .. } | MenuPlacement::Block => None,
        }
    }
}

/// One side of the buffer, before the cursor or after it.
#[derive(Debug, Clone, Copy)]
pub(crate) enum BufferText<'a> {
    /// Finished text: highlighted, control characters already escaped. As
    /// the history search hands its match over. Its graphemes are counted
    /// as they are drawn, so the indices are the editor's only while
    /// nothing in it was escaped. It is drawn as it is, with no
    /// continuation after its newlines and no mark.
    Drawn(&'a str),
    /// The editor's own text in styled runs, whose graphemes are the
    /// editor's whatever they are drawn as.
    Spans(&'a [Span]),
}

/// Everything [`layout`] draws, in the strings the painter already holds.
///
/// Each part but the buffer arrives finished: colored and escaped. The
/// layout places them and does not look inside beyond escapes and
/// graphemes.
///
/// The colors in them become the style of the cells, and the parts are
/// one text to that: a style holds until the text ends it, so one a part
/// leaves on is on in the next, in the order of the fields down to the
/// footer. Whoever fills this in ends a part with a reset where its style
/// is to stop. The right prompt alone starts plain, and nothing follows
/// it.
pub(crate) struct LayoutInput<'a> {
    /// `Prompt::render_prompt_left`. May span rows; the buffer starts
    /// after its last one.
    pub(crate) prompt_left: &'a str,
    /// `Prompt::render_prompt_indicator`, or the history search one.
    pub(crate) indicator: &'a str,
    /// `Prompt::render_prompt_multiline_indicator`, drawn after every
    /// newline of a buffer that arrives as [`BufferText::Spans`]. Never
    /// buffer text, so it takes no index.
    pub(crate) continuation: &'a str,
    /// The buffer before the cursor, without continuation prompts.
    pub(crate) before: BufferText<'a>,
    /// The buffer from the cursor on, without continuation prompts.
    pub(crate) after: BufferText<'a>,
    /// The hint after the buffer. Empty for none.
    pub(crate) hint: &'a str,
    /// The status line, its lines joined by `\n`, on rows of its own below
    /// the buffer and the hint. Empty for none.
    pub(crate) status: &'a str,
    /// The prompt footer, on the rows after the status line's. Empty for
    /// none.
    pub(crate) footer: &'a str,
    /// `Prompt::render_prompt_right`, drawn up against the right margin
    /// while the row it goes on has room for it. Empty for none.
    pub(crate) prompt_right: &'a str,
    /// `Prompt::right_prompt_on_last_line`: whether the right prompt goes
    /// on the row the buffer starts on, and not on the prompt's first.
    pub(crate) right_prompt_on_last_line: bool,
    /// Columns kept free to the right of the right prompt.
    pub(crate) right_margin: u16,
    /// The semantic prompt markers, `None` when the terminal gets none.
    pub(crate) marks: Option<Marks<'a>>,
    /// The open menu, `None` without one.
    pub(crate) menu: Option<MenuSlot<'a>>,
    /// Columns of the screen.
    pub(crate) width: u16,
    /// Rows of the screen. Only a menu needs them: its area is what the
    /// screen has left below the cursor's row.
    pub(crate) height: u16,
}

/// Lay `input` out into a frame `input.width` columns wide.
///
/// ```text
/// prompt  indicator  buffer ... hint      the block
/// continuation  buffer ...
/// status                                  rows of its own, when there is one
/// footer                                  rows of its own, when there is one
/// ```
///
/// The status line starts below the last row of the block, which is the
/// cursor's when nothing is drawn below it, as after a line that fills the
/// width. An empty last line of the buffer is a row of the block too.
///
/// One builder walks all of it but the right prompt and the menu, so the
/// style in effect runs through the parts in that order. See
/// [`LayoutInput`].
///
/// # With a menu
///
/// ```text
/// prompt  indicator  buffer ...           down to the cursor's row
/// status                                  while the menu keeps its rows
/// footer
/// menu                                    its area
/// ```
///
/// An open menu takes the place of everything below the cursor's row. The
/// rows of the buffer below it are not drawn, nor is the hint. The status
/// line and the footer go between the cursor's row and the menu, and only
/// with a row to spare below the rows the menu books: the footer gives way
/// first, then the status line, see [`MenuSlot::rows_above`].
///
/// The menu's area starts on the row after those and is as wide as the
/// screen. It is asked for the rows the screen has from there down, the
/// frame drawn from the top row, and for its [`MenuSlot::min`] where the
/// block leaves fewer: those stay, and [`Frame::viewport`] gives up rows
/// above the cursor's for them. What the menu draws is laid out by a
/// builder of its own, so its styles are its own, and cut to the rows it
/// was asked for.
///
/// # With a menu that keeps to a rectangle
///
/// ```text
/// prompt  indicator  buffer ...           the whole block, without the hint
/// continuation  buf┌menu┐...              the rectangle over the rows
/// status           └────┘                 below the cursor's
/// footer
/// ```
///
/// A menu with [`MenuSlot::columns`] takes nothing away while the buffer
/// has lines below the cursor's: they stay, the status line and the footer
/// below them, and the rectangle is drawn over all of it from the row
/// after the cursor's, see [`put_menu`]. Without such lines it is
/// laid out as above.
pub(crate) fn layout(input: &LayoutInput<'_>) -> Frame {
    // Every part by name, so that one added to the input and not drawn
    // here does not compile.
    let LayoutInput {
        prompt_left,
        indicator,
        continuation,
        before,
        after,
        hint,
        status,
        footer,
        prompt_right,
        right_prompt_on_last_line,
        right_margin,
        marks,
        menu,
        width,
        height,
    } = *input;

    let mut builder = Builder::new(width.max(1));
    if let Some(marks) = marks {
        builder.semantic_mark(marks.prompt);
    }
    builder.put(prompt_left, Source::Prompt);
    builder.put(indicator, Source::Indicator);

    let prompt_rows = builder.rows_drawn();
    // Where the right prompt goes, noted while the row holds only cells of
    // the prompt: it is written after them. Whether it fits is known once
    // the row is whole.
    let right_row = if right_prompt_on_last_line {
        builder.row()
    } else {
        0
    };
    let right_after = builder.cells_on(right_row);
    if let Some(marks) = marks {
        builder.semantic_mark(marks.input);
    }

    let mut count = Count::of(before, after);
    let continuation = Continuation {
        text: continuation,
        marks,
    };

    put_buffer(&mut builder, before, continuation, &mut count);
    let cursor = builder.position();

    put_buffer(&mut builder, after, continuation, &mut count);
    builder.buffer_end();

    // A menu that keeps to a rectangle is drawn over the lines below the
    // cursor's, where the buffer has any. Where it has none there is
    // nothing to draw it over, and it is laid out as a menu on rows of its
    // own: below the status line, which it would cover otherwise.
    let over = menu
        .and_then(|menu| menu.columns)
        .filter(|_| builder.row() > cursor.row);
    let block_rows = match (menu, over) {
        // The lines below stay. The hint does not: no menu shows one.
        (Some(_), Some(_)) => builder.row().saturating_add(1),
        // A menu opens below the cursor's row, over whatever follows it.
        (Some(_), None) => {
            let rows = cursor.row.saturating_add(1);
            builder.keep_rows(rows);
            rows
        }
        (None, _) => {
            builder.put(hint, Source::Hint);
            builder.row().max(cursor.row).saturating_add(1)
        }
    };
    let mut status = builder.put_rows(block_rows, status, Source::Status);
    let mut footer = builder.put_rows(status.end, footer, Source::Footer);
    if let Some(menu) = menu.filter(|_| over.is_none()) {
        // How many rows each takes is known only now that they are put.
        let rows = rows_in;
        let (status_rows, footer_rows) =
            menu.rows_above(height, block_rows, rows(&status), rows(&footer));
        if footer_rows < rows(&footer) {
            builder.keep_rows(footer.start);
            footer = footer.start..footer.start;
        }
        if status_rows < rows(&status) {
            builder.keep_rows(status.start);
            status = status.start..status.start;
            footer = status.clone();
        }
    }

    // A row the text wrapped off has no room, whatever its cells leave.
    let prompt_right = match builder.wraps(right_row) {
        true => "",
        false => prompt_right,
    };
    let mut frame = builder.frame(cursor, prompt_rows);
    frame.status = status;
    frame.footer = footer;
    if let Some(menu) = menu {
        put_menu(&mut frame, menu, over, width, height);
    }
    let right_mark = marks.map(|marks| marks.right);
    put_right_prompt(
        &mut frame,
        (right_mark, prompt_right),
        right_row,
        right_after,
        width.saturating_sub(right_margin),
    );
    frame
}

impl MenuSlot<'_> {
    /// The rows of a status line and of a footer that are drawn above this
    /// menu, of the `status` and `footer` rows they take, below a block of
    /// `block` rows on a screen of `height`.
    ///
    /// Both need a row to spare below the rows the menu books, as they
    /// need one below the block without a menu. The footer gives way
    /// first, see [`fit_status_rows`].
    ///
    /// ```text
    /// a block of 1 row, a menu that books 3, a status line of 1, a footer of 1
    ///   screen of 7  ->  (1, 1)   both, and a row to spare
    ///   screen of 6  ->  (1, 0)   the footer gives way
    ///   screen of 5  ->  (0, 0)   and the status line
    /// ```
    fn rows_above(self, height: u16, block: u16, status: u16, footer: u16) -> (u16, u16) {
        let room = height
            .saturating_sub(block)
            .saturating_sub(self.wanted)
            .saturating_sub(1);
        fit_status_rows(status, footer, room)
    }
}

/// Lay `text` out as a frame of its own, `width` columns wide and no more
/// than `rows` rows tall, and return its rows, every cell tagged `source`.
/// Empty `text` has no rows.
///
/// By a builder of its own: it starts plain whatever the frame it goes into
/// has on, a style it leaves on stays inside it, and a tab counts from its
/// own first column. Text wider than `width` wraps, and what then runs past
/// `rows` is cut.
pub(super) fn sub_frame(text: &str, source: Source, width: u16, rows: u16) -> Vec<Row> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut builder = Builder::new(width.max(1));
    builder.put(text, source);
    let mut drawn = builder.frame(Position::default(), 1).rows;
    drawn.truncate(usize::from(rows));
    drawn
}

/// Rows `text` takes on rows of its own on a screen `width` columns wide,
/// as [`layout`] puts a status line or a footer: 0 for none.
pub(crate) fn rows_of(text: &str, width: u16) -> u16 {
    Builder::new(width.max(1))
        .put_rows(0, text, Source::Status)
        .end
}

/// The rows a menu that needs `min` of them keeps on a screen `height`
/// rows tall whatever the block above it takes, also when that fills the
/// screen.
///
/// The cursor's row has to stay with them, so never the whole screen. And
/// no more than half of it: the rows that go for a menu's minimum are the
/// top of the line being edited, and a menu may say it needs every row it
/// has, as the IDE menu does.
///
/// A menu sizes itself before the paint, so it is told this number too,
/// see `Painter::kept_menu_rows`: one that counts on more rows than it is
/// drawn on lets its selection leave them.
pub(crate) fn kept_menu_rows(min: u16, height: u16) -> u16 {
    min.min(height.saturating_sub(1)).min((height / 2).max(1))
}

/// Put `menu` into `frame` and record the area. See [`layout`].
///
/// The menu is asked for the rows the screen has below the row it starts
/// under, or its minimum, and draws rows as wide as the screen.
///
/// Without `over` they go on rows of their own below the last of `frame`.
/// The area has the rows the menu books where the screen has them, also
/// those the menu draws nothing on, and every row it draws beyond them.
///
/// With `over`, the first column of a rectangle and how many it takes,
/// they start on the row after the cursor's. Of each only the rectangle
/// is taken and placed as an aside of the row it lands on, so what the
/// frame has left and right of it stays. Rows past the last of the frame
/// are opened.
fn put_menu(
    frame: &mut Frame,
    menu: MenuSlot<'_>,
    over: Option<(u16, u16)>,
    width: u16,
    height: u16,
) {
    let first = match over {
        Some(_) => frame.cursor().row.saturating_add(1),
        None => frame.height(),
    };
    let min = kept_menu_rows(menu.min, height).min(menu.wanted);
    let asked = height.saturating_sub(first).max(min);
    let text = (menu.draw)(asked, width);
    // A line break after the last row opens no row.
    let mut rows = sub_frame(
        text.trim_end_matches(['\r', '\n']),
        Source::Menu,
        width,
        asked,
    );
    let area = match over {
        Some((column, columns)) => {
            let column = column.min(width.saturating_sub(1));
            for row in &mut rows {
                *row = Row {
                    cells: from_column(std::mem::take(&mut row.cells), column),
                    ..Row::default()
                };
            }
            let at = Position {
                row: first,
                col: column,
            };
            let columns = columns.min(width - column);
            frame.place(
                rows,
                (columns, Source::Menu),
                Placement::Anchored(at),
                width,
            )
        }
        None => {
            let booked = usize::from(menu.wanted.min(asked));
            if rows.len() < booked {
                rows.resize_with(booked, Row::default);
            }
            frame.place(rows, (width, Source::Menu), Placement::Block(first), width)
        }
    };
    frame.menu = Some(MenuArea {
        rows: area.rows,
        column: area.column,
        width: area.width,
        asked,
        min,
    });
}

/// Put the right prompt on row `row` of `frame`, up against column
/// `width`, when it fits there: the width of the screen, less the columns
/// kept free to the right of it.
///
/// It fits while the cells of the row end at or before the column it
/// starts on. No column is kept free between the two: the buffer may touch
/// the right prompt, and the grapheme after that hides it. A line that
/// wraps fills its row, so it hides the right prompt too, which the caller
/// sees to for the row a wide grapheme left a column short. A screen
/// too narrow for the right prompt has no column for it either.
///
/// ```text
/// 20 columns, a right prompt of 5: it starts on column 15
/// > 0123456789abc     RIGHT     the row ends on column 15: shown
/// > 0123456789abcd              on column 16: hidden
/// ```
///
/// The right prompt is one row. A tab in it is the blanks to the next
/// stop counted from its own first column, since where it starts depends
/// on how wide it is. Only its first line is drawn. Its semantic `mark`,
/// when there is one, is the first of its cells.
fn put_right_prompt(
    frame: &mut Frame,
    (mark, text): (Option<&str>, &str),
    row: u16,
    after: usize,
    width: u16,
) {
    // On a row of its own that nothing wraps on, so its tabs count from
    // its first column.
    let mut builder = Builder::new(u16::MAX);
    if let Some(mark) = mark {
        builder.semantic_mark(mark);
    }
    builder.put(text, Source::RightPrompt);
    let Some(cells) = builder
        .frame(Position::default(), 1)
        .rows
        .into_iter()
        .next()
        .map(|row| row.cells)
    else {
        return;
    };
    let Some(row) = frame.rows.get_mut(usize::from(row)) else {
        return;
    };
    let needed = width_of(&cells);
    let column = width
        .checked_sub(needed)
        .filter(|column| needed > 0 && row.width() <= *column);
    if let Some(column) = column {
        row.asides.push(Aside {
            column,
            after,
            cells,
        });
    }
}

/// Where the layout is in the buffer, to give each cell the index of its
/// grapheme as the editor counts them.
///
/// The editor's text arrives in styled runs, and a run may end inside a
/// grapheme: between the `\r` and the `\n` of a line break, or between the
/// code points of a flag. Counted run by run, such a grapheme is two, and
/// every index after it one too high. So the graphemes are found once in
/// the whole buffer, and a run is cut where they end.
struct Count {
    /// The byte each grapheme of the buffer starts on, when the buffer
    /// arrives as [`BufferText::Spans`]. Empty for text that arrives drawn.
    starts: Vec<usize>,
    /// Bytes of the runs put so far.
    offset: usize,
    /// The next index of text that arrives drawn, which is counted as it
    /// is drawn.
    drawn: usize,
}

impl Count {
    /// A count from the start of the buffer `before` and `after` make up.
    fn of(before: BufferText<'_>, after: BufferText<'_>) -> Self {
        let buffer: String = [before, after]
            .into_iter()
            .flat_map(|text| match text {
                BufferText::Spans(spans) => spans,
                BufferText::Drawn(_) => &[][..],
            })
            .map(|span| span.text.as_str())
            .collect();
        Count {
            starts: buffer.grapheme_indices(true).map(|(at, _)| at).collect(),
            offset: 0,
            drawn: 0,
        }
    }

    /// The index of the grapheme the next byte of the runs belongs to.
    fn index(&self) -> usize {
        self.starts
            .partition_point(|start| *start <= self.offset)
            .saturating_sub(1)
    }

    /// Step over the start of `text`, the next bytes of the runs, as far
    /// as it lies in one grapheme: that grapheme's index, the part of it,
    /// and what is left of `text`.
    fn take<'t>(&mut self, text: &'t str) -> (usize, &'t str, &'t str) {
        let index = self.index();
        let end = self
            .starts
            .get(index + 1)
            .map_or(text.len(), |next| next.saturating_sub(self.offset))
            .min(text.len());
        // A grapheme starts on a character, so the cut is on one. Text
        // that is not the buffer's would not be cut at all.
        let (part, rest) = text.split_at_checked(end).unwrap_or((text, ""));
        self.offset += part.len();
        (index, part, rest)
    }
}

/// What follows each newline of the editor's text: the multiline indicator,
/// between the mark of a continuation prompt and the mark that the input
/// goes on, when the terminal gets marks.
#[derive(Clone, Copy)]
struct Continuation<'a> {
    text: &'a str,
    marks: Option<Marks<'a>>,
}

impl Continuation<'_> {
    /// Put it where the walk stands, which is the start of a row.
    fn put(self, builder: &mut Builder) {
        if let Some(marks) = self.marks {
            builder.semantic_mark(marks.continuation);
        }
        builder.put(self.text, Source::Continuation);
        if let Some(marks) = self.marks {
            builder.semantic_mark(marks.input);
        }
    }
}

/// Put buffer `text`, numbered on from `count`, with `continuation` after
/// every newline of the editor's own text.
fn put_buffer(
    builder: &mut Builder,
    text: BufferText<'_>,
    continuation: Continuation<'_>,
    count: &mut Count,
) {
    match text {
        // Finished text gets nothing added: what follows its newlines is in
        // it already, or was left out on purpose.
        BufferText::Drawn(text) => builder.put_buffer(text, &mut count.drawn),
        BufferText::Spans(spans) => {
            for span in spans {
                put_span(builder, span, continuation, count);
            }
        }
    }
}

/// Put one styled run, line by line: the style is turned on and off again
/// around each line, so it never reaches the continuation, and a newline
/// that shows gets its blank inside the style.
///
/// ```text
/// prefix  line  [blank]  suffix  \n  continuation  prefix  line ...
/// ```
///
/// The `\r` of a CRLF is the line break's own and draws nothing; the break
/// is one grapheme of the buffer either way, also when its `\r` ended the
/// run before and was drawn there as `^M`.
fn put_span(builder: &mut Builder, span: &Span, continuation: Continuation<'_>, count: &mut Count) {
    for line in span.text.split_inclusive('\n') {
        let (text, terminated) = match line.strip_suffix('\n') {
            Some(text) => (text.strip_suffix('\r').unwrap_or(text), true),
            None => (line, false),
        };
        builder.escapes(&span.prefix);
        let mut rest = text;
        while !rest.is_empty() {
            let (index, part, after) = count.take(rest);
            builder.put_grapheme(part, index);
            rest = after;
        }
        if terminated {
            // Past the `\r`, onto the `\n` the break ends with.
            count.offset += line.len() - text.len() - 1;
            builder.newline_cell(&mut count.index(), span.newline_shows);
            count.offset += 1;
        }
        builder.escapes(&span.suffix);
        if terminated {
            builder.newline();
            continuation.put(builder);
        }
    }
}
