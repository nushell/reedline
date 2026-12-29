use {
    super::{Menu, MenuBuilder, MenuEvent, MenuSettings},
    crate::utils::selection::{parse_selection_char, Place, Selection},
    crate::{
        core_editor::Editor,
        menu_functions::{
            escape_suggestions, replace_in_buffer, resolve_completer_input, CompletionPhase,
        },
        painting::{estimate_single_line_wraps, Painter},
        Completer, Suggestion, Suggestions,
    },
    nu_ansi_term::ansi::RESET,
    std::{fmt::Write, iter::Sum},
    unicode_width::UnicodeWidthStr,
};

const SELECTION_CHAR: char = '!';

/// Controls where the description is rendered relative to the completion value
/// in a [`ListMenu`] row.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub enum DescriptionPosition {
    /// Description is shown **before** the value, wrapped in parentheses:
    /// `(description) value`  — the original behaviour.
    #[default]
    Before,
    /// Description is shown **after** the value with a leading space:
    /// `value description`
    After,
}

struct Page {
    size: usize,
    full: bool,
}

impl<'a> Sum<&'a Page> for Page {
    fn sum<I>(iter: I) -> Page
    where
        I: Iterator<Item = &'a Page>,
    {
        iter.fold(
            Page {
                size: 0,
                full: false,
            },
            |acc, menu| Page {
                size: acc.size + menu.size,
                full: acc.full || menu.full,
            },
        )
    }
}

/// Struct to store the menu style
/// Context menu definition
pub struct ListMenu {
    /// Menu settings
    settings: MenuSettings,
    /// Number of records pulled until page is full
    page_size: usize,
    /// Menu active status
    active: bool,
    /// Whether this activation has received its first final answer.
    phase: CompletionPhase,
    /// Whether the rows shown still are those of the line before the last edit
    /// or activation, whose own answer is not in yet.
    rows_outdated: bool,
    /// Cached values collected when querying the completer.
    /// When collecting chronological values, the menu only caches at least
    /// page_size records.
    /// When performing a query to the completer, the cached values will
    /// be the result from such query.
    values: Suggestions,
    /// row position in the menu. Starts from 0
    row_position: u16,
    /// Max size of the suggestions when querying without a search buffer
    query_size: Option<usize>,
    /// Max number of lines that are shown with large suggestions entries
    max_lines: u16,
    /// Multiline marker
    multiline_marker: String,
    /// Registry of the number of entries per page that have been displayed
    pages: Vec<Page>,
    /// Page index
    page: usize,
    /// Event sent to the menu
    event: Option<MenuEvent>,
    /// String collected after the menu is activated
    input: Option<String>,
    /// Controls where the description is rendered relative to the completion value
    description_position: DescriptionPosition,
}

impl Default for ListMenu {
    fn default() -> Self {
        Self {
            settings: MenuSettings::default()
                .with_name("search_menu")
                .with_marker("? ")
                .with_only_buffer_difference(true),
            page_size: 10,
            active: false,
            phase: CompletionPhase::default(),
            rows_outdated: false,
            values: Suggestions::default(),
            row_position: 0,
            page: 0,
            query_size: None,
            max_lines: 5,
            multiline_marker: ":::".to_string(),
            pages: Vec::new(),
            event: None,
            input: None,
            description_position: DescriptionPosition::default(),
        }
    }
}

// Menu configuration functions
impl MenuBuilder for ListMenu {
    fn settings_mut(&mut self) -> &mut MenuSettings {
        &mut self.settings
    }
}

// Menu configuration functions
impl ListMenu {
    /// Menu builder with new page size
    #[must_use]
    pub fn with_page_size(mut self, page_size: usize) -> Self {
        self.page_size = page_size;
        self
    }

    /// Menu builder with max entry lines
    #[must_use]
    pub fn with_max_entry_lines(mut self, max_lines: u16) -> Self {
        self.max_lines = max_lines;
        self
    }

    /// Menu builder to set where descriptions are rendered relative to the
    /// completion value. Defaults to [`DescriptionPosition::Before`] for
    /// backwards compatibility.
    #[must_use]
    pub fn with_description_position(mut self, position: DescriptionPosition) -> Self {
        self.description_position = position;
        self
    }
}

// Menu functionality
impl ListMenu {
    fn update_row_pos(&mut self, new_pos: Option<usize>) {
        if let (Some(row), Some(page)) = (new_pos, self.pages.get(self.page)) {
            let values_before_page = self.pages.iter().take(self.page).sum::<Page>().size;
            let row = row.saturating_sub(values_before_page);
            if row < page.size {
                self.row_position = row as u16;
            }
        }
    }

    /// The number of rows an entry from the menu can take considering wrapping
    fn number_of_lines(&self, entry: &str, terminal_columns: u16) -> u16 {
        number_of_lines(entry, self.max_lines as usize, terminal_columns)
    }

