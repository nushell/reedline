//! Painting: lay the paint out as a `Frame` first, then draw it from the
//! prompt's anchor row.

use crate::MenuPlacement;
use nu_ansi_term::Style;
use std::{
    borrow::Cow,
    ops::Range,
    time::{Duration, Instant},
};

/// How long the prompt goes without a paint before the next one asks the
/// terminal where the cursor is, see [`Painter::check_screen_after_a_pause`].
/// Long enough that typing never waits on a query, short enough that the
/// keystroke after a clear done in the terminal finds it.
pub(super) const IDLE_BEFORE_SCREEN_CHECK: Duration = Duration::from_secs(1);

use crate::painting::frame::{
    any_may_run_over, click_offset, layout, make_room, rows_above_cursor_after_reflow, rows_drawn,
    rows_in, rows_of, write_frame, Frame, Hit, LayoutInput, Marks, MenuSlot, OnScreen, Place,
    Position, Room, Source,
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
/// remember here. The next paint itself replaces the frame:
/// [`Painter::repaint_frame`] takes it before it draws.
///
/// The next paint also writes over it: only the lines that differ
/// from this frame are sent. That asks more than a click does, which only
/// needs the prompt to be where it was. The cells have to be the ones this
/// paint wrote, so on top of the anchor and the size nothing may have gone
/// to the terminal since, see [`Painter::frame_is_still_on_screen`].
pub(super) struct PaintedFrame {
    pub(super) frame: Frame,
    /// The frame rows shown, as [`rows_to_show`] chose them. A row the
    /// frame holds and did not show, as a status line without room, is not
    /// on screen to be clicked.
    shown: Range<u16>,
    /// The screen row the first of them was drawn on, which is the
    /// prompt's anchor.
    anchor: u16,
    /// Columns and rows of the screen it was drawn on.
    size: (u16, u16),
    /// The size the terminal gave when it was drawn, `None` where it gave
    /// none. Not always `size`, whose height may be a measured one, and
    /// what tells of a window resized before the event of it is read.
    reported: Option<(u16, u16)>,
    /// How many of the rows shown were drawn, which is all the screen had
    /// rows for.
    rows: u16,
    /// The rows the screen is known to have from the first one drawn: the
    /// most a paint made room for since the prompt was last drawn in full.
    /// Rows below a frame that got shorter are still there.
    room: u16,
    /// What `W::writes` said when the paint was flushed.
    writes: u64,
    /// When the paint was flushed, or last found still on screen. See
    /// [`Painter::check_screen_after_a_pause`].
    flushed: Instant,
    /// Whether the terminal was resized since and has laid the rows out
    /// again on its own. The cells are then no longer where the paint put
    /// them, even on a screen that is back to the size it was drawn on.
    reflowed: bool,
    /// The semantic mark the paint sent last, which is what the terminal
    /// takes the cells of the next one for until it is sent another.
    pen: Option<String>,
    /// The frame rows above this one are in scrollback, sent there by this
    /// paint or one before it of the same prompt. Never less than
    /// `shown.start`, and kept as the frame gets shorter: a row that is in
    /// scrollback stays there, and is not sent a second time when the
    /// frame grows past it again.
    in_history: u16,
}

/// What the frame of the next paint has above its menu, measured before the
/// menu sizes itself. See [`Painter::measure_block_under_menu`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockUnderMenu {
    /// Where the cursor is, as `Menu::set_cursor_pos` takes it: the column,
    /// and the row counted from the prompt's last row.
    pub(crate) cursor: (u16, u16),
    /// Rows from the first row of the prompt down to the cursor's, which
    /// is the row the status line or the menu starts below.
    pub(crate) rows: u16,
}

/// What a click on a screen cell means, as the frame on screen answers it.
/// See [`Painter::click_in_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameClick {
    /// A place in the buffer: the byte the cursor goes to.
    Buffer(usize),
    /// A place in the open menu, as `Menu::selection_at` takes it. Which
    /// entry is there, if any, only the menu can say.
    Menu {
        /// The screen column clicked.
        column: u16,
        /// The row clicked, counted from the first row of the menu.
        row: u16,
        /// Columns of the screen the menu was drawn on.
        columns: u16,
        /// Rows the menu was asked to draw at most.
        rows: u16,
    },
    /// Nothing a click can mean: the prompt, an empty part of the screen,
    /// or anything but the menu while one is open.
    Nothing,
}

/// The prompt's own parts as the layout draws them, colored while coloring
/// is on. The colors go in as escapes in the strings: the layout makes
/// them the style of the cells, and `write_frame` sends each cell in its
/// style. A style holds until a string ends it, so each part that must
/// not color the next ends in a reset.
struct PromptParts {
    left: String,
    indicator: String,
    continuation: String,
    right: String,
}

impl PromptParts {
    /// The left prompt and the indicator each in their color, reset before
    /// the buffer, the continuation in the multiline color, and the right
    /// prompt in its own with a reset after, since the buffer is written
    /// next.
    fn new(
        prompt: &dyn Prompt,
        left: &str,
        indicator: &str,
        continuation: &str,
        right: &str,
        use_ansi_coloring: bool,
    ) -> Self {
        if !use_ansi_coloring {
            return Self {
                left: left.to_string(),
                indicator: indicator.to_string(),
                continuation: continuation.to_string(),
                right: right.to_string(),
            };
        }
        Self {
            left: format!("{}{}", prompt.get_prompt_color().prefix(), left),
            indicator: format!(
                "{}{}\x1b[0m",
                prompt.get_indicator_color().prefix(),
                indicator
            ),
            continuation: Style::new()
                .fg(prompt.get_prompt_multiline_color())
                .paint(continuation)
                .to_string(),
            right: match right {
                "" => String::new(),
                _ => format!("{}{right}\x1b[0m", prompt.get_prompt_right_color().prefix()),
            },
        }
    }
}

