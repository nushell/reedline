//! Tests for the frame painter, one module per source file beside this one.

use crate::painting::frame::grid::{Frame, Row, Source};

mod builder;
mod cell_style;
mod click;
mod grid;
mod layout;
mod map;
mod menu;
mod place;
mod style;
mod token;
mod write;

/// Each row's graphemes joined, with the escapes that are cells. A style
/// is none and is not in it.
fn texts(frame: &Frame) -> Vec<String> {
    frame
        .rows
        .iter()
        .map(|row| row.cells.iter().map(|c| c.grapheme.as_str()).collect())
        .collect()
}

/// The buffer index of each cell in `row`, `None` for a cell that is not
/// buffer text.
fn indices(row: &Row) -> Vec<Option<usize>> {
    sources(row)
        .into_iter()
        .map(|source| match source {
            Source::Buffer(index) => Some(index),
            _ => None,
        })
        .collect()
}

/// The source of each cell in `row`.
fn sources(row: &Row) -> Vec<Source> {
    row.cells.iter().map(|c| c.source).collect()
}
