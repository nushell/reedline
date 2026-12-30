use super::{Menu, MenuBuilder, MenuEvent, MenuPlacement, MenuSettings};
use crate::{
    core_editor::Editor,
    menu_functions::{
        available_lines, get_match_indices, resolve_completer_input, scroll_offset,
        style_suggestion, truncate_with_ansi, CommonPrefix, CompletionDisplay, CompletionPhase,
    },
    painting::{line_width, Painter},
    Completer, Suggestion,
};
use nu_ansi_term::ansi::RESET;
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// The direction of the description box
pub enum DescriptionMode {
    /// Description is always shown on the left
    Left,
    /// Description is always shown on the right
    Right,
    /// Description is shown on the right of the completion if there is enough space
    /// otherwise it is shown on the left
    PreferRight,
}

/// Symbols used for the border of the menu
struct BorderSymbols {
    pub top_left: char,
    pub top_right: char,
    pub bottom_left: char,
    pub bottom_right: char,
    pub horizontal: char,
    pub vertical: char,
}

impl Default for BorderSymbols {
    fn default() -> Self {
        Self {
            top_left: '╭',
            top_right: '╮',
            bottom_left: '╰',
            bottom_right: '╯',
            horizontal: '─',
            vertical: '│',
        }
    }
}

/// Default values used as reference for the menu. These values are set during
/// the initial declaration of the menu and are always kept as reference for the
/// changeable [`IdeMenuDetails`] values.
struct DefaultIdeMenuDetails {
    /// Min width of the completion box, including the border
    pub min_completion_width: u16,
    /// Max width of the completion box, including the border
    pub max_completion_width: u16,
    /// Max height of the completion box, including the border
    /// this will be capped by the lines available in the terminal
    pub max_completion_height: u16,
    /// Padding to the left and right of the suggestions
    pub padding: u16,
    /// Whether the menu has a border or not
    pub border: Option<BorderSymbols>,
    /// Horizontal offset from the cursor.
    /// 0 means the top left corner of the menu is below the cursor
    pub cursor_offset: i16,
    /// How the description is shown
    pub description_mode: DescriptionMode,
    /// Min width of the description, including the border
    /// this will be applied, when the description is "squished"
    /// by the completion box
    pub min_description_width: u16,
    /// Max width of the description, including the border
    pub max_description_width: u16,
    /// Max height of the description, including the border
    pub max_description_height: u16,
    /// Offset from the suggestion box to the description box
    pub description_offset: u16,
    /// If true, the cursor pos will be corrected, so the suggestions match up with the typed text
    /// ```text
    /// C:\> str
    ///      str join
    ///      str trim
    ///      str split
    /// ```
    pub correct_cursor_pos: bool,
}

impl Default for DefaultIdeMenuDetails {
    fn default() -> Self {
        Self {
            min_completion_width: 0,
            max_completion_width: 50,
            max_completion_height: u16::MAX, // will be limited by the available lines
            padding: 0,
            border: None,
            cursor_offset: 0,
            description_mode: DescriptionMode::PreferRight,
            min_description_width: 15,
            max_description_width: 50,
            max_description_height: 10,
            description_offset: 1,
            correct_cursor_pos: false,
        }
    }
}

#[derive(Default)]
struct IdeMenuDetails {
    /// Column of the cursor
    pub cursor_col: u16,
    /// Width of the menu, including the padding and border and the description
    pub menu_width: u16,
    /// width of the completion box, including the padding and border
    pub completion_width: u16,
    /// width of the description box, including the padding and border
    pub description_width: u16,
    /// Where the description box should be shown based on the description mode
    /// and the available space
    pub description_is_right: bool,
    /// Distance from the left side of the terminal to the menu
    pub space_left: u16,
    /// Distance from the right side of the terminal to the menu
    pub space_right: u16,
    /// Corrected description offset, based on the available space
    pub description_offset: u16,
    /// Number of suggestions that fit on screen, used as the page size
    pub visible_items: u16,
}

/// Menu to present suggestions like similar to Ide completion menus
pub struct IdeMenu {
    /// Menu settings
    settings: MenuSettings,
    /// Ide menu active status
    active: bool,
    /// Default ide menu details that are set when creating the menu
    /// These values are the reference for the working details
    default_details: DefaultIdeMenuDetails,
    /// Working ide menu details keep changing based on the collected values
    working_details: IdeMenuDetails,
    /// Suggestions currently displayed and their derived display metrics
    completions: CompletionDisplay,
    /// Where the menu stands between activation and a final answer about the
    /// line on screen: visibility, what may be decided from the values, and
    /// whether an empty menu means "still computing" or "no records".
    phase: CompletionPhase,
    /// Selected index
    selected: u16,
    /// Number of values that are skipped when printing,
    /// depending on selected value and terminal height
    skip_values: u16,
    /// Event sent to the menu
    event: Option<MenuEvent>,
    /// String collected after the menu is activated
    input: Option<String>,
    /// Whether the last paint moved the completion box one column to the
    /// right for the plain selection marker. Only the paint is told whether
    /// it is colored, and a click has to land on the box as it was drawn.
    marker_shifted_box: AtomicBool,
}

impl Default for IdeMenu {
    fn default() -> Self {
        Self {
            settings: MenuSettings::default().with_name("ide_completion_menu"),
            active: false,
            default_details: DefaultIdeMenuDetails::default(),
            working_details: IdeMenuDetails::default(),
            completions: CompletionDisplay::default(),
            phase: CompletionPhase::Unasked,
            selected: 0,
            skip_values: 0,
            event: None,
            input: None,
            marker_shifted_box: AtomicBool::new(false),
        }
    }
}

// Menu configuration functions
impl MenuBuilder for IdeMenu {
    fn settings_mut(&mut self) -> &mut MenuSettings {
        &mut self.settings
    }
}

// Menu specific configuration functions
impl IdeMenu {
    /// Menu builder with new value for min completion width
    #[must_use]
    pub fn with_min_completion_width(mut self, width: u16) -> Self {
        self.default_details.min_completion_width = width;
        self
    }

    /// Menu builder with new value for max completion width
    #[must_use]
    pub fn with_max_completion_width(mut self, width: u16) -> Self {
        self.default_details.max_completion_width = width;
        self
    }

    /// Menu builder with new value for max completion height
    #[must_use]
    pub fn with_max_completion_height(mut self, height: u16) -> Self {
        self.default_details.max_completion_height = height;
        self
    }

    /// Menu builder with new value for padding
    #[must_use]
    pub fn with_padding(mut self, padding: u16) -> Self {
        self.default_details.padding = padding;
        self
    }

    /// Menu builder with the default border
    #[must_use]
    pub fn with_default_border(mut self) -> Self {
        self.default_details.border = Some(BorderSymbols::default());
        self
    }

    /// Menu builder with new value for border
    #[must_use]
    pub fn with_border(
        mut self,
        top_right: char,
        top_left: char,
        bottom_right: char,
        bottom_left: char,
        horizontal: char,
        vertical: char,
    ) -> Self {
        self.default_details.border = Some(BorderSymbols {
            top_right,
            top_left,
            bottom_right,
            bottom_left,
            horizontal,
            vertical,
        });
        self
    }

    /// Menu builder with new value for cursor offset
    #[must_use]
    pub fn with_cursor_offset(mut self, cursor_offset: i16) -> Self {
        self.default_details.cursor_offset = cursor_offset;
        self
    }

    /// Menu builder with new description mode
    #[must_use]
    pub fn with_description_mode(mut self, description_mode: DescriptionMode) -> Self {
        self.default_details.description_mode = description_mode;
        self
    }

    /// Menu builder with new min description width
    #[must_use]
    pub fn with_min_description_width(mut self, min_description_width: u16) -> Self {
        self.default_details.min_description_width = min_description_width;
        self
    }

    /// Menu builder with new max description width
    #[must_use]
    pub fn with_max_description_width(mut self, max_description_width: u16) -> Self {
        self.default_details.max_description_width = max_description_width;
        self
    }

    /// Menu builder with new max description height
    #[must_use]
    pub fn with_max_description_height(mut self, max_description_height: u16) -> Self {
        self.default_details.max_description_height = max_description_height;
        self
    }

    /// Menu builder with new description offset
    #[must_use]
    pub fn with_description_offset(mut self, description_offset: u16) -> Self {
        self.default_details.description_offset = description_offset;
        self
    }

    /// Menu builder with new correct cursor pos
    #[must_use]
    pub fn with_correct_cursor_pos(mut self, correct_cursor_pos: bool) -> Self {
        self.default_details.correct_cursor_pos = correct_cursor_pos;
        self
    }
}

/// Marks the selected row where color cannot.
const PLAIN_MARKER: &str = ">";

/// Narrowest width `truncate_with_ansi` can cut to, the width of its ellipsis.
const TRUNCATION_MIN_WIDTH: usize = 3;

/// Where the plain selection marker finds its column.
#[derive(Clone, Copy, PartialEq)]
enum MarkerColumn {
    /// The last of the free columns left of the completion box.
    Gap,
    /// A column made by moving the box one to the right.
    Shift,
    /// A column of the selected value, as nothing else is to spare.
    Value,
}

impl MarkerColumn {
    /// `gap` is the free columns directly left of the completion box and
    /// `space_right` those between the menu and the right edge.
    fn new(gap: u16, space_right: u16) -> Self {
        if gap > 0 {
            Self::Gap
        } else if space_right > 0 {
            Self::Shift
        } else {
            Self::Value
        }
    }
}