/// The semantic markers of one paint, as the sequences the layout puts into
/// the frame. See [`Painter::paint_marks`].
#[derive(PartialEq, Eq)]
struct PaintMarks {
    prompt: String,
    input: String,
    continuation: String,
    right: String,
}

impl PaintMarks {
    fn borrowed(&self) -> Marks<'_> {
        Marks {
            prompt: &self.prompt,
            input: &self.input,
            continuation: &self.continuation,
            right: &self.right,
        }
    }
}

/// The status line or the footer as the layout draws it: `text` when it
/// has `rows` set aside, nothing without, since a paint that reserved none
/// draws none whatever its lines carry.
///
/// With coloring a reset follows each of the two, so a style the status
/// line leaves open does not run into the footer.
fn reserved_rows_text(text: &str, rows: u16, use_ansi_coloring: bool) -> Cow<'_, str> {
    match (rows > 0 && !text.is_empty(), use_ansi_coloring) {
        (false, _) => Cow::Borrowed(""),
        (true, false) => Cow::Borrowed(text),
        (true, true) => Cow::Owned(format!("{text}\x1b[0m")),
    }
}

/// The rows of `frame` to show on a screen `height` rows tall, given that
/// scrollback holds its rows above `in_history` already.
///
/// [`Frame::viewport`] puts the cursor's row on the screen's last row. A
/// frame that got shorter would then move the rows shown up into the ones
/// in scrollback, and draw them a second time below their first copy. A
/// terminal has no way to take a row out of scrollback, so they are not
/// shown again: the frame starts on its first row not sent there, and the
/// screen rows below it are left blank, as a terminal leaves them below
/// text it scrolled. Only the cursor's row comes first, so a cursor moved
/// up among them shows them, and the next paint below draws over them.
fn rows_to_show(frame: &Frame, height: u16, in_history: u16) -> Range<u16> {
    let shown = frame.viewport(height);
    if frame.cursor().row < in_history {
        return shown;
    }
    shown.start.max(in_history)..shown.end
}

impl PaintedFrame {
    /// The place in the frame that is drawn on the screen cell
    /// `(column, row)`, `None` off the screen and on a screen row that
    /// shows no row of the frame.
    fn position_of(&self, column: u16, row: u16) -> Option<Position> {
        let (width, height) = self.size;
        if column >= width || row >= height {
            return None;
        }
        let below_anchor = row.checked_sub(self.anchor)?;
        let frame_row = self.shown.start.checked_add(below_anchor)?;
        self.shown.contains(&frame_row).then_some(Position {
            row: frame_row,
            col: column,
        })
    }

    /// Where the paint left the terminal's cursor, the row counted from
    /// the first one drawn: where the frame has it, as far as the screen
    /// goes, since a terminal stops a move at its last row and column.
    fn cursor(&self) -> Position {
        let (width, height) = self.size;
        let cursor = self.frame.cursor();
        let last_row = height.saturating_sub(1).saturating_sub(self.anchor);
        Position {
            row: cursor.row.saturating_sub(self.shown.start).min(last_row),
            col: cursor.col.min(width.saturating_sub(1)),
        }
    }
}

impl Painter {
    /// Lay out what the next paint draws above an open menu, and answer
    /// from that frame what a menu asks before it sizes itself.
    ///
    /// A menu is told where the cursor is and asks the painter how many
    /// rows it has, in `Menu::update_working_details`, before the paint.
    /// The block is laid out as the paint will lay it out: the prompt with
    /// `indicator` in place of the one in `lines` when a menu shows its
    /// own, and the buffer down to the cursor's row, since a menu covers
    /// what is below it. One layout more, on a paint with an active menu
    /// only, of a buffer that is rendered already.
    ///
    /// The cursor and the rows are returned for the engine, which sizes
    /// the status line from them. For the menu
    /// [`Painter::remaining_lines_after_scroll`] answers from the rows
    /// down to the cursor's until the paint, and the prompt's height is
    /// this layout's.
    ///
    /// `placement` is the menu's. Under one that keeps to a rectangle,
    /// [`MenuPlacement::Anchored`], the lines below the cursor's stay in
    /// the block, and the status line goes below them: the rows returned
    /// count them. The menu still starts under the cursor's row.
    pub(crate) fn measure_block_under_menu(
        &mut self,
        prompt: &dyn Prompt,
        lines: &PromptLines,
        indicator: Option<&str>,
        placement: MenuPlacement,
        use_ansi_coloring: bool,
    ) -> BlockUnderMenu {
        let parts = PromptParts::new(
            prompt,
            &lines.prompt_str_left,
            indicator.unwrap_or(&lines.prompt_indicator),
            &lines.continuation,
            "",
            use_ansi_coloring,
        );
        let (before, after) = lines.frame_buffer();
        // A menu of no rows: only what it displaces is asked for.
        let no_menu = |_rows: u16, _columns: u16| String::new();
        let frame = layout(&LayoutInput {
            prompt_left: &parts.left,
            indicator: &parts.indicator,
            continuation: &parts.continuation,
            before,
            after,
            hint: "",
            status: "",
            footer: "",
            prompt_right: "",
            right_prompt_on_last_line: false,
            right_margin: self.right_prompt_margin,
            marks: None,
            menu: Some(MenuSlot {
                wanted: 0,
                min: 0,
                draw: &no_menu,
                columns: MenuSlot::columns_of(placement),
            }),
            width: self.screen_width(),
            height: self.screen_height(),
        });
        let cursor = frame.cursor();
        let rows = frame.block_rows();
        self.prompt_height = frame.prompt_rows();
        self.block_under_menu = Some(cursor.row.saturating_add(1));
        BlockUnderMenu {
            cursor: (
                cursor.col,
                cursor
                    .row
                    .saturating_sub(frame.prompt_rows().saturating_sub(1)),
            ),
            rows,
        }
    }

