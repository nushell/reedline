#![allow(dead_code)]
mod builder;
mod click;
mod grid;
mod layout;
mod map;
mod style;
#[cfg(test)]
mod tests;
mod token;
mod write;

pub(crate) use click::click_offset;
#[cfg(test)]
pub(crate) use grid::Source;
pub(crate) use grid::{Frame, Hit, Position};
pub(crate) use layout::{layout, BufferText, LayoutInput, Marks, MenuSlot, Span};
#[cfg(test)]
pub(crate) use map::region_map_of;
pub(crate) use write::{make_room, write_frame};