/// The longest prefix of `value` at most `width` columns wide, without its
/// ANSI escapes and without an ellipsis.
fn cut_to_width(value: &str, width: usize) -> String {
    let mut cut = String::new();
    for grapheme in strip_ansi_escapes::strip_str(value).graphemes(true) {
        if cut.width() + grapheme.width() > width {
            break;
        }
        cut.push_str(grapheme);
    }
    cut
}

// Menu functionality
impl IdeMenu {
    fn move_next(&mut self) {
        if self.selected < self.last_index() {
            self.selected += 1;
        } else {
            self.selected = 0;
        }
    }

    fn move_previous(&mut self) {
        if self.selected > 0 {
            self.selected -= 1;
        } else {
            self.selected = self.last_index();
        }
    }

    /// Move the selection one page down, stopping at the last suggestion
    fn move_next_page(&mut self) {
        let last = self.last_index();
        self.selected = self
            .selected
            .saturating_add(self.working_details.visible_items.max(1))
            .min(last);
    }

    /// Move the selection one page up, stopping at the first suggestion
    fn move_previous_page(&mut self) {
        self.selected = self
            .selected
            .saturating_sub(self.working_details.visible_items.max(1));
    }

    /// The last index `selected` can hold, short of the last suggestion when
    /// there are more than `u16` counts
    fn last_index(&self) -> u16 {
        let last = self.completions.suggestions().len().saturating_sub(1);
        last.min(u16::MAX.into()) as u16
    }

    fn index(&self) -> usize {
        self.selected as usize
    }

    fn get_value(&self) -> Option<Suggestion> {
        self.completions.suggestions().get(self.index()).cloned()
    }

    /// The description for the box beside the menu: the selected entry's, and
    /// none while the selection is hidden, since no entry is chosen then.
    fn shown_description(&self) -> Option<String> {
        if !self.settings.selection_shown {
            return None;
        }
        self.get_value().and_then(|value| value.description)
    }

    /// Calculates how many rows the Menu will try to use (if available)
    fn get_rows(&self) -> u16 {
        let mut values = self.get_values().len().min(u16::MAX.into()) as u16;

        if values == 0 {
            // While a background completion is still in flight there is nothing to
            // show yet, so reserve no space; otherwise the empty menu is a settled
            // result and reserves 1 line for the no_records_msg.
            return if self.phase.awaiting_results() { 0 } else { 1 };
        }

        if self.default_details.border.is_some() {
            // top and bottom border take 1 line each
            values = values.saturating_add(2);
        }

        let description_height = self
            .shown_description()
            .map(|description| {
                self.description_dims(
                    description,
                    self.working_details.description_width,
                    self.default_details.max_description_height,
                    0,
                )
                .1
            })
            .unwrap_or(0)
            .min(self.default_details.max_description_height);

        values.max(description_height)
    }

    /// Whether a description is drawn, and left of the completion box.
    fn has_description_left(&self) -> bool {
        let details = &self.working_details;
        !details.description_is_right && details.description_width > 0
    }

    /// Where the plain selection marker goes, `None` with color, which
    /// marks the selection itself. Its column is the menu's indentation,
    /// or the gap after a description on the left.
    fn marker_column(&self, use_ansi_coloring: bool) -> Option<MarkerColumn> {
        let details = &self.working_details;
        let description_left = self.has_description_left();
        let gap = if description_left {
            details.description_offset
        } else {
            details.space_left
        };
        (!use_ansi_coloring).then(|| MarkerColumn::new(gap, details.space_right))
    }

    fn no_records_msg(&self, use_ansi_coloring: bool) -> String {
        let msg = "NO RECORDS FOUND";
        if use_ansi_coloring {
            format!(
                "{}{}{}",
                self.settings.color.selected_text_style.prefix(),
                msg,
                RESET
            )
        } else {
            msg.to_string()
        }
    }

    fn create_description(
        &self,
        description: String,
        use_ansi_coloring: bool,
        available_width: u16,
        available_height: u16,
        min_width: u16,
    ) -> Vec<String> {
        if description.is_empty() || available_width == 0 || available_height == 0 {
            return Vec::new();
        }

        let border_width = if self.default_details.border.is_some() {
            2
        } else {
            0
        };

        let content_width = available_width.saturating_sub(border_width);
        let content_height = available_height.saturating_sub(border_width);

        let mut description_lines = split_string(&description, content_width as usize);

        if description_lines.len() > content_height as usize {
            description_lines.truncate(content_height as usize);
            truncate_string_list(&mut description_lines, "...");
        }

        let content_width = description_lines
            .iter()
            .map(|s| s.width())
            .max()
            .unwrap_or_default()
            .max(min_width.saturating_sub(border_width) as usize);

        // let needs_padding = description_lines.len() > 1

        if let Some(border) = &self.default_details.border {
            let horizontal_border = border.horizontal.to_string().repeat(content_width);

            for line in &mut description_lines {
                let padding = " ".repeat(content_width.saturating_sub(line.width()));

                if use_ansi_coloring {
                    *line = format!(
                        "{}{}{}{}{}{}",
                        border.vertical,
                        self.settings.color.description_style.prefix(),
                        line,
                        padding,
                        RESET,
                        border.vertical
                    );
                } else {
                    *line = format!("{}{}{}{}", border.vertical, line, padding, border.vertical);
                }
            }

            description_lines.insert(
                0,
                format!(
                    "{}{}{}",
                    border.top_left, horizontal_border, border.top_right
                ),
            );
            description_lines.push(format!(
                "{}{}{}",
                border.bottom_left, horizontal_border, border.bottom_right
            ));
        } else {
            for line in &mut description_lines {
                let padding = " ".repeat(content_width.saturating_sub(line.width()));

                if use_ansi_coloring {
                    *line = format!(
                        "{}{}{}{}",
                        self.settings.color.description_style.prefix(),
                        line,
                        padding,
                        RESET
                    );
                } else {
                    *line = format!("{line}{padding}");
                }
            }
        }

        description_lines
    }

    /// Returns width and height of the description, including the border
    fn description_dims(
        &self,
        description: String,
        max_width: u16,
        max_height: u16,
        min_width: u16,
    ) -> (u16, u16) {
        // we will calculate the uncapped height, the real height
        // will be capped by the available lines

        let lines = self.create_description(description, false, max_width, max_height, min_width);
        let height = lines.len() as u16;
        let string = lines.first().cloned().unwrap_or_default();
        let width = string.width() as u16;
        (width, height)
    }

    fn create_value_string(
        &self,
        suggestion: &Suggestion,
        index: usize,
        use_ansi_coloring: bool,
        padding: usize,
        marker_in_value: bool,
    ) -> String {
        let is_selected = self.settings.selection_shown && index == self.index();
        let border_width = if self.default_details.border.is_some() {
            2
        } else {
            0
        };

        let vertical_border = self
            .default_details
            .border
            .as_ref()
            .map(|border| border.vertical.to_string())
            .unwrap_or_default();

        let display_value = suggestion.display_value();

        let padding_right = (self.working_details.completion_width as usize)
            .saturating_sub(self.completions.display_widths[index] + border_width + padding);

        let max_string_width =
            (self.working_details.completion_width as usize).saturating_sub(border_width + padding);

        let string = truncate_with_ansi(display_value, max_string_width);

        if use_ansi_coloring {
            // TODO(ysthakur): let the user strip quotes, rather than doing it here
            let is_quote = |c: char| "`'\"".contains(c);
            let shortest_base = &self.completions.shortest_base_string;
            let shortest_base = shortest_base
                .strip_prefix(is_quote)
                .unwrap_or(shortest_base);

            let match_indices =
                get_match_indices(display_value, &suggestion.match_indices, shortest_base);

            let suggestion_style = suggestion.style.unwrap_or(self.settings.color.text_style);

            let styled_string = if is_selected {
                style_suggestion(
                    &string,
                    &match_indices,
                    &self.settings.color.selected_text_style,
                    &self.settings.color.selected_match_style,
                    None,
                )
            } else {
                style_suggestion(
                    &string,
                    &match_indices,
                    &suggestion_style,
                    &self.settings.color.match_style,
                    None,
                )
            };

            format!(
                "{}{}{}{}{}{}{}",
                vertical_border,
                suggestion_style.prefix(),
                " ".repeat(padding),
                styled_string,
                " ".repeat(padding_right),
                RESET,
                vertical_border,
            )
        } else if marker_in_value && is_selected {
            // The marker takes its column from the padding right of the
            // value, or from the value when that already fills the row.
            let value_width = max_string_width.saturating_sub(PLAIN_MARKER.width());
            let string = if value_width >= TRUNCATION_MIN_WIDTH {
                truncate_with_ansi(display_value, value_width)
            } else {
                Cow::Owned(cut_to_width(display_value, value_width))
            };
            let padding_right = (self.working_details.completion_width as usize).saturating_sub(
                line_width(&string) + PLAIN_MARKER.width() + border_width + padding,
            );

            format!(
                "{}{}{}{}{}{}",
                vertical_border,
                " ".repeat(padding),
                PLAIN_MARKER,
                string,
                " ".repeat(padding_right),
                vertical_border,
            )
        } else {
            format!(
                "{}{}{}{}{}",
                vertical_border,
                " ".repeat(padding),
                string,
                " ".repeat(padding_right),
                vertical_border,
            )
        }
    }

