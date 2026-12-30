use {
    super::MenuSettings,
    crate::{
        menu_functions::{
            escape_suggestions, replace_in_buffer, resolve_completer_input, CompletionPhase,
        },
        Completer, Editor, Menu, MenuBuilder, MenuEvent, Painter, Suggestion, Suggestions,
    },
    nu_ansi_term::ansi::RESET,
};

/// Default values used as reference for the menu. These values are set during
/// the initial declaration of the menu and are always kept as reference for the
/// changeable [`WorkingDetails`]
struct DefaultMenuDetails {
    /// Number of columns that the menu will have
    pub columns: u16,
    /// Column width
    pub col_width: Option<usize>,
    /// Column padding
    pub col_padding: usize,
    /// Number of rows for commands
    pub selection_rows: u16,
    /// Number of rows allowed to display the description
    pub description_rows: usize,
}

impl Default for DefaultMenuDetails {
    fn default() -> Self {
        Self {
            columns: 4,
            col_width: None,
            col_padding: 2,
            selection_rows: 4,
            description_rows: 10,
        }
    }
}

/// Represents the actual column conditions of the menu. These conditions change
/// since they need to accommodate possible different line sizes for the column values
#[derive(Default)]
struct WorkingDetails {
    /// Number of columns that the menu will have
    pub columns: u16,
    /// Column width
    pub col_width: usize,
    /// Number of rows for description
    pub description_rows: usize,
}

/// Completion menu definition
pub struct DescriptionMenu {
    /// Menu settings
    settings: MenuSettings,
    /// Menu status
    active: bool,
    /// Where the menu stands between its activation and a final answer
    phase: CompletionPhase,
    /// Default column details that are set when creating the menu
    /// These values are the reference for the working details
    default_details: DefaultMenuDetails,
    /// Number of minimum rows that are displayed when
    /// the required lines is larger than the available lines
    min_rows: u16,
    /// Working column details keep changing based on the collected values
    working_details: WorkingDetails,
    /// Menu cached values
    values: Suggestions,
    /// column position of the cursor. Starts from 0
    col_pos: usize,
    /// row position in the menu. Starts from 0
    row_pos: usize,
    /// Event sent to the menu
    event: Option<MenuEvent>,
    /// String collected after the menu is activated
    input: Option<String>,
    /// Examples to select
    examples: Vec<String>,
    /// Example index
    example_index: Option<usize>,
    /// Examples may not be shown if there is not enough space in the screen
    show_examples: bool,
    /// Skipped description rows
    skipped_rows: usize,
}

impl Default for DescriptionMenu {
    fn default() -> Self {
        Self {
            settings: MenuSettings::default()
                .with_name("description_menu")
                .with_marker("? ")
                .with_only_buffer_difference(true),
            active: false,
            phase: CompletionPhase::default(),
            default_details: DefaultMenuDetails::default(),
            min_rows: 3,
            working_details: WorkingDetails::default(),
            values: Suggestions::default(),
            col_pos: 0,
            row_pos: 0,
            event: None,
            input: None,
            examples: Vec::new(),
            example_index: None,
            show_examples: true,
            skipped_rows: 0,
        }
    }
}

// Menu configuration functions
impl MenuBuilder for DescriptionMenu {
    fn settings_mut(&mut self) -> &mut MenuSettings {
        &mut self.settings
    }
}

// Menu specific configuration functions
impl DescriptionMenu {
    /// Menu builder with new columns value
    pub fn with_columns(mut self, columns: u16) -> Self {
        self.default_details.columns = columns;
        self
    }

    /// Menu builder with new column width value
    pub fn with_column_width(mut self, col_width: Option<usize>) -> Self {
        self.default_details.col_width = col_width;
        self
    }

    /// Menu builder with new column width value
    pub fn with_column_padding(mut self, col_padding: usize) -> Self {
        self.default_details.col_padding = col_padding;
        self
    }

    /// Menu builder with new selection rows value
    pub fn with_selection_rows(mut self, selection_rows: u16) -> Self {
        self.default_details.selection_rows = selection_rows;
        self
    }

    /// Menu builder with new description rows value
    pub fn with_description_rows(mut self, description_rows: usize) -> Self {
        self.default_details.description_rows = description_rows;
        self
    }
}

// Menu functionality
impl DescriptionMenu {
    /// Move menu cursor to the next element
    fn move_next(&mut self) {
        let mut new_col = self.col_pos + 1;
        let mut new_row = self.row_pos;

        if new_col >= self.get_cols() {
            new_row += 1;
            new_col = 0;
        }

        if new_row >= self.get_rows() {
            new_row = 0;
            new_col = 0;
        }

        let position = new_row * self.get_cols() + new_col;
        if position >= self.get_values().len() {
            self.reset_position();
        } else {
            self.col_pos = new_col;
            self.row_pos = new_row;
        }
    }

