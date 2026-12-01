//! The frame painter: lay the paint out as a `Frame` first, then draw it
//! from the prompt's anchor row.
//!
//! The streaming painter in `painter.rs` still draws what the frame cannot
//! yet, see [`Painter::frame_can_paint`]. Each of its conditions goes away
//! as the frame learns to draw that part, and the streaming painter with
//! the last of them.

use nu_ansi_term::Style;

use crate::painting::frame::{
    click_offset, layout, make_room, write_frame, Frame, Hit, LayoutInput, Position,
};

use super::*;

/// The frame of the last paint and where it is on screen, kept to turn a
/// click on a screen cell into the cell of the frame drawn there.
///
/// It says where things are only for as long as the screen still shows that
/// paint, and nothing tells the painter when it stops: a resize, external
/// output above the prompt, a host command. So the frame is kept together
/// with the state it was drawn in, the anchor row and the screen size, and
/// [`Painter::painted_frame`], the one way to it, hands it out only while
/// the painter still holds that state. Whatever draws outside a paint
/// already has to move or invalidate the anchor for the next paint to land
/// right (see [`PromptStartRow`]), thus it needs no second thing to
/// remember here. The next paint itself replaces the frame or, drawn by
/// the streaming painter, drops it: [`Painter::repaint_buffer`] takes it
/// before either painter runs.
pub(super) struct PaintedFrame {
    frame: Frame,
    /// The first frame row shown.
    top: u16,
    /// The screen row that row was drawn on, which is the prompt's anchor.
    anchor: u16,
    /// Columns and rows of the screen it was drawn on.
    size: (u16, u16),
}

/// The prompt's own parts as the layout draws them, colored while coloring
/// is on. Escapes stay in the strings: the layout keeps each where it was
/// written, and `write_frame` sends it with its row.
struct PromptParts {
    left: String,
    indicator: String,
    continuation: String,
}

impl PromptParts {
    /// Colored as the streaming painter colors them: the left prompt and the
    /// indicator each in their color, reset before the buffer, and the
    /// continuation in the multiline color.
    fn new(prompt: &dyn Prompt, lines: &PromptLines, use_ansi_coloring: bool) -> Self {
        if !use_ansi_coloring {
            return Self {
                left: lines.prompt_str_left.to_string(),
                indicator: lines.prompt_indicator.to_string(),
                continuation: lines.continuation.to_string(),
            };
        }
        Self {
            left: format!(
                "{}{}",
                prompt.get_prompt_color().prefix(),
                lines.prompt_str_left
            ),
            indicator: format!(
                "{}{}\x1b[0m",
                prompt.get_indicator_color().prefix(),
                lines.prompt_indicator
            ),
            continuation: Style::new()
                .fg(prompt.get_prompt_multiline_color())
                .paint(&*lines.continuation)
                .to_string(),
        }
    }
}

impl Painter {
    /// Whether this paint can go through the frame layout, which draws the
    /// prompt, the buffer and the hint, and nothing else yet.
    pub(super) fn frame_can_paint(
        &self,
        lines: &PromptLines,
        menu: Option<&ReedlineMenu>,
        reserved_status_rows: u16,
        reserved_footer_rows: u16,
    ) -> bool {
        self.paints_frames
            && menu.is_none()
            && reserved_status_rows == 0
            && reserved_footer_rows == 0
            && lines.prompt_str_right.is_empty()
            && self.semantic_markers.is_none()
    }