    /// Apply a queued menu event, refreshing the values or moving the selection
    fn apply_event(
        &mut self,
        event: MenuEvent,
        editor: &mut Editor,
        completer: &mut dyn Completer,
    ) {
        match event {
            MenuEvent::Activate(updated) | MenuEvent::Edit(updated) => {
                self.reload(updated, editor, completer)
            }
            MenuEvent::Deactivate => {}
            MenuEvent::NextElement | MenuEvent::MoveDown => self.move_next(),
            MenuEvent::PreviousElement | MenuEvent::MoveUp => self.move_previous(),
            MenuEvent::NextPage => self.move_next_page(),
            MenuEvent::PreviousPage => self.move_previous_page(),
            MenuEvent::MoveLeft | MenuEvent::MoveRight => {}
        }
    }

    /// Recompute the completion box geometry from the current suggestions,
    /// selection, cursor, and terminal size. Runs on every repaint.
    pub fn recompute_layout(&mut self, painter: &Painter) {
        const NO_BORDER: u16 = 0;
        const BORDER_THICKNESS: u16 = 2;
        let terminal_width = painter.screen_width();

        let border_width = self
            .default_details
            .border
            .as_ref()
            .map_or(NO_BORDER, |_| BORDER_THICKNESS);

        let available_lines = available_lines(
            painter,
            self.min_rows(),
            self.default_details.max_completion_height,
        );

        let completion_width = self.calculate_completion_width(border_width);
        self.working_details.completion_width = completion_width;

        let (start_pos, end_pos) =
            self.calculate_horizontal_bounds(terminal_width, completion_width, border_width);

        self.apply_description_and_spacing(
            start_pos,
            end_pos,
            completion_width,
            terminal_width,
            available_lines,
        );

        self.working_details.menu_width = completion_width
            .saturating_add(self.working_details.description_offset)
            .saturating_add(self.working_details.description_width);

        let visible_items = available_lines.saturating_sub(border_width);
        self.working_details.visible_items = visible_items;
        self.skip_values = scroll_offset(self.selected, self.skip_values, visible_items);
    }

    /// Width of the longest suggestion, as wide as the layout can count
    fn longest_suggestion(&self) -> u16 {
        self.completions.longest_suggestion.min(u16::MAX.into()) as u16
    }

    fn calculate_completion_width(&self, border_width: u16) -> u16 {
        const PADDING_SIDES: u16 = 2;
        const ELLIPSIS_WIDTH: u16 = 3;

        let desired_width = self
            .longest_suggestion()
            .saturating_add(PADDING_SIDES.saturating_mul(self.default_details.padding))
            .saturating_add(border_width);

        // Big enough to show "..."
        let minimum_required = self
            .default_details
            .min_completion_width
            .max(ELLIPSIS_WIDTH + border_width);

        desired_width
            .min(self.default_details.max_completion_width)
            .max(minimum_required)
    }

    fn calculate_horizontal_bounds(
        &self,
        terminal_width: u16,
        completion_width: u16,
        border_width: u16,
    ) -> (u16, u16) {
        const HALF_DIVISOR: u16 = 2;

        let base = self
            .working_details
            .cursor_col
            .saturating_sub(border_width / HALF_DIVISOR);

        // Columns at which completion box begins
        let mut start_pos = base.saturating_add_signed(self.default_details.cursor_offset);

        if self.default_details.correct_cursor_pos {
            let base_string_width = self.completions.shortest_base_string.width();
            start_pos = start_pos.saturating_sub(base_string_width as u16);
        }

        // Not enough space on the right, must push completion box left
        let start_pos = start_pos.min(terminal_width.saturating_sub(completion_width));
        // The end of the completion box
        let end_pos = start_pos + completion_width;

        (start_pos, end_pos)
    }

    fn apply_description_and_spacing(
        &mut self,
        start_pos: u16,
        end_pos: u16,
        completion_width: u16,
        terminal_width: u16,
        available_lines: u16,
    ) {
        const EMPTY_DIMENSION: u16 = 0;

        let active_description = self.shown_description().filter(|desc| !desc.is_empty());

        if let Some(description) = active_description {
            // Horizontal space on the left and right (not including description)
            let requested_offset = self.default_details.description_offset;
            let usable_left = start_pos.saturating_sub(requested_offset);
            let usable_right =
                terminal_width.saturating_sub(end_pos.saturating_add(requested_offset));

            let place_on_right = match self.default_details.description_mode {
                DescriptionMode::Left => false,
                DescriptionMode::Right => true,
                DescriptionMode::PreferRight => {
                    usable_right >= self.default_details.min_description_width
                }
            };

            let available_space = if place_on_right {
                usable_right
            } else {
                usable_left
            };
            let constrained_space = available_space.min(self.default_details.max_description_width);

            let description_width = self
                .description_dims(
                    description,
                    constrained_space,
                    available_lines,
                    self.default_details.min_description_width,
                )
                .0;

            let max_allowed_offset =
                terminal_width.saturating_sub(completion_width.saturating_add(description_width));
            let final_offset = requested_offset.min(max_allowed_offset);
            let total_footprint = description_width.saturating_add(final_offset);

            self.working_details.description_width = description_width;
            self.working_details.description_offset = final_offset;
            self.working_details.description_is_right = place_on_right;

            let footprint = total_footprint as usize;
            let (left_offset, right_offset) = (
                (!place_on_right as usize) * footprint,
                (place_on_right as usize) * footprint,
            );

            self.working_details.space_left = start_pos.saturating_sub(left_offset as u16);
            self.working_details.space_right =
                terminal_width.saturating_sub(end_pos.saturating_add(right_offset as u16));
        } else {
            self.working_details.description_width = EMPTY_DIMENSION;
            self.working_details.description_offset = EMPTY_DIMENSION;
            self.working_details.description_is_right = false;

            self.working_details.space_left = start_pos;
            self.working_details.space_right = terminal_width.saturating_sub(end_pos);
        }
    }
}

impl Menu for IdeMenu {
    /// Menu settings
    fn settings(&self) -> &MenuSettings {
        &self.settings
    }

    fn set_selection_shown(&mut self, shown: bool) {
        self.settings.selection_shown = shown;
    }

    /// Active status
    fn is_active(&self) -> bool {
        self.active
    }

    /// The ide menu can to quick complete if there is only one element
    fn can_quick_complete(&self) -> bool {
        true
    }

    fn can_partially_complete(
        &mut self,
        values_updated: bool,
        editor: &mut Editor,
        completer: &mut dyn Completer,
    ) -> bool {
        if self.completions.retains_prefix_for(editor) {
            return false;
        }
        // If the values were already updated (e.g. quick completions are true)
        // there is no need to update the values from the menu
        if !values_updated {
            self.update_values(editor, completer);
        }

        match self
            .completions
            .apply_common_prefix(editor, !self.phase.provisional())
        {
            CommonPrefix::Unchanged => return false,
            CommonPrefix::Inserted => self.update_values(editor, completer),
            CommonPrefix::Retained => {
                if let Some(MenuEvent::Activate(updated)) = &mut self.event {
                    *updated = true;
                }
            }
        }
        true
    }

    fn set_active(&mut self, active: bool) {
        self.active = active;
    }

    fn clear_input(&mut self) {
        self.input = None;
    }

    fn on_activate(&mut self) {
        // Clear stale completions from previous activation
        self.completions = CompletionDisplay::default();
        self.phase.on_activate();
    }

    /// Queue menu event
    fn menu_event(&mut self, event: MenuEvent) {
        self.handle_menu_event(&event);
        self.event = Some(event);
    }

    /// Update menu values
    fn reset_position(&mut self) {
        self.selected = 0;
    }

    fn update_values(&mut self, editor: &mut Editor, completer: &mut dyn Completer) {
        let (input, pos) = resolve_completer_input(editor, &mut self.input, &self.settings);
        let (result, base_ranges) = completer.complete_with_base_ranges(&input, pos);
        self.phase.note(&result);
        if let Some(completions) = CompletionDisplay::from_result(result, &base_ranges, editor) {
            self.completions = completions;
            self.reset_position();
        }
    }

    /// The working details for the menu changes based on the size of the lines
    /// collected from the completer
    fn update_working_details(
        &mut self,
        editor: &mut Editor,
        completer: &mut dyn Completer,
        painter: &Painter,
    ) {
        if let Some(event) = self.event.take() {
            self.apply_event(event, editor, completer);
        }

        self.recompute_layout(painter);
    }

    /// Apply via `CompletionDisplay::accept` (guards against stale spans)
    fn replace_in_buffer(&self, editor: &mut Editor) {
        self.completions
            .accept(self.index(), editor, self.settings.output_mode);
    }

    /// Minimum rows that should be displayed by the menu
    fn min_rows(&self) -> u16 {
        self.get_rows()
    }

    fn get_values(&self) -> &[Suggestion] {
        self.completions.suggestions()
    }

