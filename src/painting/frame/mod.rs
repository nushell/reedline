mod builder;
mod click;
mod grid;
mod layout;
#[cfg(test)]
mod map;
mod style;
#[cfg(test)]
mod tests;
mod token;
mod write;

pub(crate) use click::click_offset;
pub(crate) use grid::{rows_in, Frame, Hit, Position, Source};
pub(crate) use layout::{
    kept_menu_rows, layout, rows_of, BufferText, LayoutInput, Marks, MenuSlot, Span,
};
#[cfg(test)]
pub(crate) use map::region_map_of;
pub(crate) use write::{
    any_may_run_over, make_room, rows_above_cursor_after_reflow, rows_drawn, write_frame, OnScreen,
    Place, Room,
};