    /// Move menu cursor to the previous element
    fn move_previous(&mut self) {
        let new_col = self.col_pos.checked_sub(1);

        let (new_col, new_row) = match new_col {
            Some(col) => (col, self.row_pos),
            None => match self.row_pos.checked_sub(1) {
                Some(row) => (self.get_cols().saturating_sub(1), row),
                None => (
                    self.get_cols().saturating_sub(1),
                    self.get_rows().saturating_sub(1),
                ),
            },
        };

        let position = new_row * self.get_cols() + new_col;
        if position >= self.get_values().len() {
            self.col_pos = (self.get_values().len() % self.get_cols()).saturating_sub(1);
            self.row_pos = self.get_rows().saturating_sub(1);
        } else {
            self.col_pos = new_col;
            self.row_pos = new_row;
        }
    }

    /// Move menu cursor one page down, stopping at the last row of the column
    fn move_next_page(&mut self) {
        let values = self.get_values().len();
        let last_row = values.saturating_sub(self.col_pos + 1) / self.get_cols();
        self.row_pos = self
            .row_pos
            .saturating_add(self.selection_rows().max(1))
            .min(last_row);
    }

    /// Move menu cursor one page up, stopping at the first row
    fn move_previous_page(&mut self) {
        self.row_pos = self.row_pos.saturating_sub(self.selection_rows().max(1));
    }

    /// Menu index based on column and row position
    fn index(&self) -> usize {
        self.row_pos * self.get_cols() + self.col_pos
    }

    /// Get selected value from the menu
    fn get_value(&self) -> Option<Suggestion> {
        self.get_values().get(self.index()).cloned()
    }

    /// Rows of values shown at once
    fn selection_rows(&self) -> usize {
        self.default_details.selection_rows.into()
    }

    /// Calculates how many rows the Menu will use
    fn get_rows(&self) -> usize {
        let values = self.get_values().len();

        if values == 0 {
            // When the values are empty the no_records_msg is shown, taking 1 line
            return 1;
        }

        let rows = values / self.get_cols();
        if !values.is_multiple_of(self.get_cols()) {
            rows + 1
        } else {
            rows
        }
    }

    /// Returns working details col width
    fn get_width(&self) -> usize {
        self.working_details.col_width
    }

    fn no_records_msg(&self, use_ansi_coloring: bool) -> String {
        let msg = "TYPE TO START SEARCH";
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

    /// Returns working details columns
    fn get_cols(&self) -> usize {
        self.working_details.columns.max(1).into()
    }

    /// End of line for menu
    fn end_of_line(&self, column: usize, index: usize) -> &str {
        let is_last = index == self.values.len().saturating_sub(1);
        if column == self.get_cols().saturating_sub(1) || is_last {
            "\n"
        } else {
            ""
        }
    }

    /// Update list of examples from the actual value
    fn update_examples(&mut self) {
        self.examples = self
            .get_value()
            .and_then(|suggestion| suggestion.extra)
            .unwrap_or_default();

        self.example_index = None;
    }

    /// Creates default string that represents one suggestion from the menu
    fn create_entry_string(
        &self,
        suggestion: &Suggestion,
        index: usize,
        column: usize,
        empty_space: usize,
        use_ansi_coloring: bool,
    ) -> String {
        let display_value = suggestion.display_value();
        let is_selected = self.settings.selection_shown && index == self.index();
        if use_ansi_coloring {
            if is_selected {
                format!(
                    "{}{}{}{:>empty$}{}",
                    self.settings.color.selected_text_style.prefix(),
                    display_value,
                    RESET,
                    "",
                    self.end_of_line(column, index),
                    empty = empty_space,
                )
            } else {
                format!(
                    "{}{}{}{:>empty$}{}",
                    self.settings.color.text_style.prefix(),
                    display_value,
                    RESET,
                    "",
                    self.end_of_line(column, index),
                    empty = empty_space,
                )
            }
        } else {
            // If no ansi coloring is found, then the selection word is
            // the line in uppercase
            let (marker, empty_space) = if is_selected {
                (">", empty_space.saturating_sub(1))
            } else {
                ("", empty_space)
            };

            let line = format!(
                "{}{}{:>empty$}{}",
                marker,
                display_value,
                "",
                self.end_of_line(column, index),
                empty = empty_space,
            );

            if is_selected {
                line.to_uppercase()
            } else {
                line
            }
        }
    }

    /// Description string with color
    fn create_description_string(&self, use_ansi_coloring: bool) -> String {
        let description = self
            .get_value()
            .and_then(|suggestion| suggestion.description)
            .unwrap_or_default()
            .lines()
            .skip(self.skipped_rows)
            .take(self.working_details.description_rows)
            .collect::<Vec<&str>>()
            .join("\n");

        if use_ansi_coloring && !description.is_empty() {
            format!(
                "{}{}{}",
                self.settings.color.description_style.prefix(),
                description,
                RESET,
            )
        } else {
            description
        }
    }

    /// Selectable list of examples from the actual value
    fn create_example_string(&self, use_ansi_coloring: bool) -> String {
        if !self.show_examples {
            return "".into();
        }

        // The lines of `example`, each after the first behind `separator`.
        let joined =
            |example: &str, separator: &str| example.lines().collect::<Vec<&str>>().join(separator);

        let examples: String = self
            .examples
            .iter()
            .enumerate()
            .map(|(index, example)| {
                if self.example_index == Some(index) {
                    // Styled line by line, so the style neither runs to the
                    // right margin nor covers a continuation line's indent.
                    let style = self.settings.color.selected_text_style.prefix();
                    let example = joined(example, &format!("{RESET}\n  {style}"));
                    format!("  {style}{example}{RESET}\n")
                } else {
                    format!("  {}\n", joined(example, "\n  "))
                }
            })
            .collect();

        if examples.is_empty() {
            "".into()
        } else if use_ansi_coloring {
            format!(
                "{}\n\nExamples:\n{}{}",
                self.settings.color.description_style.prefix(),
                RESET,
                examples,
            )
        } else {
            format!("\n\nExamples:\n{examples}",)
        }
    }
}

impl Menu for DescriptionMenu {
    /// Menu settings
    fn settings(&self) -> &MenuSettings {
        &self.settings
    }