    fn total_values(&self) -> usize {
        self.query_size.unwrap_or(self.values.len())
    }

    fn values_until_current_page(&self) -> usize {
        self.pages.iter().take(self.page + 1).sum::<Page>().size
    }

    fn set_actual_page_size(&mut self, printable_entries: usize) {
        if let Some(page) = self.pages.get_mut(self.page) {
            page.full = page.size > printable_entries || page.full;
            page.size = printable_entries;
        }
    }

    /// Menu index based on column and row position
    fn index(&self) -> usize {
        self.row_position as usize
    }

    /// Get selected value from the menu
    fn get_value(&self) -> Option<Suggestion> {
        self.get_values().get(self.index()).cloned()
    }

    fn printable_entries(&self, painter: &Painter) -> usize {
        // The number 2 comes from the prompt line and the banner printed at the bottom
        // of the menu. A status line takes its rows between the prompt and the menu.
        let available_lines = painter
            .screen_height()
            .saturating_sub(2)
            .saturating_sub(painter.reserved_status_rows());
        let (printable_entries, _) =
            self.get_values()
                .iter()
                .fold(
                    (0, Some(0)),
                    |(lines, total_lines), suggestion| match total_lines {
                        None => (lines, None),
                        Some(total_lines) => {
                            let new_total_lines = total_lines
                                + self.number_of_lines(
                                    suggestion.display_value(),
                                    //  to account for the index and the indicator e.g. 0: XXXX
                                    painter.screen_width().saturating_sub(
                                        self.indicator().width() as u16 + count_digits(lines),
                                    ),
                                );

                            if new_total_lines < available_lines {
                                (lines + 1, Some(new_total_lines))
                            } else {
                                (lines, None)
                            }
                        }
                    },
                );

        printable_entries
    }

    fn no_page_msg(&self, use_ansi_coloring: bool) -> String {
        let msg = "PAGE NOT FOUND";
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

    fn banner_message(&self, full: bool, use_ansi_coloring: bool) -> String {
        let values_until = self.values_until_current_page().saturating_sub(1);
        let value_before = if self.values.is_empty() || self.page == 0 {
            0
        } else {
            let page_size = self.pages.get(self.page).map(|page| page.size).unwrap_or(0);
            values_until.saturating_sub(page_size) + 1
        };

        let full_page = if full { "[FULL]" } else { "" };
        let status_bar = format!(
            "Page {}: records {} - {}  total: {}  {}",
            self.page + 1,
            value_before,
            values_until,
            self.total_values(),
            full_page,
        );

        if use_ansi_coloring {
            format!(
                "{}{}{}",
                self.settings.color.selected_text_style.prefix(),
                status_bar,
                RESET,
            )
        } else {
            status_bar
        }
    }

    /// End of line for menu
    fn end_of_line() -> &'static str {
        "\n"
    }

    /// Text style for menu
    fn text_style(&self, index: usize) -> String {
        if self.settings.selection_shown && index == self.index() {
            self.settings.color.selected_text_style.prefix().to_string()
        } else {
            self.settings.color.text_style.prefix().to_string()
        }
    }

    fn description_text(&self, description: Option<&str>, use_ansi_coloring: bool) -> String {
        description.map_or_else(String::new, |desc| match self.description_position {
            DescriptionPosition::Before => {
                // Before keeps the historical `(description) value` shape; After intentionally
                // leaves the description unwrapped as `value description`.
                if use_ansi_coloring {
                    format!(
                        "{}({}){} ",
                        self.settings.color.description_style.prefix(),
                        desc,
                        RESET,
                    )
                } else {
                    format!("({desc}) ")
                }
            }
            DescriptionPosition::After => {
                if use_ansi_coloring {
                    format!(
                        " {}{}{}",
                        self.settings.color.description_style.prefix(),
                        desc,
                        RESET
                    )
                } else {
                    format!(" {desc}")
                }
            }
        })
    }

    /// Creates default string that represents one line from a menu
    fn create_string(
        &self,
        line: &str,
        description: Option<&str>,
        index: usize,
        row_number: &str,
        use_ansi_coloring: bool,
    ) -> String {
        let description = self.description_text(description, use_ansi_coloring);
        let value = if use_ansi_coloring {
            format!("{}{}{}", self.text_style(index), line, RESET)
        } else if self.settings.selection_shown && index == self.index() {
            format!(">{}", line.to_uppercase())
        } else {
            line.to_string()
        };
        let line = match self.description_position {
            DescriptionPosition::Before => format!("{description}{value}"),
            DescriptionPosition::After => format!("{value}{description}"),
        };

        format!("{}{}{}", row_number, line, Self::end_of_line())
    }
}

/// The row a marker picks by its number. The `-` of `!-2` says nothing here: the list has the
/// newest entry first. A marker without a place (`!!`, `!$`, `!git`) picks none.
fn picked_row(parsed: &Selection) -> Option<usize> {
    let (_, pick) = parsed.marked?;
    pick.place().map(|place| match place {
        Place::Numbered(row) | Place::FromLast(row) => row,
    })
}