    /// Lay the paint out as a frame and draw it from the anchor row.
    pub(super) fn repaint_frame(
        &mut self,
        prompt: &dyn Prompt,
        lines: &PromptLines,
        prompt_mode: PromptEditMode,
        use_ansi_coloring: bool,
        cursor_config: &Option<CursorConfig>,
    ) -> Result<()> {
        let parts = PromptParts::new(prompt, lines, use_ansi_coloring);
        let (before, after) = lines.frame_buffer();
        let input = LayoutInput {
            prompt_left: &parts.left,
            indicator: &parts.indicator,
            continuation: &parts.continuation,
            before,
            after,
            hint: lines.hint,
            status: "",
            footer: "",
            width: self.screen_width(),
        };

        let width = input.width;
        let frame = layout(&input);

        // As `repaint_buffer` starts, with the frame's own row counts. The
        // layout above is pure, so the reset and the hide are still the
        // first bytes out. Everything that asks the terminal runs in there,
        // before anything is drawn. Its reconcile can grow the height, which
        // moves `top`, so it is worked out again after.
        let top = frame.viewport_top(self.screen_height());
        self.begin_paint(
            frame.prompt_rows(),
            frame.cursor().row.saturating_sub(top).saturating_add(1),
        )?;

        let height = self.screen_height();
        let top = frame.viewport_top(height);
        let visible = frame.height().saturating_sub(top).min(height);

        // No synchronized update of its own, as in `repaint_buffer` (#1302).
        // One `print_external_message` left open is still ended below.
        let painted = (|| -> Result<()> {
            let room = make_room(self.prompt_start_row.last_known_row(), visible, height);
            if room.scroll > 0 {
                self.queue_universal_scroll(room.scroll)?;
            }
            self.prompt_start_row.mark_verified(room.anchor);

            write_frame(&frame, top, room.anchor, width, height, &mut self.stdout)?;
            self.record_frame_exit(&frame, lines, height);
            self.painted_frame = Some(PaintedFrame {
                frame,
                top,
                anchor: room.anchor,
                size: (width, height),
            });

            let shape = cursor_config
                .as_ref()
                .and_then(|shapes| shapes.shape_for(&prompt_mode));
            if let Some(shape) = shape {
                self.stdout.queue(shape)?;
            }
            self.stdout.queue(cursor::Show)?;
            self.cursor_hidden = false;
            Ok(())
        })();
        let ended = self.end_frame().and_then(|()| self.stdout.flush());
        painted.and(ended)
    }

    /// The frame of the last paint, while the screen still shows it: the
    /// last paint was a frame paint, and the anchor and the screen size are
    /// the ones it was drawn with. See [`PaintedFrame`].
    ///
    /// An anchor that is only [`PromptStartRow::Stale`] still counts while
    /// it names the same row. An idle callback leaves it stale on every
    /// poll, and stale says the row has to be checked before the next
    /// paint, not that it moved.
    fn painted_frame(&self) -> Option<&PaintedFrame> {
        let painted = self.painted_frame.as_ref()?;
        let anchored = matches!(
            self.prompt_start_row,
            PromptStartRow::Verified(row) | PromptStartRow::Stale(row) if row == painted.anchor
        );
        (anchored && self.terminal_size == painted.size).then_some(painted)
    }

    /// What the last frame paint drew on the screen cell `(column, row)`,
    /// `None` where it drew nothing, off the screen, and when the last
    /// paint was not a frame paint or is no longer what the screen shows.
    pub(super) fn frame_hit(&self, column: u16, row: u16) -> Option<Hit> {
        let painted = self.painted_frame()?;
        let (width, height) = painted.size;
        if column >= width || row >= height {
            return None;
        }
        let below_anchor = row.checked_sub(painted.anchor)?;
        painted.frame.hit(Position {
            row: painted.top.checked_add(below_anchor)?,
            col: column,
        })
    }

    /// The byte of `buffer` a click on the screen cell `(column, row)` puts
    /// the cursor on, mapped through the frame of the last paint.
    ///
    /// The outer `None` says the screen does not show a frame paint, and
    /// the click is for the streaming painter's layout to map. The inner
    /// one says the click is on nothing the cursor can go to: the prompt,
    /// the continuation, an empty part of the screen.
    pub(crate) fn click_in_frame(
        &self,
        column: u16,
        row: u16,
        buffer: &str,
    ) -> Option<Option<usize>> {
        self.painted_frame()?;
        Some(
            self.frame_hit(column, row)
                .and_then(|hit| click_offset(hit, buffer)),
        )
    }