    fn selection_at(
        &self,
        column: u16,
        menu_row: u16,
        _terminal_columns: u16,
        available_lines: u16,
    ) -> Option<usize> {
        if self.get_values().is_empty() {
            return None;
        }

        let border = self.default_details.border.is_some() as u16;
        let menu_row = menu_row.checked_sub(border)?;

        // A description on the left is drawn between the spacing and the box.
        let details = &self.working_details;
        let description_left = if details.description_is_right {
            0
        } else {
            details
                .description_width
                .saturating_add(details.description_offset)
        };
        let shift = self.marker_shifted_box.load(Ordering::Relaxed) as u16;
        let menu_left = details
            .space_left
            .saturating_add(description_left)
            .saturating_add(shift);
        let menu_right = menu_left.saturating_add(details.completion_width);
        if column < menu_left.saturating_add(border) || column.saturating_add(border) >= menu_right
        {
            return None;
        }

        let visible_rows = available_lines
            .min(self.default_details.max_completion_height)
            .saturating_sub(border * 2);
        if menu_row >= visible_rows {
            return None;
        }

        let index = usize::from(self.skip_values) + usize::from(menu_row);
        if index >= self.get_values().len() {
            return None;
        }

        Some(index)
    }

    fn set_selection(&mut self, index: usize) {
        if index >= self.get_values().len() {
            return;
        }

        self.selected = index as u16;
    }

    fn results_are_provisional(&self) -> bool {
        self.phase.provisional()
    }

    fn is_awaiting_first_answer(&self) -> bool {
        self.phase.awaiting_first_answer()
    }

    fn menu_required_lines(&self, _terminal_columns: u16) -> u16 {
        self.get_rows()
            .min(self.default_details.max_completion_height)
    }

    fn menu_string(&self, available_lines: u16, use_ansi_coloring: bool) -> String {
        if self.get_values().is_empty() {
            if self.phase.awaiting_results() {
                // A background completion is still running; draw nothing rather
                // than flashing "NO RECORDS FOUND" before the results land.
                String::new()
            } else {
                self.no_records_msg(use_ansi_coloring)
            }
        } else {
            // Without color a `>` marks the selection, in the column left of
            // the completion box. That is the menu's indentation, or the gap
            // after a description on the left.
            let description_left = self.has_description_left();
            let marker_column = self.marker_column(use_ansi_coloring);
            let shift = usize::from(marker_column == Some(MarkerColumn::Shift));
            self.marker_shifted_box.store(shift == 1, Ordering::Relaxed);

            let border_width = if self.default_details.border.is_some() {
                2
            } else {
                0
            };

            let available_lines = available_lines.min(self.default_details.max_completion_height);
            let skip_values = self.skip_values as usize;

            let available_values = available_lines.saturating_sub(border_width) as usize;

            let max_padding = self
                .working_details
                .completion_width
                .saturating_sub(self.longest_suggestion().saturating_add(border_width))
                / 2;

            let corrected_padding = self.default_details.padding.min(max_padding) as usize;

            let mut strings = self
                .get_values()
                .iter()
                .skip(skip_values)
                .take(available_values)
                .enumerate()
                .map(|(index, suggestion)| {
                    // Correcting the enumerate index based on the number of skipped values

                    let index = index + skip_values;
                    self.create_value_string(
                        suggestion,
                        index,
                        use_ansi_coloring,
                        corrected_padding,
                        marker_column == Some(MarkerColumn::Value),
                    )
                })
                .collect::<Vec<String>>();

            // Add top and bottom border
            if let Some(border) = &self.default_details.border {
                let inner_width = self.working_details.completion_width.saturating_sub(2) as usize;

                strings.insert(
                    0,
                    format!(
                        "{}{}{}",
                        border.top_left,
                        border.horizontal.to_string().repeat(inner_width),
                        border.top_right,
                    ),
                );

                strings.push(format!(
                    "{}{}{}",
                    border.bottom_left,
                    border.horizontal.to_string().repeat(inner_width),
                    border.bottom_right,
                ));
            }

            let description_height =
                available_lines.min(self.default_details.max_description_height);
            let description_lines = self
                .shown_description()
                .map(|description| {
                    self.create_description(
                        description,
                        use_ansi_coloring,
                        self.working_details.description_width,
                        description_height,
                        self.working_details.description_width, // the width has already been calculated
                    )
                })
                .unwrap_or_default();

            let distance_left = &" ".repeat(self.working_details.space_left as usize);

            // The `columns` free ones left of the completion box on `row`,
            // with the marker in the last of them, or in one more.
            let selected_row = self
                .index()
                .checked_sub(skip_values)
                .map(|row| row + border_width as usize / 2);
            let left_of_box = |row: usize, columns: u16| {
                let columns = columns as usize;
                let marker = if selected_row == Some(row) {
                    PLAIN_MARKER
                } else {
                    " "
                };
                match marker_column {
                    Some(MarkerColumn::Gap) => " ".repeat(columns.saturating_sub(1)) + marker,
                    Some(MarkerColumn::Shift) => " ".repeat(columns) + marker,
                    Some(MarkerColumn::Value) | None => " ".repeat(columns),
                }
            };

            let rows = strings.len().max(description_lines.len());

            // Horizontally join the description lines with the suggestion lines
            if self.working_details.description_is_right {
                for i in 0..rows {
                    match (strings.get(i), description_lines.get(i)) {
                        (Some(_), Some(desc)) => {
                            strings[i] = format!(
                                "{}{}{}{}",
                                left_of_box(i, self.working_details.space_left),
                                strings[i],
                                " ".repeat(self.working_details.description_offset as usize),
                                desc,
                            )
                        }
                        (Some(sug), None) => {
                            strings[i] =
                                format!("{}{sug}", left_of_box(i, self.working_details.space_left));
                        }
                        (None, Some(desc)) => strings.push(format!(
                            "{}{}",
                            " ".repeat(
                                usize::from(self.working_details.completion_width)
                                    + usize::from(self.working_details.description_offset)
                                    + shift
                            ) + distance_left,
                            desc,
                        )),
                        (None, None) => {}
                    }
                }
            } else if description_left {
                for i in 0..rows {
                    match (strings.get(i), description_lines.get(i)) {
                        (Some(sug), Some(desc)) => {
                            strings[i] = format!(
                                "{}{}{}{}",
                                distance_left,
                                desc,
                                left_of_box(i, self.working_details.description_offset),
                                sug,
                            )
                        }
                        (Some(sug), None) => {
                            strings[i] = format!(
                                "{}{}{}",
                                " ".repeat(self.working_details.description_width as usize)
                                    + distance_left,
                                left_of_box(i, self.working_details.description_offset),
                                sug,
                            );
                        }
                        (None, Some(desc)) => strings.push(format!("{distance_left}{desc}",)),
                        (None, None) => {}
                    }
                }
            } else {
                for (i, sug) in strings.iter_mut().enumerate() {
                    *sug = format!("{}{sug}", left_of_box(i, self.working_details.space_left));
                }
            }
            strings.join("\n")
        }
    }

    fn set_cursor_pos(&mut self, pos: (u16, u16)) {
        self.working_details.cursor_col = pos.0;
    }

    /// The completion box with its description, and the column of the
    /// plain marker where that is outside both. The message of a menu
    /// without values is no box and takes rows of its own.
    fn placement(&self, use_ansi_coloring: bool) -> MenuPlacement {
        if self.get_values().is_empty() {
            return MenuPlacement::Block;
        }
        let details = &self.working_details;
        let description_left = self.has_description_left();
        // Columns the marker adds left of the rectangle, and in all. In
        // the gap after a description on the left it is inside already.
        let (left, added) = match self.marker_column(use_ansi_coloring) {
            Some(MarkerColumn::Gap) if !description_left => (1, 1),
            Some(MarkerColumn::Shift) => (0, 1),
            Some(MarkerColumn::Gap | MarkerColumn::Value) | None => (0, 0),
        };
        MenuPlacement::Anchored {
            column: details.space_left.saturating_sub(left),
            width: details.menu_width.saturating_add(added),
        }
    }
}

/// Split the input into strings that are at most `max_length` (in columns, not in chars) long
/// The split is done at whitespace if possible
fn split_string(input_str: &str, max_length: usize) -> Vec<String> {
    let whitespace_split = input_str.split_whitespace();
    let mut words = Vec::new();

    for word in whitespace_split {
        let word_len_cols = word.width();

        if word_len_cols > max_length {
            let mut width = 0;
            let mut substring = String::new();
            for grapheme in word.graphemes(true) {
                let grapheme_width = grapheme.width();
                // Some unicode characters can have a width of multiple rows
                if grapheme_width > max_length {
                    continue;
                }
                if width + grapheme_width > max_length {
                    words.push(substring);
                    substring = String::from(grapheme);
                    width = grapheme_width;
                } else {
                    substring.push_str(grapheme);
                    width += grapheme_width;
                }
            }
            if !substring.is_empty() {
                words.push(substring);
            }
        } else {
            words.push(word.to_string());
        }
    }

    let mut result = Vec::new();
    let mut string = String::new();

    for word in words {
        if string.width() + word.width() > max_length {
            result.push(string.trim_end().to_string());
            string = word;
            string.push(' ');
        } else {
            string.push_str(&word);
            string.push(' ');
        }
    }

    if !string.trim_end().is_empty() {
        result.push(string.trim_end().to_string());
    }

    result
}