impl Menu for ListMenu {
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

    /// There is no use for quick complete for the menu
    fn can_quick_complete(&self) -> bool {
        false
    }

    /// The menu should not try to auto complete to avoid comparing
    /// all registered values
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
        // The previous rows and pagination belong to a different activation.
        self.values = Suggestions::default();
        self.query_size = None;
        self.reset_position();
        self.phase.on_activate();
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

    /// Collecting the value from the completer to be shown in the menu
    fn reset_position(&mut self) {
        self.page = 0;
        self.row_position = 0;
        self.pages = Vec::new();
    }

    fn update_values(&mut self, editor: &mut Editor, completer: &mut dyn Completer) {
        let (input, pos) = resolve_completer_input(editor, &mut self.input, &self.settings);
        let parsed = parse_selection_char(&input, SELECTION_CHAR);
        self.update_row_pos(picked_row(&parsed));

        // If there are no row selector and the menu has an Edit event, this clears
        // the position together with the pages vector
        if parsed.marked.is_none() && matches!(self.event, Some(MenuEvent::Edit(_))) {
            self.reset_position();
        }

        // A page carries rows and a total but loses the completion status. Only
        // use that shortcut after a fresh result has established the first page.
        if parsed.remainder.is_empty() && !self.results_are_provisional() {
            if let Some(page) = self.pages.get(self.page) {
                let skip = self
                    .pages
                    .iter()
                    .take(self.page)
                    .map(|page| page.size)
                    .sum();
                let (total, rows) = completer.paged_completions(&input, pos, skip, page.size);
                self.query_size = Some(total);
                self.values = escape_suggestions(rows);
                return;
            }
        }

        let result = completer.complete(&input, pos);
        self.phase.note(&result);
        // Turning a page asks for the same line again, and outdates no rows.
        let new_line = matches!(
            self.event,
            Some(MenuEvent::Activate(_) | MenuEvent::Edit(_))
        );
        let answered = !self.results_are_provisional();
        let replaces_outdated = answered && self.rows_outdated;
        self.rows_outdated = !answered && (self.rows_outdated || new_line);
        // A stale answer belongs to another line. Only an already open menu can reuse it.
        if self.is_awaiting_first_answer() {
            return;
        }
        // A pending answer leaves the current suggestions in place.
        if let Some(mut values) = result.into_shared() {
            // The pages and the selection were made for the rows these replace.
            if replaces_outdated {
                self.reset_position();
            }
            self.query_size = None;
            // Keep only the first page of an unfiltered list, even for a long history.
            if parsed.remainder.is_empty() && values.len() > self.page_size {
                self.query_size = Some(values.len());
                values = values[..self.page_size].into();
            }
            self.values = escape_suggestions(values);
        }
    }

    fn results_are_provisional(&self) -> bool {
        self.phase.provisional()
    }

    fn is_awaiting_first_answer(&self) -> bool {
        self.phase.awaiting_first_answer()
    }

    /// Gets values from cached values that will be displayed in the menu
    fn get_values(&self) -> &[Suggestion] {
        if self.query_size.is_some() {
            // When there is a size value it means that only a chunk of the
            // chronological data from the database was collected
            &self.values
        } else {
            // If no record then it means that the values hold the result
            // from the query to the database. This slice can be used to get the
            // data that will be shown in the menu
            if self.values.is_empty() {
                return &self.values;
            }

            let start = self.pages.iter().take(self.page).sum::<Page>().size;

            let end: usize = if self.page >= self.pages.len() {
                self.page_size + start
            } else {
                self.pages.iter().take(self.page + 1).sum::<Page>().size
            };

            let end = end.min(self.total_values());
            self.values.get(start..end).unwrap_or(&[])
        }
    }

    fn selection_at(
        &self,
        _column: u16,
        menu_row: u16,
        terminal_columns: u16,
        _available_lines: u16,
    ) -> Option<usize> {
        if self.get_values().is_empty() {
            return None;
        }

        let page = self.pages.get(self.page)?;
        let entries_before_page: usize = self.pages.iter().take(self.page).map(|i| i.size).sum();
        let mut entry_row = 0;

        for (index, suggestion) in self.get_values().iter().take(page.size).enumerate() {
            let prefix_width = count_digits(entries_before_page + index) + 2;
            let width = terminal_columns.saturating_sub(prefix_width);
            let height = self.number_of_lines(suggestion.display_value(), width);

            if menu_row >= entry_row && menu_row < entry_row + height {
                return Some(index);
            }

            entry_row += height;
        }

        None
    }

    fn set_selection(&mut self, index: usize) {
        if index >= self.get_values().len() {
            return;
        }

        self.row_position = index as u16;
    }

