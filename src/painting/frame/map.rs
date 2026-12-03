//! A [`Frame`] as text, to see what each of its cells is: for tests, and
//! for a `dbg!` while working on the layout. Nothing draws it.

use super::grid::{Cell, Frame, Row, Source, Stretch};
#[cfg(test)]
use super::style::CellStyle;

impl Source {
    /// The letter the region map shows a cell of this source as.
    ///
    /// Every variant by name, so a new source has to pick its letter here.
    fn letter(self) -> char {
        match self {
            Source::Prompt => 'P',
            Source::Indicator => 'I',
            Source::Continuation => 'C',
            Source::Buffer(_) => 'B',
            Source::BufferEnd => '$',
            Source::Hint => 'H',
            Source::Status => 'S',
            Source::Footer => 'F',
            Source::RightPrompt => 'R',
            Source::Escape => '^',
            Source::Mark => 'M',
            Source::Menu => 'N',
        }
    }
}

impl Frame {
    /// The frame as text, a block of lines per row, top to bottom:
    ///
    /// ```text
    ///  0 |~ > aあb h   12:00|     the row as drawn, without its escapes
    ///    |PPIIBBBBHH...RRRRR|     the source of the cell on each column
    ///    |M   M   $|              the cells of no width, where they sit
    ///    |        ^|              and those behind another on one column
    ///  1 |status|
    ///    |SSSSSS|
    /// ```
    ///
    /// The number is the row's place in the frame. On the second line each
    /// screen column has the letter of the cell that covers it, a wide
    /// grapheme on both its columns: `P` prompt, `I` indicator, `C`
    /// continuation, `B` buffer, `H` hint, `S` status line, `F` footer,
    /// `R` right prompt, `N` menu, and `.` for a column no cell covers,
    /// which is the gap before the right prompt or before a sub-frame at
    /// a column. Past the last cell of a row there is nothing, and the
    /// line ends. The row is what shows: where a sub-frame is over text,
    /// the map has the sub-frame, see `Row::shown`.
    ///
    /// A cell of no width takes no column, so it is on a line of its own,
    /// under the column the next cell starts on: `^` an escape that is kept
    /// as a cell, `M` a semantic mark, `B` the cell of a newline, `$` the
    /// end of the buffer. A style is no cell and shows nowhere here: see
    /// `Frame::style_map`, which tests have for it.
    /// Which mark an `M` is, its place says: before the prompt, before the
    /// right prompt or a continuation, or where the input starts. Several
    /// of them before the same column go on further lines, in the order
    /// they are written. A row without any has no such line.
    ///
    /// Every line ends in `|` right after what it holds, so a blank at the
    /// end of a row shows.
    pub(crate) fn region_map(&self) -> String {
        let mut map = String::new();
        for (number, row) in self.rows.iter().enumerate() {
            for (line, text) in row.region_lines().iter().enumerate() {
                if !map.is_empty() {
                    map.push('\n');
                }
                match line {
                    0 => map.push_str(&format!("{number:>2} ")),
                    _ => map.push_str("   "),
                }
                map.push('|');
                map.push_str(text);
                map.push('|');
            }
        }
        map
    }
}