    /// Rows of the block the next paint draws with no menu open: the prompt,
    /// the buffer and the hint, laid out as the paint lays them out.
    ///
    /// For the engine, which sizes the status line and the prompt footer
    /// from them before it asks for either. One layout more, on a paint
    /// that has one of the two to show only.
    pub(crate) fn measure_block_rows(
        &self,
        prompt: &dyn Prompt,
        lines: &PromptLines,
        use_ansi_coloring: bool,
    ) -> u16 {
        let parts = PromptParts::new(
            prompt,
            &lines.prompt_str_left,
            &lines.prompt_indicator,
            &lines.continuation,
            // As the paint: none on a terminal that cannot place the cursor.
            if self.term_is_dumb {
                ""
            } else {
                &lines.prompt_str_right
            },
            use_ansi_coloring,
        );
        let (before, after) = lines.frame_buffer();
        layout(&LayoutInput {
            prompt_left: &parts.left,
            indicator: &parts.indicator,
            continuation: &parts.continuation,
            before,
            after,
            hint: lines.hint,
            status: "",
            footer: "",
            prompt_right: &parts.right,
            right_prompt_on_last_line: lines.right_prompt_on_last_line,
            right_margin: self.right_prompt_margin,
            marks: None,
            menu: None,
            width: self.screen_width(),
            height: self.screen_height(),
        })
        .block_rows()
    }

    /// Rows `text` takes as a status line or a footer of a frame, wrapping
    /// included: what the layout counts, for the engine to set aside.
    pub(crate) fn frame_rows_of(&self, text: &str) -> u16 {
        rows_of(text, self.screen_width())
    }

    /// The semantic markers a frame painted now carries, `None` while
    /// markers are off.
    ///
    /// The one before the prompt is [`Painter::primary_prompt_marker`]'s
    /// choice: the full prompt start for a prompt the terminal holds no
    /// mark of, the repaint marker after. So the answer changes when the
    /// prompt is found on another row.
    ///
    /// Prompt starts are the [reflowed](SemanticPromptMarkers::reflowed_prompt_start)
    /// ones, since the frame draws over the prompt where a resize's reflow
    /// left it.
    fn paint_marks(&self) -> Option<PaintMarks> {
        let markers = self.semantic_markers.as_deref()?;
        Some(PaintMarks {
            prompt: self.primary_prompt_marker()?,
            input: markers.command_input_start().into_owned(),
            continuation: markers
                .reflowed_prompt_start(PromptKind::Secondary)
                .into_owned(),
            right: markers.prompt_start(PromptKind::Right).into_owned(),
        })
    }