    /// The buffer gets cleared with the actual value
    fn replace_in_buffer(&self, editor: &mut Editor) {
        replace_in_buffer(self.get_value(), editor, self.settings.output_mode);
    }

    fn update_working_details(
        &mut self,
        editor: &mut Editor,
        completer: &mut dyn Completer,
        painter: &Painter,
    ) {
        if let Some(event) = self.event.clone() {
            match event {
                MenuEvent::Deactivate => {}
                MenuEvent::Activate(_) | MenuEvent::Edit(_) => {
                    self.update_values(editor, completer);
                }
                MenuEvent::NextElement | MenuEvent::MoveDown | MenuEvent::MoveRight => {
                    let new_pos = self.row_position + 1;

                    if let Some(page) = self.pages.get(self.page) {
                        if new_pos >= page.size as u16 {
                            let page_before = self.page;
                            self.event = Some(MenuEvent::NextPage);
                            self.update_working_details(editor, completer, painter);

                            // A page that grew instead of turning holds the
                            // next entry now, so select it.
                            let grown = self.page == page_before
                                && self
                                    .pages
                                    .get(self.page)
                                    .is_some_and(|page| (new_pos as usize) < page.size);
                            if grown {
                                self.row_position = new_pos;
                            }
                        } else {
                            self.row_position = new_pos;
                        }
                    }
                }
                MenuEvent::PreviousElement | MenuEvent::MoveUp | MenuEvent::MoveLeft => {
                    if let Some(new_pos) = self.row_position.checked_sub(1) {
                        self.row_position = new_pos;
                    } else {
                        let page = if let Some(page) = self.page.checked_sub(1) {
                            self.pages.get(page)
                        } else {
                            self.pages.get(self.pages.len().saturating_sub(1))
                        };

                        if let Some(page) = page {
                            self.row_position = page.size.saturating_sub(1) as u16;
                        }

                        self.event = Some(MenuEvent::PreviousPage);
                        self.update_working_details(editor, completer, painter);
                    }
                }
                MenuEvent::NextPage => {
                    let page_before = self.page;
                    let size_before = self.pages.get(self.page).map(|page| page.size);
                    if self.values_until_current_page() <= self.total_values().saturating_sub(1) {
                        if let Some(page) = self.pages.get_mut(self.page) {
                            if page.full {
                                self.row_position = 0;
                                self.page += 1;
                                if self.page >= self.pages.len() {
                                    self.pages.push(Page {
                                        size: self.page_size,
                                        full: false,
                                    });
                                }
                            } else {
                                page.size += self.page_size;
                            }
                        }

                        self.update_values(editor, completer);
                        self.set_actual_page_size(self.printable_entries(painter));

                        // Growing a page the screen has no room for only
                        // finds out that it is full, so turn it after all.
                        let filled_up = self.page == page_before
                            && self
                                .pages
                                .get(self.page)
                                .is_some_and(|page| page.full && Some(page.size) <= size_before);
                        if filled_up {
                            self.event = Some(MenuEvent::NextPage);
                            self.update_working_details(editor, completer, painter);
                        }
                    } else {
                        self.row_position = 0;
                        self.page = 0;
                        self.update_values(editor, completer);
                    }
                }
                MenuEvent::PreviousPage => {
                    match self.page.checked_sub(1) {
                        Some(page_num) => self.page = page_num,
                        None => self.page = self.pages.len().saturating_sub(1),
                    }
                    self.update_values(editor, completer);
                }
            }

            self.event = None;
        }

        // A background answer can arrive between repaints without a new menu event.
        // An empty page would limit every later fetch to zero rows.
        if self.pages.is_empty() && self.is_visible() {
            let size = self.printable_entries(painter);
            if size > 0 {
                self.pages.push(Page { size, full: false });
                // A row picked with `!n` before there was a page to find it on.
                let (input, _) = resolve_completer_input(editor, &mut self.input, &self.settings);
                self.update_row_pos(picked_row(&parse_selection_char(&input, SELECTION_CHAR)));
            }
        }
    }

    /// Calculates the real required lines for the menu considering how many lines
    /// wrap the terminal and if an entry is larger than the remaining lines
    fn menu_required_lines(&self, terminal_columns: u16) -> u16 {
        let mut entry_index = 0;
        self.get_values().iter().fold(0, |total_lines, suggestion| {
            //  to account for the the index and the indicator e.g. 0: XXXX
            let ret = total_lines
                + self.number_of_lines(
                    suggestion.display_value(),
                    terminal_columns.saturating_sub(
                        self.indicator().width() as u16 + count_digits(entry_index),
                    ),
                );
            entry_index += 1;
            ret
        }) + 1
    }