    fn set_selection_shown(&mut self, shown: bool) {
        self.settings.selection_shown = shown;
    }

    /// Deactivates context menu
    fn is_active(&self) -> bool {
        self.active
    }

    /// The menu stays active even with one record
    fn can_quick_complete(&self) -> bool {
        false
    }

    /// The menu does not need to partially complete
    fn can_partially_complete(
        &mut self,
        _values_updated: bool,
        _editor: &mut Editor,
        _completer: &mut dyn Completer,
    ) -> bool {
        false
    }

    fn set_active(&mut self, active: bool) {
        self.active = active;
    }

    fn clear_input(&mut self) {
        self.input = None;
    }

    fn on_activate(&mut self) {
        self.phase.on_activate();
    }

    fn on_deactivate(&mut self) {
        self.values = Suggestions::default();
    }

    /// Handle menu event
    fn menu_event(&mut self, event: MenuEvent) {
        // Navigation must not overwrite the activation or edit that fetches the first rows.
        if self.is_awaiting_first_answer()
            && !matches!(
                event,
                MenuEvent::Activate(_) | MenuEvent::Edit(_) | MenuEvent::Deactivate
            )
        {
            return;
        }
        self.handle_menu_event(&event);
        self.event = Some(event);
    }

    /// Updates menu values
    fn reset_position(&mut self) {
        self.col_pos = 0;
        self.row_pos = 0;
        self.skipped_rows = 0;
    }

    fn update_values(&mut self, editor: &mut Editor, completer: &mut dyn Completer) {
        let (input, pos) = resolve_completer_input(editor, &mut self.input, &self.settings);

        // `into_shared` yields `None` for a `Pending` result (a background
        // completion is still in flight with nothing to show yet), so we keep the
        // current suggestions and selection rather than blanking the menu. A
        // settled result hands over its shared `Arc` without copying.
        let result = completer.complete(&input, pos);
        self.phase.note(&result);
        if let Some(values) = result.into_shared() {
            self.values = escape_suggestions(values);
            self.reset_position();
            // Not every answer comes with an event to refresh them on: the
            // engine hands over a finished background completion directly.
            self.update_examples();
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
            match event {
                MenuEvent::Activate(_) => {
                    self.reset_position();
                    self.update_values(editor, completer);
                    self.update_examples();
                }
                MenuEvent::Deactivate => self.active = false,
                MenuEvent::Edit(_) => {
                    self.reset_position();
                    self.update_values(editor, completer);
                    self.update_examples()
                }
                MenuEvent::NextElement => {
                    self.skipped_rows = 0;
                    self.move_next();
                    self.update_examples();
                }
                MenuEvent::PreviousElement => {
                    self.skipped_rows = 0;
                    self.move_previous();
                    self.update_examples();
                }
                MenuEvent::MoveUp => {
                    if let Some(example_index) = self.example_index {
                        if let Some(index) = example_index.checked_sub(1) {
                            self.example_index = Some(index);
                        } else {
                            self.example_index = Some(self.examples.len().saturating_sub(1));
                        }
                    } else if !self.examples.is_empty() {
                        self.example_index = Some(0);
                    }
                }
                MenuEvent::MoveDown => {
                    if let Some(example_index) = self.example_index {
                        let index = example_index + 1;
                        if index < self.examples.len() {
                            self.example_index = Some(index);
                        } else {
                            self.example_index = Some(0);
                        }
                    } else if !self.examples.is_empty() {
                        self.example_index = Some(0);
                    }
                }
                MenuEvent::MoveLeft => self.skipped_rows = self.skipped_rows.saturating_sub(1),
                MenuEvent::MoveRight => {
                    let skipped = self.skipped_rows + 1;
                    let description_rows = self
                        .get_value()
                        .and_then(|suggestion| suggestion.description)
                        .unwrap_or_default()
                        .lines()
                        .count();

                    let allowed_skips =
                        description_rows.saturating_sub(self.working_details.description_rows);

                    if skipped < allowed_skips {
                        self.skipped_rows = skipped;
                    } else {
                        self.skipped_rows = allowed_skips;
                    }
                }
                MenuEvent::NextPage => {
                    self.skipped_rows = 0;
                    self.move_next_page();
                    self.update_examples();
                }
                MenuEvent::PreviousPage => {
                    self.skipped_rows = 0;
                    self.move_previous_page();
                    self.update_examples();
                }
            }
        }

        // Laid out on every paint: a background answer brings no event.
        let max_width = self
            .get_values()
            .iter()
            .map(|suggestion| {
                suggestion
                    .display_value()
                    .len()
                    .saturating_add(self.default_details.col_padding)
            })
            .max()
            .unwrap_or(0);

        // If no default width is found, then the total screen width is used to estimate
        // the column width based on the default number of columns
        let default_width = if let Some(col_width) = self.default_details.col_width {
            col_width
        } else {
            // Floored: `with_columns(0)` is representable.
            let col_width = painter.screen_width() / self.default_details.columns.max(1);
            col_width as usize
        };

        // Adjusting the working width of the column based the max line width found
        // in the menu values. Floored: both can be 0 on a 0-width
        // terminal, and `possible_cols` divides by this. Capped: it is cast to
        // `u16` there, and `format!` panics on a wider padding.
        self.working_details.col_width =
            max_width.max(default_width).clamp(1, usize::from(u16::MAX));

        // The working columns is adjusted based on possible number of columns
        // that could be fitted in the screen with the calculated column width
        let possible_cols = painter.screen_width() / self.working_details.col_width as u16;
        if possible_cols > self.default_details.columns {
            self.working_details.columns = self.default_details.columns.max(1);
        } else {
            self.working_details.columns = possible_cols;
        }

        // Updating the working rows to display the description
        if self.menu_required_lines(painter.screen_width()) <= painter.remaining_lines() {
            self.working_details.description_rows = self.default_details.description_rows;
            self.show_examples = true;
        } else {
            self.working_details.description_rows = painter
                .remaining_lines()
                .saturating_sub(self.default_details.selection_rows.saturating_add(1))
                as usize;

            self.show_examples = false;
        }
    }