    /// Lay the paint out as a frame and draw it from the anchor row.
    ///
    /// `reserved_status_rows` and `reserved_footer_rows` are what the paint
    /// set aside for the status line and the footer. They only say whether
    /// each is drawn: how many rows it takes is the layout's to count, and
    /// whether those fit the screen is [`Frame::viewport`]'s to say.
    ///
    /// An open `menu` is handed to the layout as the rows it books, the
    /// rows it needs and its `menu_string`, see [`MenuSlot`]. The layout
    /// chooses its area and asks for exactly that.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn repaint_frame(
        &mut self,
        prompt: &dyn Prompt,
        lines: &PromptLines,
        prompt_mode: PromptEditMode,
        menu: Option<&ReedlineMenu>,
        reserved_status_rows: u16,
        reserved_footer_rows: u16,
        use_ansi_coloring: bool,
        cursor_config: &Option<CursorConfig>,
    ) -> Result<()> {
        // Every field by name and none left to `..`. A part added to what a
        // paint carries has to be drawn here, or this does not compile: the
        // first version of this never drew the prompt footer, since nothing
        // made it look.
        let PromptLines {
            prompt_str_left,
            prompt_indicator,
            continuation,
            hint,
            status,
            footer,
            // Drawn through `frame_buffer`, which picks between these two
            // and `bare_buffer`.
            before_cursor: _,
            after_cursor: _,
            bare_buffer: _,
            // Not drawn: `record_frame_exit` keeps it for the exit path.
            exit_after_cursor: _,
            prompt_str_right,
            right_prompt_on_last_line,
        } = lines;

        let parts = PromptParts::new(
            prompt,
            prompt_str_left,
            prompt_indicator,
            continuation,
            // A terminal that cannot place the cursor gets none.
            if self.term_is_dumb {
                ""
            } else {
                prompt_str_right
            },
            use_ansi_coloring,
        );
        let status = reserved_rows_text(status, reserved_status_rows, use_ansi_coloring);
        let footer = reserved_rows_text(footer, reserved_footer_rows, use_ansi_coloring);
        let (before, after) = lines.frame_buffer();
        let width = self.screen_width();
        let right_margin = self.right_prompt_margin;
        // Without coloring whatever a menu left of its SGR is taken out,
        // once for every menu.
        let draw_menu = |rows: u16, _columns: u16| {
            let text = menu.map_or_else(String::new, |menu| {
                menu.menu_string(rows, use_ansi_coloring)
            });
            match use_ansi_coloring {
                true => text,
                false => plain_menu_text(&text).into_owned(),
            }
        };
        let slot = menu.map(|menu| MenuSlot {
            wanted: menu.menu_required_lines(width),
            min: menu.min_rows(),
            draw: &draw_menu,
            columns: MenuSlot::columns_of(menu.placement(use_ansi_coloring)),
        });
        let lay_out_with = |marks: &Option<PaintMarks>, height: u16, menu| {
            layout(&LayoutInput {
                prompt_left: &parts.left,
                indicator: &parts.indicator,
                continuation: &parts.continuation,
                before,
                after,
                hint,
                status: &status,
                footer: &footer,
                prompt_right: &parts.right,
                right_prompt_on_last_line: *right_prompt_on_last_line,
                right_margin,
                marks: marks.as_ref().map(PaintMarks::borrowed),
                menu,
                width,
                height,
            })
        };
        let lay_out = |marks: &Option<PaintMarks>, height: u16| lay_out_with(marks, height, slot);

        let mut marks = self.paint_marks();
        let height_before = self.screen_height();
        let mut frame = lay_out(&marks, height_before);

        // As `repaint_buffer` starts, with the frame's own row counts. The
        // layout above is pure, so the reset and the hide are still the
        // first bytes out. Everything that asks the terminal runs in there,
        // before anything is drawn. Its reconcile can grow the height, which
        // changes the rows shown, so they are worked out again after.
        let sent = |painted: &Option<PaintedFrame>| painted.as_ref().map_or(0, |p| p.in_history);
        let shown = rows_to_show(&frame, height_before, sent(&self.painted_frame));
        self.begin_paint(
            frame.prompt_rows(),
            frame
                .cursor()
                .row
                .saturating_sub(shown.start)
                .saturating_add(1),
        )?;

        // A block held to a row needs the row it is on now. Asked for here,
        // since the answer can grow the height too, and the block is placed
        // by that.
        if self.prompt_anchor != PromptAnchor::Flow {
            self.settle_floating_anchor();
        }

        // The reconcile can also find the prompt on another row, and then
        // the full prompt start is due again. The marks take no column, so
        // the frame laid out again has the rows and the cursor of the first.
        // A height that grew changes the area of a menu, and nothing else.
        let marks_now = self.paint_marks();
        let height = self.screen_height();
        if marks_now != marks || (slot.is_some() && height != height_before) {
            marks = marks_now;
            frame = lay_out(&marks, height);
        }

        let shown = rows_to_show(&frame, height, sent(&self.painted_frame));
        let visible = rows_in(&shown);
        // A menu covers the rows below the cursor's, and they are drawn
        // again when it closes. Room is made for them now, with the menu
        // open, so that closing it scrolls nothing: the screen moves once,
        // when the menu opens, and by no more than the taller of the two
        // frames needs. One more layout, on a paint with a menu only.
        let without_menu = match slot {
            Some(_) => rows_in(&lay_out_with(&marks, height, None).viewport(height)),
            None => visible,
        };
        let room_for = visible.max(without_menu);

        // No synchronized update of its own, as in `repaint_buffer` (#1302).
        // One `print_external_message` left open is still ended below.
        //
        // A row a terminal may run past the margin, where it draws a
        // grapheme wider than the frame counts, takes the rows below it a
        // row down, and moves counted from the cursor stay a row off from
        // then on. Written by screen row, each row is reached on its own
        // and the next one written over what ran onto it. A prompt drawn
        // from the cursor asks for its row for that, once: it keeps it
        // after. One the terminal does not answer for stays drawn from the
        // cursor.
        let runs_over = any_may_run_over(&frame, &shown, width);
        if runs_over {
            self.settle_floating_anchor();
        }
        let previous = self.painted_frame.take();
        // Drawn from the cursor, which is this many rows below the first
        // row drawn. The rows count from 0 then, as on a screen where the
        // prompt is on the first row.
        let floating = match self.prompt_start_row {
            PromptStartRow::Floating(below) => Some(below),
            _ => None,
        };
        // Where a block held to a row goes: see `PromptAnchor`. One drawn
        // from the cursor, as on a terminal that does not say where that
        // is, stays in the flow. The paint that ends an entry goes right
        // below the output.
        let anchor_before = self.prompt_start_row.last_known_row();
        let ending_entry = std::mem::take(&mut self.ending_entry);
        let floor = match self.empty_above.take() {
            Some(rows) => anchor_before.saturating_sub(rows),
            None => self.floor_of(anchor_before),
        };
        let placement = self
            .prompt_anchor
            .wanted_row(without_menu.min(height), height)
            .filter(|_| floating.is_none())
            .map(|wanted| if ending_entry { floor } else { wanted })
            .map(|wanted| place_block(wanted, floor, room_for.min(height), height));
        // A scroll takes the rows of the last paint up with it. A block
        // that lands anywhere else has moved over the screen, and the
        // prompt is on another row than the one marked: the full prompt
        // start is due again, on a frame laid out with it.
        let moved = placement
            .is_some_and(|place| place.anchor.checked_add(place.scroll) != Some(anchor_before));
        if moved {
            self.remark_prompt();
            let marks_now = self.paint_marks();
            if marks_now != marks {
                marks = marks_now;
                frame = lay_out(&marks, height);
            }
        }
        self.placed = None;
        let painted = (|| -> Result<()> {
            let mut room = match placement {
                Some(place) => Room {
                    scroll: place.scroll,
                    anchor: place.anchor,
                },
                None => make_room(anchor_before, room_for, height),
            };
            // The rows an anchored block leaves empty above it. Not kept
            // by a paint that sends rows to scrollback, below.
            let mut floor = placement.map(|place| place.floor);
            // The frame before this one is still what the screen shows
            // where the prompt starts on its row, moved up by what is
            // scrolled now: a scroll takes its rows along and leaves blank
            // ones below them.
            let mut previous = previous
                .filter(|painted| room.anchor.checked_add(room.scroll) == Some(painted.anchor));

            // A frame taller than the screen shows its bottom rows. The ones
            // above them that the frame before did not show yet, which is
            // all of a paste that made it this tall in one paint, go to
            // scrollback now, so scrolling back shows the whole of it
            // (#948). What a paint before this one sent there stays, edited
            // or not: scrollback takes no corrections. Without the frame
            // before, as after a resize, what scrollback holds is not known
            // and nothing is sent: a shrink has the terminal scroll the top
            // of the frame there itself.
            let mut scrolled_cursor = None;
            let in_history = previous
                .as_ref()
                .map_or(shown.start, |painted| painted.in_history.max(shown.start));
            // Drawn from the row the frame before starts on, over what it
            // shows there when it got shorter since rows went to scrollback.
            let unsent = previous
                .as_ref()
                .filter(|painted| painted.anchor < height && painted.in_history < shown.start)
                .map(|painted| {
                    (
                        painted.in_history..shown.start,
                        painted.anchor,
                        painted.cursor(),
                    )
                });
            if let Some((rows, anchor, cursor)) = unsent {
                // A frame before that filled the screen and showed nothing
                // scrollback has yet holds the rows to send on the screen's
                // first rows, as a frame grown by a row does. Scrolled off,
                // they reach scrollback, and what is left of it moves up with
                // the screen and is still there to write over.
                let on_top = previous.as_mut().filter(|painted| {
                    painted.anchor == 0
                        && painted.rows == height
                        && painted.in_history == painted.shown.start
                        && rows_in(&rows) <= painted.rows
                });
                if let Some(painted) = on_top {
                    let by = rows_in(&rows);
                    self.queue_universal_scroll(by)?;
                    painted.shown.start += by;
                    painted.rows -= by;
                    scrolled_cursor = Some(Position {
                        row: height.saturating_sub(1),
                        col: 0,
                    });
                } else {
                    if marks.is_some() && rows.start == 0 {
                        self.prompt_marked = true;
                    }
                    let at = match floating {
                        // The screen row of a frame drawn from the cursor is
                        // not known, but line feeds down to a screenful below
                        // its first row leave that row on the screen's first.
                        Some(_) => Place {
                            anchor: 0,
                            cursor: Some(self.feed_down_to(cursor.row, height.saturating_sub(1))?),
                        },
                        None => Place {
                            anchor,
                            cursor: Some(cursor),
                        },
                    };
                    scrolled_cursor =
                        Some(self.scroll_into_history(&frame, rows, at, width, height)?);
                    // The screen is blank now, and the rows shown start on
                    // its first row.
                    previous = None;
                }
                room = make_room(0, room_for, height);
                floor = None;
            }

            let rows = room_for.min(height);
            let cursor = match &previous {
                // Where a scroll above left it
                _ if scrolled_cursor.is_some() => scrolled_cursor,
                // More rows than the prompt had room for so far. They are
                // made from where the cursor is: a line feed for every row
                // down to the last one takes it there, and scrolls the
                // screen where it runs out of rows. That needs no count of
                // the rows below, which is the anchor's, and scrolls by the
                // same rows when the anchor is right.
                // A block held above the last row leaves rows free below it.
                // It is fed past those, down to the last row and from there
                // by what the screen has to scroll.
                Some(painted) if placement.is_some() && room.scroll > 0 => {
                    let below = height.saturating_sub(painted.anchor);
                    let last = below.saturating_add(room.scroll - 1);
                    Some(self.feed_down_to(painted.cursor().row, last)?)
                }
                Some(painted) if rows > painted.room => {
                    Some(self.feed_down_to(painted.cursor().row, rows - 1)?)
                }
                Some(painted) => Some(painted.cursor()),
                // A paint of all rows from the cursor: the rows are made
                // the same way.
                None => match floating {
                    Some(below) => Some(self.feed_down_to(below, rows.saturating_sub(1))?),
                    // Nothing is known of the cursor, so the screen is
                    // scrolled by what the anchor says is missing.
                    None => {
                        if room.scroll > 0 {
                            self.queue_scroll_at_the_real_bottom(room.scroll)?;
                        }
                        // The rows between the output and an anchored
                        // block: a block that moved down left its old rows
                        // there, and on a first paint they hold whatever
                        // the host left below its cursor.
                        for row in floor.unwrap_or(room.anchor)..room.anchor {
                            self.stdout
                                .queue(cursor::MoveTo(0, row))?
                                .queue(Clear(ClearType::UntilNewLine))?;
                        }
                        None
                    }
                },
            };
            let room_made = previous
                .as_ref()
                .map_or(rows, |painted| painted.room.max(rows));
            if floating.is_none() {
                self.prompt_start_row.mark_verified(room.anchor);
            }
            self.placed = floor.map(|floor| Placed {
                floor,
                anchor: room.anchor,
            });

            // The marks a row written on its own may be told again are the
            // one of the input and, once the terminal has the prompt's
            // start, the one of a prompt drawn again.
            let resume: Vec<&str> = marks
                .iter()
                .flat_map(|marks| {
                    let prompt = self.prompt_marked.then_some(marks.prompt.as_str());
                    prompt.into_iter().chain([marks.input.as_str()])
                })
                .collect();
            let on_screen = previous.as_ref().map(|painted| OnScreen {
                frame: &painted.frame,
                top: painted.shown.start,
                rows: painted.rows,
                resume: &resume,
                pen: painted.pen.as_deref(),
            });

            // A frame drawn from below the prompt skips the row that says
            // where the input starts. The rows it does draw are input, so
            // the terminal is told ahead of them. A prompt start that was
            // skipped is not sent: it belongs to its row. Written over the
            // frame before, the writer sees to it itself wherever it writes
            // cells after some it skipped.
            let mut told = None;
            if let Some(marks) = marks.as_ref().filter(|_| on_screen.is_none()) {
                if frame.mark_above(shown.start) == Some(marks.input.as_str()) {
                    self.stdout.queue(Print(&marks.input))?;
                    told = Some(marks.input.clone());
                }
            }
            let pen = write_frame(
                &frame,
                shown.clone(),
                Place {
                    anchor: room.anchor,
                    cursor: cursor.filter(|_| !(runs_over && floating.is_none())),
                },
                on_screen.as_ref(),
                width,
                height,
                &mut self.stdout,
            )?
            .or(told);
            // Only a paint that wrote the first row sent the prompt's
            // marker. Until one does, the full prompt start stays due.
            if marks.is_some() && shown.contains(&0) && room.anchor < height {
                self.prompt_marked = true;
            }
            self.record_frame_exit(&frame, &shown, room.anchor, lines, height);
            let painted = PaintedFrame {
                rows: rows_drawn(&frame, &shown, room.anchor, height),
                room: room_made,
                frame,
                shown,
                anchor: room.anchor,
                size: (width, height),
                reported: self.stdout.size(),
                // Both set once the paint is flushed, below.
                writes: 0,
                flushed: Instant::now(),
                reflowed: false,
                pen,
                in_history,
            };
            if floating.is_some() {
                self.prompt_start_row = PromptStartRow::Floating(painted.cursor().row);
            }
            self.painted_frame = Some(painted);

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
        let painted = painted.and(ended);
        // A paint that failed left the screen as nobody knows.
        match (&painted, &mut self.painted_frame) {
            (Ok(()), Some(frame)) => {
                frame.writes = self.stdout.writes();
                frame.flushed = Instant::now();
            }
            _ => {
                self.painted_frame = None;
                // Nor is the cursor where the paint would have left it.
                self.prompt_start_row.invalidate();
            }
        }
        painted
    }

    /// Draw `rows` of `frame` from `at` and scroll them off the top of the
    /// screen, a screenful at a time, so the terminal keeps them in its
    /// scrollback. Whatever is above `at`'s anchor goes up ahead of them.
    ///
    /// Leaves the screen blank and the cursor on the first column of its
    /// last row, the place it answers, counted from the first row.
    fn scroll_into_history(
        &mut self,
        frame: &Frame,
        rows: Range<u16>,
        mut at: Place,
        width: u16,
        height: u16,
    ) -> Result<Position> {
        let last = Position {
            row: height.saturating_sub(1),
            col: 0,
        };
        let mut start = rows.start;
        while start < rows.end {
            let fit = height.saturating_sub(at.anchor).max(1);
            let end = rows.end.min(start.saturating_add(fit));
            write_frame(frame, start..end, at, None, width, height, &mut self.stdout)?;
            self.queue_universal_scroll(at.anchor.saturating_add(end - start))?;
            start = end;
            at = Place {
                anchor: 0,
                cursor: Some(last),
            };
        }
        Ok(last)
    }

    /// Make the rows of a frame down to `last` from the cursor, which is
    /// on row `from` of it, and say where that leaves the cursor: a line
    /// feed for every row between them, which scrolls the screen where it
    /// runs out of rows. Rows counted from the first one drawn.
    fn feed_down_to(&mut self, from: u16, last: u16) -> Result<Position> {
        self.stdout.queue(Print("\r"))?;
        for _ in from..last {
            self.stdout.queue(Print("\n"))?;
        }
        Ok(Position {
            row: from.max(last),
            col: 0,
        })
    }

    /// Give a prompt drawn from the cursor its screen row, by asking the
    /// terminal where the cursor is: the prompt starts as many rows above
    /// as the last paint left the cursor below its first row.
    ///
    /// For what needs the screen row: a click, which comes with one, and a
    /// prompt whose cursor something else may have moved, where the answer
    /// is taken for where it is drawn next. Does nothing for a prompt that
    /// has its row. One the terminal does not answer for stays drawn from
    /// the cursor, by the rows it had it below its first one, since nothing
    /// better is known.
    pub(crate) fn settle_floating_anchor(&mut self) {
        let (below, trusted) = match self.prompt_start_row {
            PromptStartRow::Floating(below) => (below, true),
            PromptStartRow::FloatingStale(below) => (below, false),
            _ => return,
        };
        // The answer has to count what is queued, as the spaces that start a
        // prompt below output that did not end its line. Should this fail, so
        // does the flush of the paint, which reports it.
        let _ = self.finish_frame();
        match self.measure_cursor_position() {
            Ok(Some((_, cursor_row))) => {
                let row = cursor_row.saturating_sub(below);
                self.prompt_start_row.mark_verified(row);
                // The frame on screen was drawn from row 0 of its own count,
                // and so was the right prompt the exit draws again.
                match &mut self.painted_frame {
                    Some(painted) if trusted => painted.anchor = row,
                    _ => self.painted_frame = None,
                }
                if let Some((_, right)) = &mut self.exit_right_prompt {
                    right.row = right.row.saturating_add(row);
                }
            }
            Ok(None) | Err(_) => {
                self.prompt_start_row = PromptStartRow::Floating(below);
                if !trusted {
                    self.painted_frame = None;
                }
            }
        }
    }

    /// Whether the screen still shows the frame of the last paint, cell for
    /// cell, so that the next one may write over it what differs and skip
    /// the rest.
    ///
    /// It does while nothing was written to the terminal since that paint
    /// was flushed, the screen has the size it was drawn on and was not
    /// resized in between, and the prompt's row is verified and the one it
    /// was drawn from, or the prompt is drawn from the cursor. An anchor
    /// that is stale is not enough here, as it is for a click: stale says
    /// that something the painter does not know of may have drawn.
    ///
    /// What a terminal does to its screen on its own, as when the user
    /// clears it there, is not known to the painter either. A resize, a
    /// clear through reedline and every new prompt paint in full.
    ///
    /// A paint that ran after a resize whose event was not read yet was laid
    /// out for the old width, and the terminal wrapped or cut it at the new
    /// one. Its cells are not where the frame has them, so the paint after
    /// it writes in full too, though the size has not changed since.
    pub(super) fn frame_is_still_on_screen(&self) -> bool {
        self.painted_frame.as_ref().is_some_and(|painted| {
            let anchored = match self.prompt_start_row {
                PromptStartRow::Verified(row) => row == painted.anchor,
                PromptStartRow::Floating(_) => true,
                _ => false,
            };
            anchored
                && !painted.reflowed
                && self.terminal_size == painted.size
                && self.stdout.size() == painted.reported
                && painted
                    .reported
                    .is_none_or(|(width, _)| width == painted.size.0)
                && self.stdout.writes() == painted.writes
        })
    }

    /// Ask the terminal where the cursor is when the prompt went without a
    /// paint for [`IDLE_BEFORE_SCREEN_CHECK`], and start the prompt again
    /// from there if it is not where the last paint left it.
    ///
    /// A clear done in the terminal, as Konsole's `Ctrl+Shift+K` or a tmux
    /// `send-keys -R`, reaches reedline as nothing, and the frame paint
    /// after it would write only the cells that changed onto a blank screen
    /// (#1328). Such a clear comes from the user, so after a pause, and it
    /// sends the cursor home, where a prompt rarely leaves it. Typing never
    /// waits on the query, and a terminal that does not answer is not asked
    /// (see [`Painter::measure_cursor_position`]), so its paints go on as
    /// before.
    ///
    /// A prompt drawn from the cursor has no screen row to compare, so only
    /// the column and that the cursor is at least as far down as it is
    /// below the prompt's first row are checked.
    pub(super) fn check_screen_after_a_pause(&mut self) {
        let Some(painted) = &self.painted_frame else {
            return;
        };
        if painted.flushed.elapsed() < IDLE_BEFORE_SCREEN_CHECK || !self.frame_is_still_on_screen()
        {
            return;
        }
        let left = painted.cursor();
        let anchor = painted.anchor;
        let still_there = |(column, row): (u16, u16), start: PromptStartRow| {
            column == left.col
                && match start {
                    PromptStartRow::Verified(_) => row == anchor.saturating_add(left.row),
                    _ => row >= left.row,
                }
        };
        match self.measure_cursor_position() {
            Ok(Some(found)) if !still_there(found, self.prompt_start_row) => {
                // Whatever the screen shows now, it is not the frame. The
                // prompt starts again where the cursor is, as a new one does.
                self.painted_frame = None;
                self.remark_prompt();
                if self.start_prompt_at_the_cursor().is_err() {
                    self.prompt_start_row.invalidate();
                }
            }
            Ok(Some(_)) => {
                if let Some(painted) = &mut self.painted_frame {
                    painted.flushed = Instant::now();
                }
            }
            // No answer says nothing: the paint goes on as it would have.
            Ok(None) | Err(_) => {}
        }
    }

    #[cfg(test)]
    pub(super) fn age_painted_frame_for_test(&mut self, by: Duration) {
        let painted = self.painted_frame.as_mut().expect("a frame was painted");
        painted.flushed -= by;
    }

    /// Draw the prompt from the cursor after a resize, and say whether it
    /// is: the terminal is not asked where the cursor is.
    ///
    /// A terminal lays its lines out again for the new width and takes the
    /// cursor along. What the next paint needs is how many rows above the
    /// cursor the prompt starts now, and the frame on screen says that, see
    /// [`Painter::rows_above_cursor_now`]. The paint then draws all rows
    /// from where the reflow left the first one, so the prompt moves once,
    /// with the terminal, and not a second time.
    ///
    /// A prompt with a verified row gives it up: the resize may have moved
    /// it. The cursor is asked for instead where something may have moved
    /// it, and where there is no frame to count from.
    pub(super) fn follow_reflow(&mut self) -> bool {
        if !matches!(
            self.prompt_start_row,
            PromptStartRow::Floating(_) | PromptStartRow::Verified(_)
        ) {
            return false;
        }
        let Some(above) = self.rows_above_cursor_now() else {
            return false;
        };
        self.prompt_start_row = PromptStartRow::Floating(above);
        true
    }

    /// How many rows above the cursor's the prompt starts after a resize,
    /// counted from the frame on screen, right prompt included, see
    /// [`rows_above_cursor_after_reflow`]. A terminal that does not reflow,
    /// see [`term_reflows`](crate::utils::environment::term_reflows), keeps
    /// every row, and the cursor on its own.
    ///
    /// `None` without a frame the screen still shows as it was painted.
    /// Counted from the frame as painted, so a second resize before the
    /// next paint is counted from the same rows.
    pub(super) fn rows_above_cursor_now(&mut self) -> Option<u16> {
        let (width, _) = self.terminal_size;
        let writes = self.stdout.writes();
        let painted = self
            .painted_frame
            .as_mut()
            .filter(|painted| painted.writes == writes)?;
        painted.reflowed = true;
        Some(match self.term_reflows {
            true => rows_above_cursor_after_reflow(
                &painted.frame,
                &painted.shown,
                painted.rows,
                painted.cursor(),
                painted.size.0,
                width,
            ),
            false => painted.cursor().row,
        })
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
        (anchored && !painted.reflowed && self.terminal_size == painted.size).then_some(painted)
    }

    /// What the last frame paint drew on the screen cell `(column, row)`,
    /// `None` where it drew nothing, off the screen, and when the last
    /// paint was not a frame paint or is no longer what the screen shows.
    #[cfg(test)]
    pub(super) fn frame_hit(&self, column: u16, row: u16) -> Option<Hit> {
        let painted = self.painted_frame()?;
        painted.frame.hit(painted.position_of(column, row)?)
    }

    /// What a click on the screen cell `(column, row)` means, mapped through
    /// the frame of the last paint: a byte of `buffer` to put the cursor
    /// on, a place in the open menu, or nothing.
    ///
    /// `None` says the screen no longer shows that frame, and the click
    /// means nothing.
    ///
    /// While a menu is open a click is the menu's or nothing: one on the
    /// buffer moves no cursor. The menu is asked before the buffer, see
    /// `click_offset`.
    pub(crate) fn click_in_frame(&self, column: u16, row: u16, buffer: &str) -> Option<FrameClick> {
        let painted = self.painted_frame()?;
        let at = painted.position_of(column, row);
        let hit = at.and_then(|at| painted.frame.hit(at));
        Some(match (painted.frame.menu_area(), at, hit) {
            (Some(area), Some(at), Some(Hit::On(Source::Menu))) => FrameClick::Menu {
                column,
                row: at.row.saturating_sub(area.rows.start),
                columns: painted.size.0,
                rows: area.asked,
            },
            (Some(_), _, _) => FrameClick::Nothing,
            (None, _, hit) => hit
                .and_then(|hit| click_offset(hit, buffer))
                .map_or(FrameClick::Nothing, FrameClick::Buffer),
        })
    }

    /// The region map of the frame the screen shows, `None` when it shows
    /// no frame paint. See [`Frame::region_map`].
    #[cfg(test)]
    pub(crate) fn frame_map_for_test(&self) -> Option<String> {
        self.painted_frame()
            .map(|painted| painted.frame.region_map())
    }

    /// The rows of the menu's area in the frame the screen shows, and the
    /// rows the menu was asked to draw. `None` without a menu in it.
    #[cfg(test)]
    pub(crate) fn frame_menu_for_test(&self) -> Option<(Range<u16>, u16)> {
        let area = self.painted_frame()?.frame.menu_area()?;
        Some((area.rows.clone(), area.asked))
    }

    /// Keep what the exit and suspend paths read after a frame paint, as
    /// `repaint_buffer` keeps it after its own.
    ///
    /// The rows the paint needs are the block's and, of the status line and
    /// the footer, the ones `shown`: what the viewport gave up of those two
    /// is not on screen. Rows of the block that did not fit still count.
    fn record_frame_exit(
        &mut self,
        frame: &Frame,
        shown: &Range<u16>,
        anchor: u16,
        lines: &PromptLines,
        height: u16,
    ) {
        let required = frame.block_rows().max(shown.end);
        self.last_required_lines = required;
        // The last row of the block, which on the paint that ends an entry
        // is the last one of the buffer: that paint draws no hint. A screen
        // row, so none for a prompt drawn from the cursor.
        self.exit_end_row = frame
            .block_rows()
            .saturating_sub(1)
            .checked_sub(shown.start)
            .and_then(|below| anchor.checked_add(below))
            .filter(|_| self.prompt_start_row.rows_below_start().is_none());
        // Only one that is on screen: on a row shown, above the bottom.
        self.exit_right_prompt = frame.right_prompt().and_then(|right| {
            let row = right
                .at
                .row
                .checked_sub(shown.start)
                .filter(|_| shown.contains(&right.at.row))
                .and_then(|below| anchor.checked_add(below))
                .filter(|row| *row < height)?;
            let bounds = RightPromptBounds {
                row,
                start_col: right.at.col,
            };
            Some((right.text, bounds))
        });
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
        PromptParts::new(
            &prompt,
            &lines.prompt_str_left,
            &lines.prompt_indicator,
            &lines.continuation,
            &lines.prompt_str_right,
            use_ansi_coloring,
        )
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
}