    /// Creates the menu representation as a string which will be painted by the painter
    fn menu_string(&self, _available_lines: u16, use_ansi_coloring: bool) -> String {
        let values_before_page = self.pages.iter().take(self.page).sum::<Page>().size;
        match self.pages.get(self.page) {
            Some(page) => {
                let lines_string = self
                    .get_values()
                    .iter()
                    .take(page.size)
                    .enumerate()
                    .map(|(index, suggestion)| {
                        // Final string with colors
                        let line = suggestion.display_value();
                        let line = if line.lines().count() > self.max_lines as usize {
                            let lines = line.lines().take(self.max_lines as usize).fold(
                                String::new(),
                                |mut out_string, string| {
                                    let _ =
                                        write!(out_string, "{}\n{}", string, self.multiline_marker);
                                    out_string
                                },
                            );

                            lines + "..."
                        } else {
                            line.replace('\n', &format!("\n{}", self.multiline_marker))
                        };

                        let row_number = format!("{}: ", index + values_before_page);

                        self.create_string(
                            &line,
                            suggestion.description.as_deref(),
                            index,
                            &row_number,
                            use_ansi_coloring,
                        )
                    })
                    .collect::<String>();

                format!(
                    "{}{}",
                    lines_string,
                    self.banner_message(page.full, use_ansi_coloring)
                )
            }
            // A fresh empty answer still has a status line, but no page to cache.
            None if self.is_visible() => self.banner_message(false, use_ansi_coloring),
            None => self.no_page_msg(use_ansi_coloring),
        }
    }

    /// Minimum rows that should be displayed by the menu
    fn min_rows(&self) -> u16 {
        self.max_lines + 1
    }
}

fn number_of_lines(entry: &str, max_lines: usize, terminal_columns: u16) -> u16 {
    let lines = if entry.contains('\n') {
        let total_lines = entry.lines().count();
        let printable_lines = if total_lines > max_lines {
            // The extra one is there because when printing a large entry and extra line
            // is added with ...
            max_lines + 1
        } else {
            total_lines
        };

        let wrap_lines = entry.lines().take(max_lines).fold(0, |acc, line| {
            acc + estimate_single_line_wraps(line, terminal_columns)
        });

        (printable_lines + wrap_lines) as u16
    } else {
        1 + estimate_single_line_wraps(entry, terminal_columns) as u16
    };

    lines
}

fn count_digits(mut n: usize) -> u16 {
    // count the digits in the number
    if n == 0 {
        return 1;
    }
    let mut count = 0;
    while n > 0 {
        n /= 10;
        count += 1;
    }
    count
}

#[cfg(test)]
mod tests {
    use crate::{painting::W, CompletionResult, InputMode, Span, UndoBehavior};

    use super::*;
    use rstest::rstest;

    // A status line takes its rows between the prompt and the menu, so the
    // menu fits fewer entries on the screen.
    #[test]
    fn printable_entries_leave_the_status_rows_free() {
        let menu = ListMenu {
            query_size: Some(5),
            values: (0..5)
                .map(|index| Suggestion {
                    value: format!("v{index}"),
                    ..Default::default()
                })
                .collect::<Vec<_>>()
                .into(),
            ..ListMenu::default()
        };
        let mut painter = Painter::new(W::sink());
        painter.handle_resize(20, 6);
        let without = menu.printable_entries(&painter);

        painter.reserve_status_rows(1, 1);

        assert_eq!(menu.printable_entries(&painter), without - 1);
    }

    // A marker names a row by its number alone, whether or not it has a `-`, and
    // one the page does not have, or that says no number, leaves the row.
    #[rstest]
    #[case::a_number("!2", 2)]
    #[case::with_a_dash("!-2", 2)]
    #[case::past_the_page("!9", 1)]
    #[case::past_any_number("!99999999999999999999999", 1)]
    #[cfg_attr(feature = "bashisms", case::no_number("!!", 1))]
    fn a_marker_picks_the_row_it_numbers(#[case] line: &str, #[case] row: u16) {
        let mut menu = ListMenu {
            pages: vec![Page {
                size: 4,
                full: true,
            }],
            row_position: 1,
            // Opened on an empty line.
            input: Some(String::new()),
            ..ListMenu::default()
        };
        let mut editor = Editor::default();
        editor.set_buffer(line.into(), UndoBehavior::CreateUndoPoint);
        let mut completer = crate::DefaultCompleter::new(vec![]);

        menu.update_values(&mut editor, &mut completer);

        assert_eq!(menu.row_position, row);
    }

    #[test]
    fn number_of_lines_test() {
        let input = "let a: another:\nsomething\nanother";
        let res = number_of_lines(input, 5, 30);

        // There is an extra line showing ...
        assert_eq!(res, 3);
    }

    #[test]
    fn number_one_line_test() {
        let input = "let a: another";
        let res = number_of_lines(input, 5, 30);

        assert_eq!(res, 1);
    }

    #[test]
    fn lines_with_wrap_test() {
        let input = "let a= an1other ver2y large l3ine what 4should wr5ap";
        let res = number_of_lines(input, 5, 10);

        assert_eq!(res, 6);
    }