    /// The buffer gets replaced in the Span location
    fn replace_in_buffer(&self, editor: &mut Editor) {
        if let Some(mut suggestion) = self.get_value() {
            if let Some(example) = self.example_index.and_then(|i| self.examples.get(i)) {
                suggestion.value.clone_from(example);
            }
            replace_in_buffer(Some(suggestion), editor, self.settings.output_mode);
        }
    }

    /// Minimum rows that should be displayed by the menu
    fn min_rows(&self) -> u16 {
        self.get_rows().min(self.min_rows.into()) as u16
    }

    fn results_are_provisional(&self) -> bool {
        self.phase.provisional()
    }

    fn is_awaiting_first_answer(&self) -> bool {
        self.phase.awaiting_first_answer()
    }

    /// Gets values from filler that will be displayed in the menu
    fn get_values(&self) -> &[Suggestion] {
        &self.values
    }

    fn selection_at(
        &self,
        column: u16,
        menu_row: u16,
        _terminal_columns: u16,
        _available_lines: u16,
    ) -> Option<usize> {
        if self.get_values().is_empty() || self.get_width() == 0 {
            return None;
        }

        let columns = self.get_cols();
        let rows = self.selection_rows();
        let menu_row = usize::from(menu_row);
        let menu_column = column as usize / self.get_width();
        if menu_column >= columns || menu_row >= rows {
            return None;
        }

        let skip_row = (self.row_pos + 1).saturating_sub(rows);
        let index = (skip_row + menu_row) * columns + menu_column;
        if index >= self.get_values().len() {
            return None;
        }

        Some(index)
    }

    fn set_selection(&mut self, index: usize) {
        if index >= self.get_values().len() {
            return;
        }

        let columns = self.get_cols();
        self.row_pos = index / columns;
        self.col_pos = index % columns;
        self.skipped_rows = 0;
        self.update_examples();
    }

    fn menu_required_lines(&self, _terminal_columns: u16) -> u16 {
        let example_lines = self
            .examples
            .iter()
            .fold(0, |acc, example| example.lines().count() + acc);

        self.selection_rows()
            .saturating_add(self.default_details.description_rows)
            .saturating_add(example_lines)
            .saturating_add(3)
            .min(u16::MAX.into()) as u16
    }

    fn menu_string(&self, _available_lines: u16, use_ansi_coloring: bool) -> String {
        if self.get_values().is_empty() {
            self.no_records_msg(use_ansi_coloring)
        } else {
            // The skip values represent the number of lines that should be skipped
            // while printing the menu
            let available_lines = self.selection_rows();
            let skip_values = if self.row_pos >= available_lines {
                let skip_lines = self.row_pos.saturating_sub(available_lines) + 1;
                skip_lines * self.get_cols()
            } else {
                0
            };

            // It seems that crossterm prefers to have a complete string ready to be printed
            // rather than looping through the values and printing multiple things
            // This reduces the flickering when printing the menu
            let available_values = available_lines * self.get_cols();
            let selection_values: String = self
                .get_values()
                .iter()
                .skip(skip_values)
                .take(available_values)
                .enumerate()
                .map(|(index, suggestion)| {
                    // Correcting the enumerate index based on the number of skipped values
                    let index = index + skip_values;
                    let column = index % self.get_cols();
                    let empty_space = self
                        .get_width()
                        .saturating_sub(suggestion.display_value().len());

                    self.create_entry_string(
                        suggestion,
                        index,
                        column,
                        empty_space,
                        use_ansi_coloring,
                    )
                })
                .collect();

            // The description and examples belong to the selected entry, so
            // there are none to show while no entry is chosen.
            if !self.settings.selection_shown {
                return selection_values;
            }

            format!(
                "{}{}{}",
                selection_values,
                self.create_description_string(use_ansi_coloring),
                self.create_example_string(use_ansi_coloring)
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::painting::{Painter, W};
    use crate::{Span, Suggestion};
    use rstest::rstest;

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
                    .map(|c| Suggestion {
                        value: c.to_string(),
                        span: Span { start: 0, end: pos },
                        ..Default::default()
                    })
                    .collect::<Vec<_>>(),
            )
        }
    }