/// Truncate a list of strings using the provided truncation characters
fn truncate_string_list(list: &mut [String], truncation_chars: &str) {
    let truncation_chars: Vec<char> = truncation_chars.chars().rev().collect();
    let truncation_len = truncation_chars.len();
    let mut to_replace = truncation_len;

    'outer: for line in list.iter_mut().rev() {
        let chars = UnicodeSegmentation::graphemes(line.as_str(), true).collect::<Vec<&str>>();
        let mut new_line = String::new();
        for grapheme in chars.into_iter().rev() {
            if to_replace > 0 {
                new_line.insert(0, truncation_chars[truncation_len - to_replace]);
                to_replace -= 1;
            } else {
                new_line.insert_str(0, grapheme);
            }
        }
        *line = new_line;
        if to_replace == 0 {
            break 'outer;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::painting::W;
    use crate::{Span, UndoBehavior};

    use super::*;
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    #[rstest]
    #[case(
        "",
        10,
        vec![]
    )]
    #[case(
        "description",
        15,
        vec![
            "description".into(),
        ]
    )]
    #[case(
        "this is a description",
        10,
        vec![
            "this is a".into(),
            "descriptio".into(),
            "n".into(),
        ]
    )]
    #[case(
        "this is another description",
        2,
        vec![
            "th".into(),
            "is".into(),
            "is".into(),
            "an".into(),
            "ot".into(),
            "he".into(),
            "r".into(),
            "de".into(),
            "sc".into(),
            "ri".into(),
            "pt".into(),
            "io".into(),
            "n".into(),
        ]
    )]
    #[case(
        "this is a description",
        10,
        vec![
            "this is a".into(),
            "descriptio".into(),
            "n".into(),
        ]
    )]
    #[case(
        "this is a description",
        10,
        vec![
            "this is a".into(),
            "descriptio".into(),
            "n".into(),
        ]
    )]
    #[case(
        "this is a description",
        12,
        vec![
            "this is a".into(),
            "description".into(),
        ]
    )]
    #[case(
        "test",
        1,
        vec![
            "t".into(),
            "e".into(),
            "s".into(),
            "t".into(),
        ]
    )]
    #[case(
        "😊a😊 😊bc de😊fg",
        2,
        vec![
            "😊".into(),
            "a".into(),
            "😊".into(),
            "😊".into(),
            "bc".into(),
            "de".into(),
            "😊".into(),
            "fg".into(),
        ]
    )]
    #[case(
        "😊",
        1,
        vec![],
    )]
    #[case(
        "t😊e😊s😊t",
        1,
        vec![
            "t".into(),
            "e".into(),
            "s".into(),
            "t".into(),
        ]
    )]

    fn test_split_string(
        #[case] input: &str,
        #[case] max_width: usize,
        #[case] expected: Vec<String>,
    ) {
        let result = split_string(input, max_width);

        assert_eq!(result, expected)
    }

    #[rstest]
    #[case(
        &mut vec![
            "this is a description".into(),
            "that will be truncate".into(),
            "d".into(),
        ],
        "...",
        vec![
            "this is a description".into(),
            "that will be trunca..".into(),
            ".".into(),
        ]
    )]
    #[case(
        &mut vec![
            "this is a description".into(),
            "that will be truncate".into(),
            "d".into(),
        ],
        "....",
        vec![
            "this is a description".into(),
            "that will be trunc...".into(),
            ".".into(),
        ]
    )]
    #[case(
        &mut vec![
            "😊a😊 😊bc de😊fg".into(),
            "😊a😊 😊bc de😊fg".into(),
            "😊a😊 😊bc de😊fg".into(),
        ],
        "...",
        vec![
            "😊a😊 😊bc de😊fg".into(),
            "😊a😊 😊bc de😊fg".into(),
            "😊a😊 😊bc de...".into(),
        ]
    )]
    #[case(
        &mut vec![
            "t".into(),
            "e".into(),
            "s".into(),
            "t".into(),
        ],
        "..",
        vec![
            "t".into(),
            "e".into(),
            ".".into(),
            ".".into(),
        ]
    )]
    #[case(
        &mut vec![
            "😊".into(),
            "😊".into(),
            "s".into(),
            "t".into(),
        ],
        "..😊",
        vec![
            "😊".into(),
            ".".into(),
            ".".into(),
            "😊".into(),
        ]
    )]
    #[case(
        &mut vec![
            "".into(),
        ],
        "test",
        vec![
            "".into()
        ],
    )]
    #[case(
        &mut vec![
            "t".into(),
            "e".into(),
            "s".into(),
            "t".into()
        ],
        "",
        vec![
            "t".into(),
            "e".into(),
            "s".into(),
            "t".into()
        ],
    )]

    fn test_truncate_list_string(
        #[case] input: &mut Vec<String>,
        #[case] truncation_chars: &str,
        #[case] expected: Vec<String>,
    ) {
        truncate_string_list(input, truncation_chars);

        assert_eq!(*input, expected)
    }

    macro_rules! partial_completion_tests {
        (name: $test_group_name:ident, completions: $completions:expr, test_cases: $($name:ident: $value:expr,)*) => {
            mod $test_group_name {
                use crate::{menu::Menu, ColumnarMenu, core_editor::Editor, enums::UndoBehavior};
                use super::FakeCompleter;

                $(
                    #[test]
                    fn $name() {
                        let (input, expected) = $value;
                        let mut menu = ColumnarMenu::default();
                        let mut editor = Editor::default();
                        editor.set_buffer(input.to_string(), UndoBehavior::CreateUndoPoint);
                        let mut completer = FakeCompleter::new(&$completions);

                        menu.can_partially_complete(false, &mut editor, &mut completer);

                        assert_eq!(editor.get_buffer(), expected);
                    }
                )*
            }
        }
    }

    partial_completion_tests! {
        name: partial_completion_prefix_matches,
        completions: ["build.rs", "build-all.sh"],

        test_cases:
            empty_completes_prefix: ("", "build"),
            partial_completes_shared_prefix: ("bui", "build"),
            full_prefix_completes_nothing: ("build", "build"),
    }

    partial_completion_tests! {
        name: partial_completion_fuzzy_matches,
        completions: ["build.rs", "build-all.sh", "prepare-build.sh"],

        test_cases:
            no_shared_prefix_completes_nothing: ("", ""),
            shared_prefix_completes_nothing: ("bui", "bui"),
    }

    partial_completion_tests! {
        name: partial_completion_fuzzy_same_prefix_matches,
        completions: ["build.rs", "build-all.sh", "build-all-tests.sh"],

        test_cases:
            // assure "all" does not get replaced with shared prefix "build"
            completes_no_shared_prefix: ("all", "all"),
    }

    struct FakeCompleter {
        completions: Vec<String>,
    }

    impl FakeCompleter {
        fn new(completions: &[&str]) -> Self {
            Self {
                completions: completions.iter().map(|c| c.to_string()).collect(),
            }
        }
    }

    impl Completer for FakeCompleter {
        fn complete(&mut self, _line: &str, pos: usize) -> crate::CompletionResult {
            crate::CompletionResult::fresh(
                self.completions
                    .iter()
                    .map(|c| fake_suggestion(c, pos))
                    .collect::<Vec<_>>(),
            )
        }
    }

    fn fake_suggestion(name: &str, pos: usize) -> Suggestion {
        Suggestion {
            value: name.to_string(),
            description: None,
            style: None,
            extra: None,
            span: Span { start: 0, end: pos },
            append_whitespace: false,
            ..Default::default()
        }
    }

    #[test]
    fn page_moves_stop_at_first_and_last_suggestion() {
        let vs: Vec<String> = (0..10).map(|v| v.to_string()).collect();
        let vs: Vec<_> = vs.iter().map(|v| v.as_ref()).collect();
        let mut completer = FakeCompleter::new(&vs);
        let mut menu = IdeMenu::default().with_name("testmenu");
        menu.working_details.visible_items = 4;
        let mut editor = Editor::default();
        menu.update_values(&mut editor, &mut completer);

        let mut selected = vec![];
        for _ in 0..4 {
            menu.move_next_page();
            selected.push(menu.index());
        }
        assert_eq!(selected, [4, 8, 9, 9]);

        selected.clear();
        for _ in 0..4 {
            menu.move_previous_page();
            selected.push(menu.index());
        }
        assert_eq!(selected, [5, 1, 0, 0]);
    }

    #[test]
    fn test_menu_replace_backtick() {
        // https://github.com/nushell/nushell/issues/7885
        let mut completer = FakeCompleter::new(&["file1.txt", "file2.txt"]);
        let mut menu = IdeMenu::default().with_name("testmenu");
        let mut editor = Editor::default();

        // backtick at the end of the line
        editor.set_buffer("file1.txt`".to_string(), UndoBehavior::CreateUndoPoint);

        menu.update_values(&mut editor, &mut completer);

        menu.replace_in_buffer(&mut editor);

        // After replacing the editor, make sure insertion_point is at the right spot
        assert!(
            editor.is_cursor_at_buffer_end(),
            "cursor should be at the end after completion"
        );
    }

    #[test]
    fn test_regression_panic_on_long_item() {
        let commands = vec![
            "hello world 2".into(),
            "hello another very large option for hello word that will force one column".into(),
            "this is the reedline crate".into(),
            "abaaabas".into(),
            "abaaacas".into(),
        ];

        let mut completer = Box::new(crate::DefaultCompleter::new_with_wordlen(commands, 2));

        let mut menu = IdeMenu::default().with_name("testmenu");
        menu.working_details = IdeMenuDetails {
            cursor_col: 50,
            menu_width: 50,
            completion_width: 50,
            description_width: 50,
            description_is_right: true,
            space_left: 50,
            space_right: 50,
            description_offset: 50,
            ..Default::default()
        };
        let mut editor = Editor::default();
        // backtick at the end of the line
        editor.set_buffer(
            "hello another very large option for hello word that will force one colu".to_string(),
            UndoBehavior::CreateUndoPoint,
        );

        menu.update_values(&mut editor, &mut *completer);

        menu.menu_string(500, true);
    }

    #[test]
    fn test_menu_create_value_string() {
        // https://github.com/nushell/nushell/issues/13951
        let mut completer = FakeCompleter::new(&["おはよう", "`おはよう(`"]);
        let mut menu = IdeMenu::default().with_name("testmenu");
        menu.working_details = IdeMenuDetails {
            cursor_col: 50,
            menu_width: 50,
            completion_width: 50,
            description_width: 50,
            description_is_right: true,
            space_left: 50,
            space_right: 50,
            description_offset: 50,
            ..Default::default()
        };
        let mut editor = Editor::default();

        editor.set_buffer("おは".to_string(), UndoBehavior::CreateUndoPoint);
        menu.update_values(&mut editor, &mut completer);
        assert!(menu.menu_string(2, true).contains("おは"));
    }

    #[test]
    fn test_menu_create_value_string_starting_with_multibyte_char() {
        // https://github.com/nushell/nushell/issues/15938
        let mut completer = FakeCompleter::new(&["验abc/"]);
        let mut menu = IdeMenu::default().with_name("testmenu");
        menu.working_details.completion_width = 50;
        let mut editor = Editor::default();

        editor.set_buffer("ac".to_string(), UndoBehavior::CreateUndoPoint);
        menu.update_values(&mut editor, &mut completer);
        assert!(menu.menu_string(10, true).contains("验"));
    }

    #[test]
    fn test_menu_create_value_string_long_unicode_string() {
        // Test for possible panic if a long filename gets truncated
        let mut completer = FakeCompleter::new(&[&("验".repeat(205) + "abc/")]);
        let mut menu = IdeMenu::default().with_name("testmenu");
        menu.working_details.completion_width = 50;
        let mut editor = Editor::default();

        editor.set_buffer("a".to_string(), UndoBehavior::CreateUndoPoint);
        menu.update_values(&mut editor, &mut completer);
        assert!(menu.menu_string(10, true).contains("验"));
    }

    /// A completer whose result is always `Pending` (a background compute that
    /// has produced nothing to show yet).
    struct PendingCompleter;

    impl Completer for PendingCompleter {
        fn complete(&mut self, _line: &str, _pos: usize) -> crate::CompletionResult {
            crate::CompletionResult::Pending
        }
    }

    #[test]
    fn pending_update_does_not_move_the_menu() {
        // once the menu is
        // anchored under the cursor, a background completion reporting `Pending`
        // (no results yet) must keep the current suggestions and position
        // Rather than hopping and jumping around
        let mut painter = Painter::new(W::sink());
        painter.handle_resize(100, 40);
        let mut editor = Editor::default();

        // Full-width cap, like nushell's `max_completion_width: (term size).columns`.
        let mut menu = IdeMenu::default()
            .with_name("testmenu")
            .with_max_completion_width(100);

        // Menu opens with real results, anchored under the cursor.
        let mut fresh = FakeCompleter::new(&["hello", "help"]);
        menu.menu_event(MenuEvent::Activate(false));
        menu.set_cursor_pos((20, 3));
        menu.update_working_details(&mut editor, &mut fresh, &painter);
        let anchored = menu.working_details.space_left;
        let shown = menu.get_values().len();
        assert_eq!(anchored, 20, "menu should open under the cursor");
        assert_eq!(shown, 2, "menu should show the fresh results");

        // A background recompute reports `Pending` — no menu event.
        let mut pending = PendingCompleter;
        menu.update_values(&mut editor, &mut pending);
        assert!(menu.event.is_none(), "no menu event should be queued");
        menu.set_cursor_pos((20, 3));
        menu.update_working_details(&mut editor, &mut pending, &painter);

        assert_eq!(
            menu.get_values().len(),
            shown,
            "pending results must not clear the suggestions already on screen"
        );
        assert_eq!(
            menu.working_details.space_left, anchored,
            "menu jumped horizontally when a pending update arrived"
        );
    }

    fn setup_menu(
        menu: &mut IdeMenu,
        editor: &mut Editor,
        completer: &mut dyn Completer,
        terminal_size: (u16, u16),
    ) {
        let mut painter = Painter::new(W::sink());
        painter.handle_resize(terminal_size.0, terminal_size.1);

        menu.menu_event(MenuEvent::Activate(false));
        menu.update_working_details(editor, completer, &painter);
    }

    #[test]
    fn menu_mouse_click_selection_border() {
        let mut menu = IdeMenu::default()
            .with_default_border()
            .with_name("testmenu");
        let mut editor = Editor::default();
        let mut completer = FakeCompleter::new(&["a", "b"]);

        setup_menu(&mut menu, &mut editor, &mut completer, (100, 100));

        menu.working_details.space_left = 10;
        let border = menu.default_details.border.is_some() as u16;
        let space_left = menu.working_details.space_left;
        let completion_width = menu.working_details.completion_width;

        let (a, b, c, d, e) = (
            0,
            space_left + border - 1,
            space_left + border,
            space_left + completion_width - border - 1,
            space_left + completion_width - border,
        );

        assert_eq!(menu.selection_at(a, 0, 100, 100), None);
        assert_eq!(menu.selection_at(b, 0, 100, 100), None);
        assert_eq!(menu.selection_at(c, 0, 100, 100), None);
        assert_eq!(menu.selection_at(d, 0, 100, 100), None);
        assert_eq!(menu.selection_at(e, 0, 100, 100), None);

        assert_eq!(menu.selection_at(a, 1, 100, 100), None);
        assert_eq!(menu.selection_at(b, 1, 100, 100), None);
        assert_eq!(menu.selection_at(c, 1, 100, 100), Some(0));
        assert_eq!(menu.selection_at(d, 1, 100, 100), Some(0));
        assert_eq!(menu.selection_at(e, 1, 100, 100), None);

        assert_eq!(menu.selection_at(a, 2, 100, 100), None);
        assert_eq!(menu.selection_at(b, 2, 100, 100), None);
        assert_eq!(menu.selection_at(c, 2, 100, 100), Some(1));
        assert_eq!(menu.selection_at(d, 2, 100, 100), Some(1));
        assert_eq!(menu.selection_at(e, 2, 100, 100), None);

        assert_eq!(menu.selection_at(a, 3, 100, 100), None);
        assert_eq!(menu.selection_at(b, 3, 100, 100), None);
        assert_eq!(menu.selection_at(c, 3, 100, 100), None);
        assert_eq!(menu.selection_at(d, 3, 100, 100), None);
        assert_eq!(menu.selection_at(e, 3, 100, 100), None);
    }

    #[test]
    fn menu_mouse_click_selection_noborder() {
        let mut menu = IdeMenu::default().with_name("testmenu");
        let mut editor = Editor::default();
        let mut completer = FakeCompleter::new(&["a", "b"]);

        setup_menu(&mut menu, &mut editor, &mut completer, (100, 100));

        menu.working_details.space_left = 10;
        let border = menu.default_details.border.is_some() as u16;
        let space_left = menu.working_details.space_left;
        let completion_width = menu.working_details.completion_width;

        let (a, b, c, d, e) = (
            0,
            space_left + border - 1,
            space_left + border,
            space_left + completion_width - border - 1,
            space_left + completion_width - border,
        );

        assert_eq!(menu.selection_at(a, 0, 100, 100), None);
        assert_eq!(menu.selection_at(b, 0, 100, 100), None);
        assert_eq!(menu.selection_at(c, 0, 100, 100), Some(0));
        assert_eq!(menu.selection_at(d, 0, 100, 100), Some(0));
        assert_eq!(menu.selection_at(e, 0, 100, 100), None);

        assert_eq!(menu.selection_at(a, 1, 100, 100), None);
        assert_eq!(menu.selection_at(b, 1, 100, 100), None);
        assert_eq!(menu.selection_at(c, 1, 100, 100), Some(1));
        assert_eq!(menu.selection_at(d, 1, 100, 100), Some(1));
        assert_eq!(menu.selection_at(e, 1, 100, 100), None);

        assert_eq!(menu.selection_at(a, 2, 100, 100), None);
        assert_eq!(menu.selection_at(b, 2, 100, 100), None);
        assert_eq!(menu.selection_at(c, 2, 100, 100), None);
        assert_eq!(menu.selection_at(d, 2, 100, 100), None);
        assert_eq!(menu.selection_at(e, 2, 100, 100), None);
    }

    #[test]
    fn menu_mouse_click_selection_skip_border() {
        let mut menu = IdeMenu::default()
            .with_default_border()
            .with_name("testmenu");
        let mut editor = Editor::default();
        let mut completer = FakeCompleter::new(&["a", "b"]);

        setup_menu(&mut menu, &mut editor, &mut completer, (100, 100));

        menu.skip_values = 1;
        menu.working_details.space_left = 10;
        let border = menu.default_details.border.is_some() as u16;
        let space_left = menu.working_details.space_left;
        let completion_width = menu.working_details.completion_width;

        let (a, b, c, d, e) = (
            0,
            space_left + border - 1,
            space_left + border,
            space_left + completion_width - border - 1,
            space_left + completion_width - border,
        );

        assert_eq!(menu.selection_at(a, 0, 100, 100), None);
        assert_eq!(menu.selection_at(b, 0, 100, 100), None);
        assert_eq!(menu.selection_at(c, 0, 100, 100), None);
        assert_eq!(menu.selection_at(d, 0, 100, 100), None);
        assert_eq!(menu.selection_at(e, 0, 100, 100), None);

        assert_eq!(menu.selection_at(a, 1, 100, 100), None);
        assert_eq!(menu.selection_at(b, 1, 100, 100), None);
        assert_eq!(menu.selection_at(c, 1, 100, 100), Some(1));
        assert_eq!(menu.selection_at(d, 1, 100, 100), Some(1));
        assert_eq!(menu.selection_at(e, 1, 100, 100), None);

        assert_eq!(menu.selection_at(a, 2, 100, 100), None);
        assert_eq!(menu.selection_at(b, 2, 100, 100), None);
        assert_eq!(menu.selection_at(c, 2, 100, 100), None);
        assert_eq!(menu.selection_at(d, 2, 100, 100), None);
        assert_eq!(menu.selection_at(e, 2, 100, 100), None);
    }

    #[test]
    fn menu_mouse_click_selection_skip_noborder() {
        let mut menu = IdeMenu::default().with_name("testmenu");
        let mut editor = Editor::default();
        let mut completer = FakeCompleter::new(&["a", "b"]);

        setup_menu(&mut menu, &mut editor, &mut completer, (100, 100));

        menu.skip_values = 1;
        menu.working_details.space_left = 10;
        let border = menu.default_details.border.is_some() as u16;
        let space_left = menu.working_details.space_left;
        let completion_width = menu.working_details.completion_width;

        let (a, b, c, d, e) = (
            0,
            space_left + border - 1,
            space_left + border,
            space_left + completion_width - border - 1,
            space_left + completion_width - border,
        );

        assert_eq!(menu.selection_at(a, 0, 100, 100), None);
        assert_eq!(menu.selection_at(b, 0, 100, 100), None);
        assert_eq!(menu.selection_at(c, 0, 100, 100), Some(1));
        assert_eq!(menu.selection_at(d, 0, 100, 100), Some(1));
        assert_eq!(menu.selection_at(e, 0, 100, 100), None);

        assert_eq!(menu.selection_at(a, 1, 100, 100), None);
        assert_eq!(menu.selection_at(b, 1, 100, 100), None);
        assert_eq!(menu.selection_at(c, 1, 100, 100), None);
        assert_eq!(menu.selection_at(d, 1, 100, 100), None);
        assert_eq!(menu.selection_at(e, 1, 100, 100), None);
    }

    struct DescribedCompleter;

    impl Completer for DescribedCompleter {
        fn complete(&mut self, _line: &str, pos: usize) -> crate::CompletionResult {
            crate::CompletionResult::fresh(
                ["a", "b"]
                    .map(|name| Suggestion {
                        description: Some("a description".to_string()),
                        ..fake_suggestion(name, pos)
                    })
                    .to_vec(),
            )
        }
    }

    /// With the description drawn on the left, the completion box starts
    /// after it, so clicks on the description select nothing.
    #[test]
    fn menu_mouse_click_selection_description_left() {
        let mut menu = IdeMenu::default()
            .with_default_border()
            .with_description_mode(DescriptionMode::Left)
            .with_name("testmenu");
        menu.set_cursor_pos((50, 0));
        let mut editor = Editor::default();

        setup_menu(&mut menu, &mut editor, &mut DescribedCompleter, (100, 100));

        let details = &menu.working_details;
        assert!(!details.description_is_right);
        assert!(details.description_width > 0);
        let box_left = details.space_left + details.description_width + details.description_offset;

        assert_eq!(menu.selection_at(details.space_left + 1, 1, 100, 100), None);
        assert_eq!(menu.selection_at(box_left + 1, 1, 100, 100), Some(0));
        assert_eq!(menu.selection_at(box_left + 1, 2, 100, 100), Some(1));
    }

    fn rendered_rows(menu: IdeMenu, values: &[&str], use_ansi_coloring: bool) -> Vec<String> {
        let mut menu = menu;
        setup_menu(
            &mut menu,
            &mut Editor::default(),
            &mut FakeCompleter::new(values),
            (100, 20),
        );
        menu.menu_string(20, use_ansi_coloring)
            .lines()
            .map(String::from)
            .collect()
    }

    /// Without a border there is nothing to draw at the row edges.
    #[rstest]
    #[case::plain(false)]
    #[case::colored(true)]
    fn rows_without_border_have_no_edge_chars(#[case] use_ansi_coloring: bool) {
        let rows = rendered_rows(IdeMenu::default(), &["ab", "cd"], use_ansi_coloring);
        assert!(rows.iter().all(|row| !row.contains('\0')), "{rows:?}");
    }

    /// The `>` marking the selection without color takes its column from the
    /// One layout drawn without and with color, the colored rows without
    /// their escapes, so the two can be compared column by column.
    struct Renderings {
        menu: IdeMenu,
        plain: Vec<String>,
        colored: Vec<String>,
    }

    fn renderings(
        menu: IdeMenu,
        completer: &mut dyn Completer,
        cursor_col: u16,
        terminal_width: u16,
    ) -> Renderings {
        let mut menu = menu;
        menu.set_cursor_pos((cursor_col, 0));
        setup_menu(
            &mut menu,
            &mut Editor::default(),
            completer,
            (terminal_width, 20),
        );
        let rows = |use_ansi_coloring| {
            menu.menu_string(20, use_ansi_coloring)
                .lines()
                .map(strip_ansi_escapes::strip_str)
                .collect::<Vec<_>>()
        };
        let colored = rows(true);
        let plain = rows(false);
        Renderings {
            menu,
            plain,
            colored,
        }
    }

    /// `row` with `cell` put in at `column`, or over what is there.
    fn with_cell(row: &str, column: usize, cell: char, insert: bool) -> String {
        let mut cells: Vec<char> = row.chars().collect();
        if insert {
            cells.insert(column, cell);
        } else {
            cells[column] = cell;
        }
        cells.into_iter().collect()
    }

    /// The column the marker is in, when exactly one row has one.
    fn marker_column(rows: &[String]) -> Option<usize> {
        let mut columns = rows
            .iter()
            .filter_map(|row| row.chars().position(|cell| cell == '>'));
        let column = columns.next();
        column.filter(|_| columns.next().is_none())
    }

    fn bordered(menu: IdeMenu, border: bool) -> IdeMenu {
        if border {
            menu.with_default_border()
        } else {
            menu
        }
    }

    /// Under a cursor away from the left edge the menu is indented, and the
    /// `>` marking the selection without color takes the last column of that
    /// indentation. The box is the colored one, value and all.
    #[rstest]
    fn plain_marker_sits_left_of_an_indented_box(
        #[values(false, true)] border: bool,
        #[values(0, 1)] padding: u16,
        #[values(&["abc", "de"], &["abcd", "x"], &["abcde", "x"], &["git"])] values: &[&str],
    ) {
        let menu = bordered(IdeMenu::default().with_padding(padding), border);
        let drawn = renderings(menu, &mut FakeCompleter::new(values), 10, 100);
        let box_left = drawn.menu.working_details.space_left as usize;
        assert!(box_left > 0);

        assert_eq!(marker_column(&drawn.plain), Some(box_left - 1));
        let unmarked: Vec<_> = drawn
            .plain
            .iter()
            .map(|row| with_cell(row, box_left - 1, ' ', false))
            .collect();
        assert_eq!(unmarked, drawn.colored);
    }

    /// A box at the left edge has no column to its left, so the whole menu
    /// moves one to the right to make it.
    #[rstest]
    fn plain_marker_shifts_a_box_at_the_left_edge(
        #[values(false, true)] border: bool,
        #[values(0, 1)] padding: u16,
        #[values(&["abc", "de"], &["abcd", "x"], &["abcde", "x"], &["git"])] values: &[&str],
    ) {
        let menu = bordered(IdeMenu::default().with_padding(padding), border);
        let drawn = renderings(menu, &mut FakeCompleter::new(values), 0, 100);

        assert_eq!(marker_column(&drawn.plain), Some(0));
        let unmarked: Vec<_> = drawn
            .plain
            .iter()
            .map(|row| row.chars().skip(1).collect::<String>())
            .collect();
        assert_eq!(unmarked, drawn.colored);
    }

    /// The box clicked on is the one drawn, also when it was moved.
    #[test]
    fn clicks_follow_a_box_shifted_for_the_marker() {
        let drawn = renderings(
            IdeMenu::default(),
            &mut FakeCompleter::new(&["abc", "de"]),
            0,
            100,
        );
        assert_eq!(drawn.plain, [">abc", " de "]);

        assert_eq!(drawn.menu.selection_at(0, 0, 100, 20), None);
        assert_eq!(drawn.menu.selection_at(1, 1, 100, 20), Some(1));
        assert_eq!(drawn.menu.selection_at(3, 0, 100, 20), Some(0));
        assert_eq!(drawn.menu.selection_at(4, 0, 100, 20), None);
    }

    /// A box as wide as the terminal can neither spare a column nor move, so
    /// only then the marker takes a column from the selected value.
    #[rstest]
    #[case::value_fits(false, &["ab", "c"], &[">ab", "c  "])]
    #[case::no_room_for_an_ellipsis(true, &["abc", "de"], &["╭───╮", "│>ab│", "│de │", "╰───╯"])]
    #[case::ellipsis(false, &["abcdef", "gh"], &[">ab...", "gh    "])]
    fn plain_marker_takes_from_the_value_at_full_width(
        #[case] border: bool,
        #[case] values: &[&str],
        #[case] expected: &[&str],
    ) {
        let terminal_width = expected[0].width() as u16;
        let menu = bordered(IdeMenu::default(), border);
        let drawn = renderings(menu, &mut FakeCompleter::new(values), 0, terminal_width);
        assert_eq!(drawn.plain, expected);
    }

    fn description_left(offset: u16) -> IdeMenu {
        IdeMenu::default()
            .with_default_border()
            .with_description_mode(DescriptionMode::Left)
            .with_description_offset(offset)
    }

    /// With the description on the left the marker column is the gap
    /// between the two boxes.
    #[test]
    fn plain_marker_uses_the_gap_after_a_left_description() {
        let drawn = renderings(description_left(1), &mut DescribedCompleter, 50, 100);
        let details = &drawn.menu.working_details;
        assert_eq!(details.description_offset, 1);
        let box_left = (details.space_left + details.description_width) as usize + 1;

        assert_eq!(marker_column(&drawn.plain), Some(box_left - 1));
        let unmarked: Vec<_> = drawn
            .plain
            .iter()
            .map(|row| with_cell(row, box_left - 1, ' ', false))
            .collect();
        assert_eq!(unmarked, drawn.colored);
    }

    /// Without a gap the completion box moves one column away from the
    /// description, which stays where it is and whole.
    #[test]
    fn plain_marker_parts_a_left_description_from_its_box() {
        let drawn = renderings(description_left(0), &mut DescribedCompleter, 50, 100);
        let details = &drawn.menu.working_details;
        let box_left = (details.space_left + details.description_width) as usize;

        assert_eq!(marker_column(&drawn.plain), Some(box_left));
        let boxes = details.completion_width as usize + box_left;
        let unmarked: Vec<_> = drawn
            .plain
            .iter()
            .zip(&drawn.colored)
            .map(|(_, colored)| {
                if colored.chars().count() > box_left && colored.chars().count() <= boxes {
                    with_cell(colored, box_left, ' ', true)
                } else {
                    colored.clone()
                }
            })
            .collect();
        let plain: Vec<_> = drawn
            .plain
            .iter()
            .map(|row| row.replace('>', " "))
            .collect();
        assert_eq!(plain, unmarked);
        assert_eq!(
            drawn.menu.selection_at(box_left as u16 + 2, 1, 100, 20),
            Some(0)
        );
        assert_eq!(
            drawn.menu.selection_at(box_left as u16 + 1, 1, 100, 20),
            None
        );
    }

    /// Against the right edge that move has no room either, so the marker
    /// takes its column from the value and no row grows past the terminal.
    #[test]
    fn plain_marker_never_widens_a_menu_at_the_right_edge() {
        let drawn = renderings(description_left(0), &mut DescribedCompleter, 99, 100);
        assert_eq!(drawn.menu.working_details.space_right, 0);

        assert!(marker_column(&drawn.plain).is_some(), "{:?}", drawn.plain);
        let widths = |rows: &[String]| rows.iter().map(|row| row.width()).collect::<Vec<_>>();
        assert_eq!(widths(&drawn.plain), widths(&drawn.colored));
        assert!(widths(&drawn.plain).iter().all(|width| *width <= 100));
    }

    /// The colored rows do not know about the marker.
    #[test]
    fn colored_rows_are_unchanged() {
        let mut menu = IdeMenu::default().with_default_border();
        setup_menu(
            &mut menu,
            &mut Editor::default(),
            &mut FakeCompleter::new(&["abc", "de"]),
            (100, 20),
        );
        assert_eq!(
            menu.menu_string(20, true),
            "╭───╮\n\
             │\u{1b}[90m\u{1b}[0m\u{1b}[1;7;32mabc\u{1b}[0m│\n\
             │\u{1b}[90m\u{1b}[0m\u{1b}[90mde \u{1b}[0m│\n\
             ╰───╯"
        );
    }

    /// Completions with a description that wraps to three lines at width 5.
    struct ThreeLineDescription(&'static [&'static str]);

    impl Completer for ThreeLineDescription {
        fn complete(&mut self, _line: &str, pos: usize) -> crate::CompletionResult {
            crate::CompletionResult::fresh(
                self.0
                    .iter()
                    .map(|name| Suggestion {
                        description: Some("one two seven".to_string()),
                        ..fake_suggestion(name, pos)
                    })
                    .collect::<Vec<_>>(),
            )
        }
    }

    fn described_menu(menu: IdeMenu, values: &'static [&'static str]) -> IdeMenu {
        let mut menu = menu
            .with_min_description_width(5)
            .with_max_description_width(5);
        menu.set_cursor_pos((10, 0));
        setup_menu(
            &mut menu,
            &mut Editor::default(),
            &mut ThreeLineDescription(values),
            (40, 20),
        );
        menu
    }

    /// The description box joins the completion box row by row on its side,
    /// and whichever box is taller keeps the other one's column.
    #[rstest]
    #[case::right(
        DescriptionMode::Right,
        false,
        &["ab", "cd"],
        &["          ab  one  ", "          cd  two  ", "              seven"]
    )]
    #[case::right_bordered(
        DescriptionMode::Right,
        true,
        &["ab", "cd"],
        &[
            "         ╭───╮ ╭───╮",
            "         │ab │ │one│",
            "         │cd │ │two│",
            "         ╰───╯ │sev│",
            "               │en │",
            "               ╰───╯",
        ]
    )]
    #[case::left(
        DescriptionMode::Left,
        false,
        &["ab", "cd", "ef", "gh"],
        &["    one   ab ", "    two   cd ", "    seven ef ", "          gh "]
    )]
    #[case::left_bordered(
        DescriptionMode::Left,
        true,
        &["ab", "cd", "ef", "gh"],
        &[
            "   ╭───╮ ╭───╮",
            "   │one│ │ab │",
            "   │two│ │cd │",
            "   │sev│ │ef │",
            "   │en │ │gh │",
            "   ╰───╯ ╰───╯",
        ]
    )]
    fn description_is_drawn_beside_the_completions(
        #[case] mode: DescriptionMode,
        #[case] border: bool,
        #[case] values: &'static [&'static str],
        #[case] rows: &[&str],
    ) {
        let menu = IdeMenu::default().with_description_mode(mode);
        let menu = if border {
            menu.with_default_border()
        } else {
            menu
        };
        let menu = described_menu(menu, values);
        let shown = strip_ansi_escapes::strip_str(menu.menu_string(20, true));
        assert_eq!(shown.lines().collect::<Vec<_>>(), rows);
    }

    #[test]
    fn description_taller_than_its_limit_ends_in_an_ellipsis() {
        let menu = described_menu(
            IdeMenu::default()
                .with_description_mode(DescriptionMode::Right)
                .with_max_description_height(2),
            &["ab"],
        );
        let shown = strip_ansi_escapes::strip_str(menu.menu_string(20, true));
        assert_eq!(
            shown.lines().collect::<Vec<_>>(),
            ["          ab  one  ", "              ...  "]
        );
    }

    /// The description box belongs to the selected entry, so a menu with
    /// nothing chosen neither draws one nor leaves room for it.
    #[test]
    fn hidden_selection_shows_no_description() {
        let mut menu = IdeMenu::default().with_description_mode(DescriptionMode::Right);
        menu.set_selection_shown(false);
        let menu = described_menu(menu, &["ab", "cd"]);

        let shown = strip_ansi_escapes::strip_str(menu.menu_string(20, true));

        assert_eq!(
            shown.lines().map(str::trim_end).collect::<Vec<_>>(),
            ["          ab", "          cd"]
        );
        assert_eq!(menu.working_details.description_width, 0);
    }

    /// `with_correct_cursor_pos` lines the completions up with the start of
    /// the word being completed instead of the cursor.
    #[rstest]
    #[case::at_cursor(false, 10)]
    #[case::at_word_start(true, 8)]
    fn correct_cursor_pos_moves_the_menu_to_the_word_start(
        #[case] correct: bool,
        #[case] space_left: u16,
    ) {
        let mut menu = IdeMenu::default().with_correct_cursor_pos(correct);
        menu.set_cursor_pos((10, 0));
        let mut editor = Editor::default();
        editor.set_buffer("ab".to_string(), UndoBehavior::CreateUndoPoint);
        setup_menu(
            &mut menu,
            &mut editor,
            &mut FakeCompleter::new(&["abcd", "abef"]),
            (40, 20),
        );
        assert_eq!(menu.working_details.space_left, space_left);
    }

    #[rstest]
    #[case::plain(false, "NO RECORDS FOUND".to_string())]
    #[case::colored(true, format!(
        "{}NO RECORDS FOUND{RESET}",
        MenuSettings::default().color.selected_text_style.prefix()
    ))]
    fn empty_menu_says_so(#[case] use_ansi_coloring: bool, #[case] msg: String) {
        let menu = IdeMenu::default();
        assert_eq!(menu.menu_string(10, use_ansi_coloring), msg);
    }
}