    #[test]
    fn number_of_max_lines_test() {
        let input = "let a\n: ano\nther:\nsomething\nanother\nmore\nanother\nasdf\nasdfa\n3123";
        let res = number_of_lines(input, 3, 30);

        // There is an extra line showing ...
        assert_eq!(res, 4);
    }

    #[test]
    fn description_before_resets_style_before_value() {
        let menu = ListMenu::default();

        assert_eq!(
            menu.create_string("value", Some("desc"), 1, "", true),
            format!(
                "{}(desc){} {}value{}\n",
                menu.settings.color.description_style.prefix(),
                RESET,
                menu.text_style(1),
                RESET,
            )
        );
    }

    #[test]
    fn description_after_resets_style_after_value() {
        let menu = ListMenu::default().with_description_position(DescriptionPosition::After);

        assert_eq!(
            menu.create_string("value", Some("desc"), 1, "", true),
            format!(
                "{}value{} {}desc{}\n",
                menu.text_style(1),
                RESET,
                menu.settings.color.description_style.prefix(),
                RESET,
            )
        );
    }

    #[test]
    fn description_before_formats_without_ansi() {
        let menu = ListMenu::default();

        assert_eq!(
            menu.create_string("value", Some("desc"), 0, "", false),
            "(desc) >VALUE\n"
        );
    }

    #[test]
    fn description_after_formats_without_ansi() {
        let menu = ListMenu::default().with_description_position(DescriptionPosition::After);

        assert_eq!(
            menu.create_string("value", Some("desc"), 0, "", false),
            ">VALUE desc\n"
        );
    }

    /// Counts `complete` calls, which a menu `source` closure or an external
    /// completer feels as one evaluation each.
    #[derive(Default)]
    struct CountingCompleter {
        complete_calls: usize,
    }

    impl Completer for CountingCompleter {
        fn complete(&mut self, _line: &str, _pos: usize) -> CompletionResult {
            self.complete_calls += 1;
            CompletionResult::fresh(Vec::new())
        }
    }

    /// An empty query asks the completer once per refresh, on activation and
    /// on an edit alike (nushell/nushell#19134 ran it twice).
    #[test]
    fn empty_query_completes_once_per_refresh() {
        let mut menu = ListMenu::default();
        let mut editor = Editor::default();
        let mut completer = CountingCompleter::default();

        menu.menu_event(MenuEvent::Activate(false));
        menu.update_values(&mut editor, &mut completer);
        assert_eq!(completer.complete_calls, 1);
        assert!(menu.is_visible(), "an empty answer ends the wait");

        menu.menu_event(MenuEvent::Edit(false));
        menu.update_values(&mut editor, &mut completer);
        assert_eq!(completer.complete_calls, 2);
    }