#[cfg(test)]
impl Frame {
    /// The frame as text with the style of its cells, a line per row: the
    /// row as it shows, and a tag in braces wherever the style changes.
    ///
    /// ```text
    ///  0 |{92}~ {92 96}> {}ls {1;31 4}-l    {35}12:00|
    ///  1 |{@http://x}link|
    /// ```
    ///
    /// A tag holds the parameters of each SGR sequence in effect, in the
    /// order they were written, and after an `@` the address of a
    /// hyperlink. `{}` is the default style, which every row starts in.
    /// The gap before the right prompt is blanks in the default style. A
    /// cell of no width does not show.
    ///
    /// Apart from [`Frame::region_map`], so the maps that are about where
    /// things are stay as short as they were. A test passes the map it
    /// expects through [`region_map_of`] as well.
    pub(crate) fn style_map(&self) -> String {
        let row_line = |(number, row): (usize, &Row)| {
            let mut line = format!("{number:>2} |");
            let mut current = String::new();
            let mut put = |text: &str, tag: String| {
                if tag != current {
                    line.push_str(&format!("{{{tag}}}"));
                    current = tag;
                }
                line.push_str(text);
            };
            let mut column = 0;
            for stretch in row.shown_from_the_left() {
                let gap = usize::from(stretch.column.saturating_sub(column));
                if gap > 0 {
                    put(&" ".repeat(gap), String::new());
                }
                for cell in stretch.cells.iter().filter(|cell| cell.width > 0) {
                    put(&cell.grapheme, cell.style.tag());
                }
                column = stretch.end();
            }
            line.push('|');
            line
        };
        self.rows
            .iter()
            .enumerate()
            .map(row_line)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
impl CellStyle {
    /// The style as [`Frame::style_map`] writes it, empty for the default.
    fn tag(&self) -> String {
        let mut words: Vec<String> = self
            .sgr
            .split("\x1b[")
            .filter(|sequence| !sequence.is_empty())
            .map(|sequence| sequence.trim_end_matches('m').to_owned())
            .collect();
        if !self.link.is_empty() {
            let address = self
                .link
                .trim_start_matches("\x1b]8;")
                .trim_end_matches(['\x07', '\x1b', '\\'])
                .split_once(';')
                .map_or("", |(_, address)| address);
            words.push(format!("@{address}"));
        }
        words.join(" ")
    }
}

/// A region map as a test writes the one it expects, in a literal indented
/// with the code around it, turned into what [`Frame::region_map`] returns:
/// each line from its row number on, and the lines without a `|` dropped,
/// which are the ones the quotes are on.
///
/// ```text
/// assert_eq!(
///     frame.region_map(),
///     region_map_of(
///         "
///          0 |> ab|
///            |IIBB|
///            |    $|
///         "
///     )
/// );
/// ```
#[cfg(test)]
pub(crate) fn region_map_of(literal: &str) -> String {
    literal
        .lines()
        .filter_map(|line| line.get(line.find('|')?.saturating_sub(3)..))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The lines of one row in [`Frame::region_map`], filled a cell at a time
/// from the left.
#[derive(Default)]
struct RegionLines {
    text: String,
    sources: String,
    /// Line `n` holds the n-th cell of no width before each column.
    marks: Vec<String>,
    /// The column the next cell starts on.
    column: usize,
    /// Cells of no width put since the last cell that has one.
    marks_here: usize,
}

impl RegionLines {
    fn put(&mut self, cell: &Cell) {
        let letter = cell.source.letter();
        if cell.width == 0 {
            if self.marks.len() <= self.marks_here {
                self.marks.push(String::new());
            }
            let line = &mut self.marks[self.marks_here];
            // A mark line is plain ASCII, so its length is its width.
            line.extend(std::iter::repeat_n(
                ' ',
                self.column.saturating_sub(line.len()),
            ));
            line.push(letter);
            self.marks_here += 1;
        } else {
            let width = usize::from(cell.width);
            self.text.push_str(&cell.grapheme);
            self.sources.extend(std::iter::repeat_n(letter, width));
            self.column += width;
            self.marks_here = 0;
        }
    }

    /// Leave the columns up to `column` to no cell.
    fn skip_to(&mut self, column: usize) {
        let gap = column.saturating_sub(self.column);
        if gap > 0 {
            self.text.extend(std::iter::repeat_n(' ', gap));
            self.sources.extend(std::iter::repeat_n('.', gap));
            self.column = column;
            self.marks_here = 0;
        }
    }
}

impl Row {
    /// The stretches the row shows as, see [`Row::shown`], in the order
    /// they are on screen.
    fn shown_from_the_left(&self) -> Vec<Stretch> {
        let mut stretches = self.shown();
        // Stable: a stretch of cells of no width stays before the one that
        // starts on its column.
        stretches.sort_by_key(|stretch| stretch.column);
        stretches
    }

    /// The lines of this row in [`Frame::region_map`], without the frame
    /// around them: the text, the sources, then one line for each cell of
    /// no width that sits before the same column as another.
    fn region_lines(&self) -> Vec<String> {
        let mut lines = RegionLines::default();
        for stretch in self.shown_from_the_left() {
            lines.skip_to(usize::from(stretch.column));
            for cell in &stretch.cells {
                lines.put(cell);
            }
        }
        let mut all = vec![lines.text, lines.sources];
        all.extend(lines.marks);
        all
    }
}
