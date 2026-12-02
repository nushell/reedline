//! A [`Frame`] as text, to see what each of its cells is: for tests, and
//! for a `dbg!` while working on the layout. Nothing draws it.

use super::grid::{Cell, Frame, Row, Source};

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
            Source::Escape => '^',
        }
    }
}

impl Frame {
    /// The frame as text, a block of lines per row, top to bottom:
    ///
    /// ```text
    ///  0 |~ > aあb h|     the row as drawn, without its escapes
    ///    |PPIIBBBBHH|     the source of the cell on each column
    ///    |^   ^   $|      the cells of no width, where they sit
    ///    |    ^|          and those behind another on the same column
    ///  1 |status|
    ///    |SSSSSS|
    /// ```
    ///
    /// The number is the row's place in the frame. On the second line each
    /// screen column has the letter of the cell that covers it, a wide
    /// grapheme on both its columns: `P` prompt, `I` indicator, `C`
    /// continuation, `B` buffer, `H` hint, `S` status line, `F` footer,
    /// and `.` for a column no cell covers.
    ///
    /// A cell of no width takes no column, so it is on a line of its own,
    /// under the column the next cell starts on: `^` an escape, `B` the
    /// cell of a newline, `$` the end of the buffer. Several of them
    /// before the same column go on further lines, in the order they are
    /// written. A row without any has no such line.
    ///
    /// Every line ends in `|` right after what it holds, so a blank at the
    /// end of a row shows.
    pub(crate) fn region_map(&self) -> String {
        let mut map = String::new();
        for (number, row) in self.rows.iter().enumerate() {
            let lines = row.region_lines();
            for (line, text) in lines.iter().enumerate() {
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

impl Row {
    /// The lines of this row in [`Frame::region_map`], without the frame
    /// around them: the text, the sources, then one line for each cell of
    /// no width that sits before the same column as another.
    fn region_lines(&self) -> Vec<String> {
        let mut text = String::new();
        let mut sources = String::new();
        // Line `n` holds the n-th cell of no width before each column.
        let mut marks: Vec<String> = Vec::new();
        let mut column = 0usize;
        let mut marks_here = 0usize;

        for Cell {
            grapheme,
            width,
            source,
        } in &self.cells
        {
            if *width == 0 {
                if marks.len() <= marks_here {
                    marks.push(String::new());
                }
                let line = &mut marks[marks_here];
                // A mark line is plain ASCII, so its length is its width.
                line.extend(std::iter::repeat_n(' ', column.saturating_sub(line.len())));
                line.push(source.letter());
                marks_here += 1;
            } else {
                text.push_str(grapheme);
                sources.extend(std::iter::repeat_n(source.letter(), usize::from(*width)));
                column += usize::from(*width);
                marks_here = 0;
            }
        }

        let mut lines = vec![text, sources];
        lines.extend(marks);
        lines
    }
}
