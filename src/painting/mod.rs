mod frame;
mod painter;
mod prompt_lines;
mod styled_text;
#[cfg(test)]
mod test_screen;
mod utils;

#[cfg(test)]
pub(crate) use frame::region_map_of;
pub(crate) use frame::Span;
pub(crate) use painter::FrameClick;
pub use painter::{Painter, TerminalTakenSignal};
pub(crate) use painter::{PainterSuspendedState, W};
pub(crate) use prompt_lines::PromptLines;
pub(crate) use styled_text::continue_hint_lines;
pub use styled_text::StyledText;
#[cfg(test)]
pub(crate) use test_screen::{semantic_marks, without_redraw};
pub(crate) use utils::{
    escape_control, escape_control_keep_sgr, estimate_single_line_wraps, hint_after, line_width,
    sgr_len,
};