    /// Keep what the exit and suspend paths read after a frame paint, as
    /// `repaint_buffer` keeps it after its own.
    fn record_frame_exit(&mut self, frame: &Frame, lines: &PromptLines, height: u16) {
        self.last_required_lines = frame.height();
        self.large_buffer = frame.height() > height;
        // No right prompt reaches a frame paint yet.
        self.exit_right_prompt = None;
        // The streaming layout of an earlier paint is no longer on screen.
        // Clicks map through the frame, see `Painter::click_in_frame`.
        self.last_layout = None;
        let after_cursor = lines
            .exit_after_cursor
            .as_ref()
            .unwrap_or(&lines.after_cursor);
        self.after_cursor_lines = (!after_cursor.is_empty()).then(|| after_cursor.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DefaultPrompt;
    use pretty_assertions::assert_eq;

    fn parts(use_ansi_coloring: bool) -> PromptParts {
        let prompt = DefaultPrompt::default();
        let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, "", "", "");
        PromptParts::new(&prompt, &lines, use_ansi_coloring)
    }

    #[test]
    fn without_coloring_the_parts_are_the_prompts_own() {
        let prompt = DefaultPrompt::default();
        let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, "", "", "");
        let parts = parts(false);
        assert_eq!(parts.left, lines.prompt_str_left);
        assert_eq!(parts.indicator, lines.prompt_indicator);
        assert_eq!(parts.continuation, lines.continuation);
    }

    #[test]
    fn with_coloring_each_part_opens_its_color_and_the_indicator_resets() {
        let prompt = DefaultPrompt::default();
        let parts = parts(true);
        assert!(parts
            .left
            .starts_with(&prompt.get_prompt_color().prefix().to_string()));
        assert!(parts
            .indicator
            .starts_with(&prompt.get_indicator_color().prefix().to_string()));
        // The buffer after it is drawn in its own style, not the prompt's.
        assert!(parts.indicator.ends_with("\x1b[0m"));
        assert!(parts
            .continuation
            .starts_with(&prompt.get_prompt_multiline_color().prefix().to_string()));
    }

    /// What one paint of a prompt, a buffer and a hint emits, which is a
    /// paint the frame can draw. `frames` sets the switch, and `None` leaves
    /// it as [`Painter::new`] made it.
    fn paint_of_prompt_buffer_and_hint(frames: Option<bool>) -> String {
        let prompt = DefaultPrompt::new(
            crate::DefaultPromptSegment::Basic(String::from("p")),
            crate::DefaultPromptSegment::Empty,
        );
        let lines = PromptLines::new(&prompt, PromptEditMode::Default, None, "ec", "ho", " hint");
        let mut painter = Painter::new(W::capture());
        painter.terminal_size = (20, 10);
        painter.term_is_dumb = false;
        painter.prompt_start_row.mark_verified(0);
        if let Some(frames) = frames {
            painter.set_paints_frames(frames);
        }
        painter
            .repaint_buffer(&prompt, &lines, PromptEditMode::Default, None, true, &None)
            .expect("repaint_buffer failed");
        String::from_utf8_lossy(painter.stdout.captured()).into_owned()
    }

    #[test]
    fn a_new_painter_does_not_paint_frames() {
        assert!(!Painter::new(W::capture()).paints_frames());
    }

    /// The switch is off unless the host turns it on, and off means the
    /// streaming painter's bytes, not the same screen by another route.
    #[test]
    fn without_the_switch_a_paint_emits_what_the_streaming_painter_does() {
        let streaming = paint_of_prompt_buffer_and_hint(Some(false));
        let frame = paint_of_prompt_buffer_and_hint(Some(true));
        assert_ne!(frame, streaming, "the paint never reached the frame");

        assert_eq!(paint_of_prompt_buffer_and_hint(None), streaming);
    }
}