    fn setup_menu(
        menu: &mut DescriptionMenu,
        editor: &mut Editor,
        completer: &mut dyn Completer,
        terminal_size: (u16, u16),
    ) {
        let mut painter = Painter::new(W::sink());
        painter.handle_resize(terminal_size.0, terminal_size.1);

        menu.menu_event(MenuEvent::Activate(false));
        menu.update_working_details(editor, completer, &painter);
    }

    /// `with_columns(0)` reaches the layout's screen-width division.
    #[test]
    fn zero_configured_columns_does_not_panic_the_layout() {
        let mut menu = DescriptionMenu::default().with_columns(0);
        let mut editor = Editor::default();
        let mut completer = FakeCompleter::new(&["alpha", "beta", "gamma"]);
        setup_menu(&mut menu, &mut editor, &mut completer, (30, 10));
        assert!(!menu.menu_string(10, false).is_empty());
    }

    /// Empty suggestions on a 0-width terminal zero both width candidates,
    /// and `possible_cols` divides by their max.
    #[test]
    fn zero_width_terminal_does_not_panic_the_layout() {
        let mut menu = DescriptionMenu::default();
        let mut editor = Editor::default();
        let mut completer = FakeCompleter::new(&[]);
        let mut painter = Painter::new(W::sink());
        painter.handle_resize(0, 0);
        menu.menu_event(MenuEvent::Activate(false));
        menu.update_working_details(&mut editor, &mut completer, &painter);
    }

    /// Pages move by `selection_rows` and stop at the first row and at the
    /// last row of the selected column, which is short in an uneven grid.
    #[rstest]
    #[case::one_column(1, 0, [4, 8, 9, 9], [5, 1, 0, 0])]
    #[case::short_last_column(3, 2, [2, 2, 2, 2], [0, 0, 0, 0])]
    #[case::full_last_column(3, 0, [3, 3, 3, 3], [0, 0, 0, 0])]
    fn page_moves_stop_at_first_and_last_row(
        #[case] columns: u16,
        #[case] col_pos: usize,
        #[case] down: [usize; 4],
        #[case] up: [usize; 4],
    ) {
        let mut completer = FakeCompleter {
            completions: (0..10).map(|v| v.to_string()).collect(),
        };
        let mut menu = DescriptionMenu::default().with_selection_rows(4);
        menu.working_details.columns = columns;
        menu.update_values(&mut Editor::default(), &mut completer);
        menu.col_pos = col_pos;

        let rows = [(); 4].map(|_| {
            menu.move_next_page();
            menu.row_pos
        });
        assert_eq!(rows, down);

        let rows = [(); 4].map(|_| {
            menu.move_previous_page();
            menu.row_pos
        });
        assert_eq!(rows, up);
    }

    #[test]
    fn menu_mouse_click_selection() {
        let mut menu = DescriptionMenu::default()
            .with_columns(4)
            .with_column_width(Some(10))
            .with_name("testmenu");
        let mut editor = Editor::default();
        let mut completer = FakeCompleter::new(&["a", "b", "c", "d", "e", "f"]);

        setup_menu(&mut menu, &mut editor, &mut completer, (100, 100));

        assert_eq!(menu.selection_at(0, 0, 100, 100), Some(0));
        assert_eq!(menu.selection_at(9, 0, 100, 100), Some(0));
        assert_eq!(menu.selection_at(10, 0, 100, 100), Some(1));
        assert_eq!(menu.selection_at(19, 0, 100, 100), Some(1));
        assert_eq!(menu.selection_at(20, 0, 100, 100), Some(2));
        assert_eq!(menu.selection_at(29, 0, 100, 100), Some(2));
        assert_eq!(menu.selection_at(30, 0, 100, 100), Some(3));
        assert_eq!(menu.selection_at(39, 0, 100, 100), Some(3));
        assert_eq!(menu.selection_at(40, 0, 100, 100), None);
        assert_eq!(menu.selection_at(49, 0, 100, 100), None);

        assert_eq!(menu.selection_at(0, 1, 100, 100), Some(4));
        assert_eq!(menu.selection_at(9, 1, 100, 100), Some(4));
        assert_eq!(menu.selection_at(10, 1, 100, 100), Some(5));
        assert_eq!(menu.selection_at(19, 1, 100, 100), Some(5));
        assert_eq!(menu.selection_at(20, 1, 100, 100), None);
        assert_eq!(menu.selection_at(29, 1, 100, 100), None);
        assert_eq!(menu.selection_at(30, 1, 100, 100), None);
        assert_eq!(menu.selection_at(39, 1, 100, 100), None);
        assert_eq!(menu.selection_at(40, 1, 100, 100), None);
        assert_eq!(menu.selection_at(49, 1, 100, 100), None);

        assert_eq!(menu.selection_at(0, 2, 100, 100), None);
        assert_eq!(menu.selection_at(9, 2, 100, 100), None);
        assert_eq!(menu.selection_at(10, 2, 100, 100), None);
        assert_eq!(menu.selection_at(19, 2, 100, 100), None);
        assert_eq!(menu.selection_at(20, 2, 100, 100), None);
        assert_eq!(menu.selection_at(29, 2, 100, 100), None);
        assert_eq!(menu.selection_at(30, 2, 100, 100), None);
        assert_eq!(menu.selection_at(39, 2, 100, 100), None);
        assert_eq!(menu.selection_at(40, 2, 100, 100), None);
        assert_eq!(menu.selection_at(49, 2, 100, 100), None);
    }