    #[test]
    fn empty_first_page_can_fill_on_refresh() {
        let mut menu = ListMenu::default().with_page_size(2);
        let mut editor = Editor::default();
        let painter = setup_menu(
            &mut menu,
            &mut editor,
            &mut FakeCompleter::new(&[]),
            (80, 24),
        );
        assert!(menu.is_visible());
        assert!(menu.menu_string(24, false).contains("total: 0"));
        assert!(menu.pages.is_empty());

        let mut completer = FakeCompleter::new(&["a", "b", "c"]);
        menu.update_values(&mut editor, &mut completer);
        menu.update_working_details(&mut editor, &mut completer, &painter);
        assert_eq!(menu.get_values().len(), 2);
        assert_eq!(menu.total_values(), 3);
        assert!(menu.menu_string(24, false).contains("1: b"));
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
                    .map(|c| Suggestion {
                        value: c.to_string(),
                        span: Span { start: 0, end: pos },
                        ..Default::default()
                    })
                    .collect::<Vec<_>>(),
            )
        }
    }

    #[rstest]
    #[case::paged("")]
    #[case::search("search")]
    fn reopening_waits_for_fresh_rows(#[case] query: &str) {
        let mut menu = ListMenu::default().with_input_mode(InputMode::FullBuffer);
        let mut editor = Editor::default();
        editor.set_buffer(query.to_string(), UndoBehavior::CreateUndoPoint);
        let mut painter = Painter::new(W::sink());
        painter.handle_resize(80, 24);

        menu.menu_event(MenuEvent::Activate(false));
        assert!(menu.is_active());
        assert!(menu.is_awaiting_first_answer());
        assert!(!menu.is_visible());
        menu.update_working_details(&mut editor, &mut FakeCompleter::new(&["old"]), &painter);
        assert!(menu.is_visible());
        assert_eq!(menu.get_values()[0].value, "old");

        menu.menu_event(MenuEvent::Deactivate);
        menu.menu_event(MenuEvent::Activate(false));
        assert!(menu.get_values().is_empty());
        assert!(!menu.is_visible());

        // Navigation before the first repaint must leave the opening fetch queued.
        menu.menu_event(MenuEvent::NextElement);
        menu.update_working_details(&mut editor, &mut FakeCompleter::new(&["new"]), &painter);
        assert!(menu.is_visible());
        assert_eq!(menu.get_values().len(), 1);
        assert_eq!(menu.get_values()[0].value, "new");
    }

    #[rstest]
    #[case::pending(vec![])]
    #[case::stale(vec![Suggestion::default()])]
    fn delayed_first_answer_populates_the_page(#[case] fallback: Vec<Suggestion>) {
        struct Deferred(Suggestions);
        impl Completer for Deferred {
            fn complete(&mut self, _line: &str, _pos: usize) -> CompletionResult {
                CompletionResult::stale_or_pending(
                    self.0.clone(),
                    crate::CompletionOrigin::new("", 0),
                )
            }
        }

        let mut menu = ListMenu::default().with_input_mode(InputMode::FullBuffer);
        let mut editor = Editor::default();
        editor.set_buffer("f".into(), UndoBehavior::CreateUndoPoint);
        let painter = setup_menu(
            &mut menu,
            &mut editor,
            &mut Deferred(fallback.into()),
            (80, 24),
        );
        assert!(menu.results_are_provisional());
        assert!(!menu.is_visible());
        assert!(menu.get_values().is_empty());

        // The engine delivers a background result before repainting, without a new event.
        let mut completer = FakeCompleter::new(&["first", "fourth"]);
        menu.update_values(&mut editor, &mut completer);
        menu.update_working_details(&mut editor, &mut completer, &painter);
        assert!(menu.is_visible());
        assert!(!menu.results_are_provisional());
        assert_eq!(menu.get_values().len(), 2);
        assert!(menu.menu_string(24, false).contains("fourth"));
    }

    fn setup_menu(
        menu: &mut ListMenu,
        editor: &mut Editor,
        completer: &mut dyn Completer,
        terminal_size: (u16, u16),
    ) -> Painter {
        let mut painter = Painter::new(W::sink());
        painter.handle_resize(terminal_size.0, terminal_size.1);

        menu.menu_event(MenuEvent::Activate(false));
        menu.update_working_details(editor, completer, &painter);

        painter
    }

    #[test]
    fn menu_mouse_click_selection() {
        let mut menu = ListMenu::default().with_name("testmenu");
        let mut editor = Editor::default();
        let mut completer = FakeCompleter::new(&["a", "b\nb", "c\nc\nc", "d"]);

        setup_menu(&mut menu, &mut editor, &mut completer, (100, 100));

        assert_eq!(menu.selection_at(0, 0, 100, 100), Some(0));
        assert_eq!(menu.selection_at(0, 1, 100, 100), Some(1));
        assert_eq!(menu.selection_at(0, 2, 100, 100), Some(1));
        assert_eq!(menu.selection_at(0, 3, 100, 100), Some(2));
        assert_eq!(menu.selection_at(0, 4, 100, 100), Some(2));
        assert_eq!(menu.selection_at(0, 5, 100, 100), Some(2));
        assert_eq!(menu.selection_at(0, 6, 100, 100), Some(3));
        assert_eq!(menu.selection_at(0, 7, 100, 100), None);
    }

    #[test]
    fn menu_mouse_click_selection_incomplete_page() {
        let mut menu = ListMenu::default().with_page_size(2).with_name("testmenu");
        let mut editor = Editor::default();
        let mut completer = FakeCompleter::new(&["a", "b\nb", "c\nc\nc", "d"]);

        let painter = setup_menu(&mut menu, &mut editor, &mut completer, (100, 100));

        // Only the first two items are shown
        let page = menu.pages.get(menu.page).unwrap();
        assert_eq!(menu.selection_at(0, 0, 100, 100), Some(0));
        assert_eq!(menu.selection_at(0, 1, 100, 100), Some(1));
        assert_eq!(menu.selection_at(0, 2, 100, 100), Some(1));
        assert_eq!(menu.selection_at(0, 3, 100, 100), None);
        assert_eq!(menu.page, 0);
        assert_eq!(page.size, 2);

        // Select the last item, reveal the rest of the items
        for _ in 0..completer.completions.len() - 1 {
            menu.menu_event(MenuEvent::NextElement);
            menu.update_working_details(&mut editor, &mut completer, &painter);
        }

        let page = menu.pages.get(menu.page).unwrap();
        assert_eq!(menu.selection_at(0, 0, 100, 100), Some(0));
        assert_eq!(menu.selection_at(0, 1, 100, 100), Some(1));
        assert_eq!(menu.selection_at(0, 2, 100, 100), Some(1));
        assert_eq!(menu.selection_at(0, 3, 100, 100), Some(2));
        assert_eq!(menu.selection_at(0, 4, 100, 100), Some(2));
        assert_eq!(menu.selection_at(0, 5, 100, 100), Some(2));
        assert_eq!(menu.selection_at(0, 6, 100, 100), Some(3));
        assert_eq!(menu.selection_at(0, 7, 100, 100), None);
        assert_eq!(menu.page, 0);
        assert_eq!(page.size, 4);
    }

    /// Sends `event` on a 5-row terminal, where a page holds two entries,
    /// until the selection has moved `moves` times, and returns the selected
    /// value after each move. Counting moves rather than presses keeps the
    /// tests off the press that only finds out a page is full.
    fn walk(menu: &mut ListMenu, event: fn() -> MenuEvent, moves: usize) -> Vec<String> {
        let mut editor = Editor::default();
        let mut completer = FakeCompleter::new(&["a", "b", "c", "d", "e"]);
        let mut painter = Painter::new(W::sink());
        painter.handle_resize(40, 5);
        if menu.pages.is_empty() {
            menu.menu_event(MenuEvent::Activate(false));
            menu.update_working_details(&mut editor, &mut completer, &painter);
        }

        let mut last = menu.get_value().map(|s| s.value).unwrap_or_default();
        let mut seen: Vec<String> = Vec::new();
        for _ in 0..4 * moves {
            if seen.len() == moves {
                break;
            }
            menu.menu_event(event());
            menu.update_working_details(&mut editor, &mut completer, &painter);
            let value = menu.get_value().map(|s| s.value).unwrap_or_default();
            if value != last {
                seen.push(value.clone());
                last = value;
            }
        }
        seen
    }

    #[test]
    fn next_walks_every_page_in_order() {
        let mut menu = ListMenu::default().with_page_size(2);
        assert_eq!(
            walk(&mut menu, || MenuEvent::NextElement, 4),
            ["b", "c", "d", "e"]
        );
        assert!(menu
            .menu_string(5, false)
            .starts_with("4: >E\nPage 3: records 4 - 4  total: 5"));
    }

    #[test]
    fn previous_walks_back_and_wraps_to_the_last_page() {
        let mut menu = ListMenu::default().with_page_size(2);
        walk(&mut menu, || MenuEvent::NextElement, 4);
        assert_eq!(
            walk(&mut menu, || MenuEvent::PreviousElement, 6),
            ["d", "c", "b", "a", "e", "d"]
        );
        assert_eq!(
            menu.menu_string(5, false),
            "2: c\n3: >D\nPage 2: records 2 - 3  total: 5  [FULL]"
        );
    }

    #[rstest]
    #[case::continued("x\ny", 5, "0: >X\n:::Y\n")]
    #[case::cut_at_max_lines("x\ny\nz", 2, "0: >X\n:::Y\n:::...\n")]
    fn multiline_entries_continue_behind_the_marker(
        #[case] value: &str,
        #[case] max_lines: u16,
        #[case] entry: &str,
    ) {
        let mut menu = ListMenu::default().with_max_entry_lines(max_lines);
        setup_menu(
            &mut menu,
            &mut Editor::default(),
            &mut FakeCompleter::new(&[value]),
            (40, 20),
        );
        assert_eq!(
            menu.menu_string(20, false),
            format!("{entry}Page 1: records 0 - 0  total: 1  ")
        );
    }

    #[rstest]
    #[case::plain(false, "PAGE NOT FOUND".to_string())]
    #[case::colored(true, format!(
        "{}PAGE NOT FOUND{RESET}",
        MenuSettings::default().color.selected_text_style.prefix()
    ))]
    fn inactive_menu_has_no_page(#[case] use_ansi_coloring: bool, #[case] msg: String) {
        assert_eq!(ListMenu::default().menu_string(10, use_ansi_coloring), msg);
    }

    /// Selected value after each `event`, on a terminal `rows` high with
    /// pages of two entries over `a` to `e`.
    fn selections(rows: u16, event: fn() -> MenuEvent, presses: usize) -> Vec<String> {
        let mut menu = ListMenu::default().with_page_size(2);
        let mut editor = Editor::default();
        let mut completer = FakeCompleter::new(&["a", "b", "c", "d", "e"]);
        let painter = setup_menu(&mut menu, &mut editor, &mut completer, (40, rows));

        (0..presses)
            .map(|_| {
                menu.menu_event(event());
                menu.update_working_details(&mut editor, &mut completer, &painter);
                menu.get_value().map(|s| s.value).unwrap_or_default()
            })
            .collect()
    }

    /// Every press moves the selection, also the first one past the end of
    /// a page, whether the page then fills the screen or grows on it.
    #[rstest]
    #[case::page_fills_the_screen(5)]
    #[case::page_grows_on_the_screen(20)]
    fn every_next_press_moves_the_selection(#[case] rows: u16) {
        assert_eq!(
            selections(rows, || MenuEvent::NextElement, 5),
            ["b", "c", "d", "e", "a"]
        );
    }

    #[test]
    fn next_page_press_moves_to_the_next_page() {
        assert_eq!(selections(5, || MenuEvent::NextPage, 2), ["c", "e"]);
    }
}
