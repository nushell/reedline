//! What a click means: from what the frame has under the pointer to a place
//! in the editing buffer.

use unicode_segmentation::UnicodeSegmentation;

use super::grid::{Hit, Source};

/// The byte of `buffer` a click on `hit` puts the cursor on, `None` when
/// the click is no place in the buffer.
///
/// `buffer` is the editor's text, the one the frame's indices count the
/// graphemes of. An index past its last grapheme, as a buffer edited since
/// the paint can leave, is the end of it.
///
/// ```text
/// on a buffer grapheme            its first byte
/// on the hint, or past its end    the end of the buffer
/// past the end of a buffer row    after the row's last grapheme, but
///                                 before it when it is the line break,
///                                 which is the end of that line
/// prompt, indicator, continuation nothing
/// status line, footer             nothing
/// right prompt                    nothing
/// menu                            nothing
/// ```
///
/// A click on a menu picks one of its entries and is no place in the
/// buffer. Whoever asks has to take it to the menu before coming here, with
/// the row inside the frame's [`MenuArea`](super::grid::MenuArea).
///
/// A row of the buffer that is no end of a line ends in a grapheme that
/// wrapped, with a column left over where a wide one did not fit. A click
/// there goes before the grapheme the next row starts with.
pub(crate) fn click_offset(hit: Hit, buffer: &str) -> Option<usize> {
    let offset_of = |index: usize| {
        buffer
            .grapheme_indices(true)
            .nth(index)
            .map_or(buffer.len(), |(offset, _)| offset)
    };
    match hit {
        Hit::On(Source::Buffer(index)) => Some(offset_of(index)),
        Hit::After(Source::Buffer(index)) => {
            let is_line_break = buffer
                .graphemes(true)
                .nth(index)
                .is_some_and(|grapheme| matches!(grapheme, "\n" | "\r\n"));
            Some(offset_of(if is_line_break { index } else { index + 1 }))
        }
        Hit::On(Source::BufferEnd | Source::Hint)
        | Hit::After(Source::BufferEnd | Source::Hint) => Some(buffer.len()),
        // Named one by one, so that a new source has to say here what a
        // click on it means.
        Hit::On(
            Source::Prompt
            | Source::Indicator
            | Source::Continuation
            | Source::Status
            | Source::Footer
            | Source::RightPrompt
            | Source::Escape
            | Source::Mark
            | Source::Menu,
        )
        | Hit::After(
            Source::Prompt
            | Source::Indicator
            | Source::Continuation
            | Source::Status
            | Source::Footer
            | Source::RightPrompt
            | Source::Escape
            | Source::Mark
            | Source::Menu,
        ) => None,
    }
}