    #[test]
    fn menu_mouse_click_selection_skip() {
        let mut menu = DescriptionMenu::default()
            .with_columns(2)
            .with_column_width(Some(10))
            .with_name("testmenu");
        let mut editor = Editor::default();
        let mut completer = FakeCompleter::new(&["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"]);

        setup_menu(&mut menu, &mut editor, &mut completer, (100, 100));
        menu.row_pos = 4;

        assert_eq!(menu.selection_at(0, 0, 100, 100), Some(2));
        assert_eq!(menu.selection_at(9, 0, 100, 100), Some(2));
        assert_eq!(menu.selection_at(10, 0, 100, 100), Some(3));
        assert_eq!(menu.selection_at(19, 0, 100, 100), Some(3));

        assert_eq!(menu.selection_at(0, 1, 100, 100), Some(4));
        assert_eq!(menu.selection_at(9, 1, 100, 100), Some(4));
        assert_eq!(menu.selection_at(10, 1, 100, 100), Some(5));
        assert_eq!(menu.selection_at(19, 1, 100, 100), Some(5));

        assert_eq!(menu.selection_at(0, 2, 100, 100), Some(6));
        assert_eq!(menu.selection_at(9, 2, 100, 100), Some(6));
        assert_eq!(menu.selection_at(10, 2, 100, 100), Some(7));
        assert_eq!(menu.selection_at(19, 2, 100, 100), Some(7));

        assert_eq!(menu.selection_at(0, 3, 100, 100), Some(8));
        assert_eq!(menu.selection_at(9, 3, 100, 100), Some(8));
        assert_eq!(menu.selection_at(10, 3, 100, 100), Some(9));
        assert_eq!(menu.selection_at(19, 3, 100, 100), Some(9));

        assert_eq!(menu.selection_at(0, 4, 100, 100), None);
        assert_eq!(menu.selection_at(9, 4, 100, 100), None);
        assert_eq!(menu.selection_at(10, 4, 100, 100), None);
        assert_eq!(menu.selection_at(19, 4, 100, 100), None);
    }

    struct ExampleCompleter;

    impl Completer for ExampleCompleter {
        fn complete(&mut self, _line: &str, pos: usize) -> crate::CompletionResult {
            crate::CompletionResult::fresh(
                ["alpha", "beta"]
                    .map(|value| Suggestion {
                        value: value.to_string(),
                        span: Span { start: 0, end: pos },
                        extra: Some(vec![format!("{value} example")]),
                        ..Default::default()
                    })
                    .to_vec(),
            )
        }
    }

    /// A click selects like `NextElement` does, so Enter cannot insert the
    /// example chosen for the entry selected before the click.
    #[test]
    fn set_selection_refreshes_examples() {
        let mut menu = DescriptionMenu::default();
        menu.update_values(&mut Editor::default(), &mut ExampleCompleter);
        menu.update_examples();
        menu.example_index = Some(0);
        menu.skipped_rows = 2;

        menu.set_selection(1);

        assert_eq!(menu.examples, ["beta example"]);
        assert_eq!(menu.example_index, None);
        assert_eq!(menu.skipped_rows, 0);
    }

    /// Two entries with a description and examples, like nushell's help menu.
    struct HelpCompleter;

    impl Completer for HelpCompleter {
        fn complete(&mut self, _line: &str, pos: usize) -> crate::CompletionResult {
            let entry = |value: &str, description: &str, examples: &[&str]| Suggestion {
                value: value.to_string(),
                description: Some(description.to_string()),
                extra: Some(examples.iter().map(|e| e.to_string()).collect()),
                span: Span { start: 0, end: pos },
                ..Default::default()
            };
            crate::CompletionResult::fresh(vec![
                entry(
                    "ls",
                    "List files\nin the\ncurrent\ndirectory",
                    &["ls -a", "ls -l"],
                ),
                entry("cd", "Change directory", &["cd ~"]),
            ])
        }
    }

    /// Delivers `event` the way the engine does: stored by `menu_event`,
    /// applied by the next `update_working_details`.
    fn send(menu: &mut DescriptionMenu, editor: &mut Editor, event: MenuEvent) {
        let mut painter = Painter::new(W::sink());
        painter.handle_resize(100, 100);
        menu.menu_event(event);
        menu.update_working_details(editor, &mut HelpCompleter, &painter);
    }

    fn help_menu(editor: &mut Editor) -> DescriptionMenu {
        let mut menu = DescriptionMenu::default()
            .with_columns(2)
            .with_column_width(Some(6));
        send(&mut menu, editor, MenuEvent::Activate(false));
        send(&mut menu, editor, MenuEvent::Edit(false));
        menu
    }

    #[test]
    fn down_and_up_walk_the_examples_and_wrap() {
        let mut editor = Editor::default();
        let mut menu = help_menu(&mut editor);

        let walk = |menu: &mut DescriptionMenu, editor: &mut Editor, event: fn() -> MenuEvent| {
            [(); 3].map(|_| {
                send(menu, editor, event());
                menu.example_index
            })
        };
        assert_eq!(
            walk(&mut menu, &mut editor, || MenuEvent::MoveDown),
            [Some(0), Some(1), Some(0)]
        );
        assert_eq!(
            walk(&mut menu, &mut editor, || MenuEvent::MoveUp),
            [Some(1), Some(0), Some(1)]
        );
    }

    #[test]
    fn up_and_down_select_nothing_without_examples() {
        let mut editor = Editor::default();
        let mut menu = DescriptionMenu::default();
        send(&mut menu, &mut editor, MenuEvent::MoveDown);
        send(&mut menu, &mut editor, MenuEvent::MoveUp);
        assert_eq!(menu.example_index, None);
    }

    #[test]
    fn moving_to_another_entry_drops_the_chosen_example() {
        let mut editor = Editor::default();
        let mut menu = help_menu(&mut editor);
        send(&mut menu, &mut editor, MenuEvent::MoveDown);

        send(&mut menu, &mut editor, MenuEvent::NextElement);
        assert_eq!(menu.examples, ["cd ~"]);
        assert_eq!(menu.example_index, None);

        send(&mut menu, &mut editor, MenuEvent::PreviousElement);
        assert_eq!(menu.examples, ["ls -a", "ls -l"]);
    }

    #[rstest]
    #[case::entry(None, "ls")]
    #[case::example(Some(1), "ls -l")]
    fn accepting_inserts_the_entry_or_its_chosen_example(
        #[case] example: Option<usize>,
        #[case] buffer: &str,
    ) {
        let mut editor = Editor::default();
        let mut menu = help_menu(&mut editor);
        menu.example_index = example;
        menu.replace_in_buffer(&mut editor);
        assert_eq!(editor.get_buffer(), buffer);
    }

    /// Right scrolls the description until its last line is the last shown
    /// row, Left scrolls back and stops at the top.
    #[test]
    fn left_and_right_scroll_the_description_within_its_lines() {
        let mut editor = Editor::default();
        let mut menu = DescriptionMenu::default().with_description_rows(2);
        send(&mut menu, &mut editor, MenuEvent::Activate(false));

        let scroll = |menu: &mut DescriptionMenu, editor: &mut Editor, event: fn() -> MenuEvent| {
            [(); 3].map(|_| {
                send(menu, editor, event());
                menu.create_description_string(false)
            })
        };
        assert_eq!(
            scroll(&mut menu, &mut editor, || MenuEvent::MoveRight),
            [
                "in the\ncurrent",
                "current\ndirectory",
                "current\ndirectory"
            ]
        );
        assert_eq!(
            scroll(&mut menu, &mut editor, || MenuEvent::MoveLeft),
            [
                "in the\ncurrent",
                "List files\nin the",
                "List files\nin the"
            ]
        );
    }

    #[test]
    fn renders_entries_description_and_examples_without_color() {
        let mut editor = Editor::default();
        let mut menu = help_menu(&mut editor);
        assert_eq!(
            menu.menu_string(100, false),
            ">LS   cd    \n\
             List files\nin the\ncurrent\ndirectory\
             \n\nExamples:\n  ls -a\n  ls -l\n"
        );

        send(&mut menu, &mut editor, MenuEvent::NextElement);
        assert_eq!(
            menu.menu_string(100, false),
            "ls    >CD   \nChange directory\n\nExamples:\n  cd ~\n"
        );
    }

    /// Every line of a multi-line example is indented like its first, and a
    /// chosen one is styled line by line.
    #[test]
    fn multi_line_examples_keep_their_indent() {
        let mut menu = DescriptionMenu {
            show_examples: true,
            examples: vec!["if true {\n  1\r\n}".into(), "ls".into()],
            ..Default::default()
        };
        assert_eq!(
            menu.create_example_string(false),
            "\n\nExamples:\n  if true {\n    1\n  }\n  ls\n"
        );

        menu.example_index = Some(0);
        let selected = menu.settings.color.selected_text_style.prefix();
        assert_eq!(
            menu.create_example_string(false),
            format!(
                "\n\nExamples:\n  {selected}if true {{{RESET}\n  {selected}  1{RESET}\n  {selected}}}{RESET}\n  ls\n"
            )
        );
    }

    #[test]
    fn renders_the_chosen_example_and_entries_in_their_styles() {
        let mut editor = Editor::default();
        let mut menu = help_menu(&mut editor);
        send(&mut menu, &mut editor, MenuEvent::MoveDown);

        let color = &menu.settings.color;
        let (selected, text, description) = (
            color.selected_text_style.prefix(),
            color.text_style.prefix(),
            color.description_style.prefix(),
        );
        assert_eq!(
            menu.menu_string(100, true),
            format!(
                "{selected}ls{RESET}    {text}cd{RESET}    \n\
                 {description}List files\nin the\ncurrent\ndirectory{RESET}\
                 {description}\n\nExamples:\n{RESET}  {selected}ls -a{RESET}\n  ls -l\n"
            )
        );
    }

    #[rstest]
    #[case::plain(false, "TYPE TO START SEARCH".to_string())]
    #[case::colored(true, format!(
        "{}TYPE TO START SEARCH{RESET}",
        MenuSettings::default().color.selected_text_style.prefix()
    ))]
    fn empty_menu_asks_for_input(#[case] use_ansi_coloring: bool, #[case] msg: String) {
        let menu = DescriptionMenu::default();
        assert_eq!(menu.menu_string(10, use_ansi_coloring), msg);
    }

    /// The first entry is selected on activation, so its examples show
    /// right away, and none chosen in an earlier session stays chosen.
    #[test]
    fn activation_loads_the_first_entry_examples() {
        let mut menu = DescriptionMenu {
            examples: vec!["stale".to_string()],
            example_index: Some(0),
            ..Default::default()
        };

        setup_menu(
            &mut menu,
            &mut Editor::default(),
            &mut ExampleCompleter,
            (100, 100),
        );

        assert_eq!(menu.examples, ["alpha example"]);
        assert_eq!(menu.example_index, None);
    }

    /// Hands out its answers in order, like a completer working in the
    /// background does over several requests.
    struct Answers(std::collections::VecDeque<crate::CompletionResult>);

    impl Completer for Answers {
        fn complete(&mut self, _line: &str, _pos: usize) -> crate::CompletionResult {
            self.0.pop_front().expect("an answer per request")
        }
    }

    fn with_examples(values: &[&str]) -> Vec<Suggestion> {
        values
            .iter()
            .map(|value| Suggestion {
                value: value.to_string(),
                extra: Some(vec![format!("{value} example")]),
                ..Default::default()
            })
            .collect()
    }

    /// The engine hands a finished background completion to `update_values`
    /// without an event, so the examples have to follow the values there.
    #[test]
    fn values_arriving_after_activation_bring_their_examples() {
        let mut menu = DescriptionMenu::default();
        let mut editor = Editor::default();
        let mut completer = Answers(
            [
                crate::CompletionResult::Pending,
                crate::CompletionResult::fresh(with_examples(&["alpha", "beta"])),
            ]
            .into(),
        );
        setup_menu(&mut menu, &mut editor, &mut completer, (100, 100));
        assert!(menu.examples.is_empty());

        menu.update_values(&mut editor, &mut completer);

        assert_eq!(menu.examples, ["alpha example"]);
    }

    /// Such values also need columns and rows of their own size: the paint
    /// before them measured an empty menu.
    #[test]
    fn values_arriving_after_activation_are_laid_out_like_any_other() {
        let mut values = with_examples(&["a_really_long_suggestion_value_one", "short"]);
        values[0].extra = Some((0..6).map(|n| format!("example {n}")).collect());
        let fresh = crate::CompletionResult::fresh(values);
        let layout = |answers: Vec<crate::CompletionResult>| {
            let late = answers.len() > 1;
            let mut menu = DescriptionMenu::default();
            let mut editor = Editor::default();
            let mut completer = Answers(answers.into());
            let size = (80, 15);
            setup_menu(&mut menu, &mut editor, &mut completer, size);
            if late {
                menu.update_values(&mut editor, &mut completer);
                let mut painter = Painter::new(W::sink());
                painter.handle_resize(size.0, size.1);
                menu.update_working_details(&mut editor, &mut completer, &painter);
            }
            let details = &menu.working_details;
            (
                details.col_width,
                details.columns,
                details.description_rows,
                menu.show_examples,
            )
        };

        assert_eq!(
            layout(vec![crate::CompletionResult::Pending, fresh.clone()]),
            layout(vec![fresh]),
        );
    }

    /// An example chosen among stale values belongs to an entry the fresh
    /// values may not have, so Enter must not insert it.
    #[test]
    fn fresh_values_drop_the_example_chosen_among_stale_ones() {
        let mut menu = DescriptionMenu::default();
        let mut editor = Editor::default();
        let mut completer = Answers(
            [
                crate::CompletionResult::stale_or_pending(
                    with_examples(&["old"]).into(),
                    crate::CompletionOrigin::default(),
                ),
                crate::CompletionResult::fresh(with_examples(&["alpha", "beta"])),
            ]
            .into(),
        );
        setup_menu(&mut menu, &mut editor, &mut completer, (100, 100));
        assert_eq!(menu.examples, ["old example"]);
        menu.example_index = Some(0);

        menu.update_values(&mut editor, &mut completer);

        assert_eq!(menu.examples, ["alpha example"]);
        assert_eq!(menu.example_index, None);
    }
}
