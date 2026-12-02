//! A completion menu drawn as one panel under the word being completed: a
//! list of the suggestions, each with its description, the selected one
//! marked, and the list scrolled to keep it in view.
//!
//! It is a [`Menu`] beside the other four, opted into by a host the same way,
//! and answered by the same [`Completer`]. A row is picked with the menu keys,
//! a click, or a row selector typed after the word: `!2` highlights the row
//! numbered 2, and taking it replaces the word and the selector.

use nu_ansi_term::{ansi::RESET, Style};
use unicode_width::UnicodeWidthStr;

use super::{
    menu_functions::{
        available_lines, get_match_indices, resolve_completer_input, style_suggestion,
        truncate_with_ansi, CompletionDisplay, CompletionPhase,
    },
    Menu, MenuBuilder, MenuEvent, MenuSettings,
};
use crate::{core_editor::Editor, painting::Painter, Completer, Suggestion, UndoBehavior};

/// The most rows the list takes unless told otherwise.
const DEFAULT_MAX_ROWS: u16 = 10;

/// The fewest columns of a description worth drawing; less would be an
/// ellipsis alone.
const MIN_DESCRIPTION: usize = 4;

/// Rows kept between the selection and the edge of the list's window, as far
/// as the list allows, so that what comes next is in view.
const SCROLLOFF: usize = 2;

/// A completion menu drawn as one list under the word being completed.
///
/// ```rust
/// use reedline::{MenuBuilder, PanelMenu, ReedlineMenu};
///
/// let menu = ReedlineMenu::EngineCompleter(Box::new(
///     PanelMenu::default()
///         .with_name("completion_menu")
///         .with_max_rows(8)
///         .with_numbers(true),
/// ));
/// ```
pub struct PanelMenu {
    settings: MenuSettings,
    active: bool,
    /// What the completer was asked with, kept for the next refresh.
    input: Option<String>,
    completions: CompletionDisplay,
    phase: CompletionPhase,
    /// The highlighted suggestion.
    selected: usize,
    /// The first suggestion of the rows drawn.
    offset: usize,
    /// Rows the list may take on this paint.
    rows: u16,
    max_rows: u16,
    /// Columns of the screen.
    width: u16,
    /// The screen column the cursor is on, which the list hangs from.
    cursor_column: u16,
    /// Whether each row shows its number, the one a row selector picks it by.
    numbered: bool,
    /// A row selector typed before the cursor: where it starts and its length.
    selector: Option<(usize, usize)>,
    event: Option<MenuEvent>,
}

impl Default for PanelMenu {
    fn default() -> Self {
        Self {
            settings: MenuSettings::default().with_name("panel_menu"),
            active: false,
            input: None,
            completions: CompletionDisplay::default(),
            phase: CompletionPhase::Unasked,
            selected: 0,
            offset: 0,
            rows: DEFAULT_MAX_ROWS,
            max_rows: DEFAULT_MAX_ROWS,
            width: 80,
            cursor_column: 0,
            numbered: false,
            selector: None,
            event: None,
        }
    }
}

impl MenuBuilder for PanelMenu {
    fn settings_mut(&mut self) -> &mut MenuSettings {
        &mut self.settings
    }
}

impl PanelMenu {
    /// The most rows the list takes; fewer when the screen has less room.
    #[must_use]
    pub fn with_max_rows(mut self, rows: u16) -> Self {
        self.max_rows = rows.max(1);
        self
    }

    /// Shows the number of each row before it, counted from 0: the number a
    /// row selector typed after the word picks it by. Selectors work without
    /// the numbers too.
    #[must_use]
    pub fn with_numbers(mut self, numbered: bool) -> Self {
        self.numbered = numbered;
        self
    }

    /// The window of rows drawn, kept around the selection.
    fn window(&self) -> std::ops::Range<usize> {
        let len = self.get_values().len();
        let rows = usize::from(self.rows.max(1)).min(len);
        self.offset..(self.offset + rows).min(len)
    }

    /// Moves the window so that the selection sits at least [`SCROLLOFF`]
    /// rows from either edge, as far as the list allows.
    fn follow_selection(&mut self) {
        let len = self.get_values().len();
        let rows = usize::from(self.rows.max(1)).min(len);
        if rows == 0 {
            self.offset = 0;
            return;
        }
        let margin = SCROLLOFF.min(rows.saturating_sub(1) / 2);
        let last_start = len - rows;
        if self.selected < self.offset + margin {
            self.offset = self.selected.saturating_sub(margin);
        } else if self.selected + margin >= self.offset + rows {
            self.offset = (self.selected + margin + 1).saturating_sub(rows);
        }
        self.offset = self.offset.min(last_start);
    }

    fn select(&mut self, index: usize) {
        if index < self.get_values().len() {
            self.selected = index;
            self.follow_selection();
        }
    }

    fn step(&mut self, steps: isize) {
        let len = self.get_values().len();
        if len == 0 {
            return;
        }
        let len = isize::try_from(len).unwrap_or(isize::MAX);
        let at = isize::try_from(self.selected).unwrap_or(0);
        self.select(usize::try_from((at + steps).rem_euclid(len)).unwrap_or(0));
    }

    fn page(&mut self, down: bool) {
        let last = self.get_values().len().saturating_sub(1);
        let rows = usize::from(self.rows.max(1));
        let to = if down {
            self.selected.saturating_add(rows).min(last)
        } else {
            self.selected.saturating_sub(rows)
        };
        self.select(to);
    }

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
            _ if self.get_values().is_empty() => {}
            MenuEvent::NextElement | MenuEvent::MoveDown | MenuEvent::MoveRight => self.step(1),
            MenuEvent::PreviousElement | MenuEvent::MoveUp | MenuEvent::MoveLeft => self.step(-1),
            MenuEvent::NextPage => self.page(true),
            MenuEvent::PreviousPage => self.page(false),
        }
    }

    /// The columns of the widest value drawn, at most half the screen.
    fn value_columns(&self) -> usize {
        let widest = self.get_values()[self.window()]
            .iter()
            .map(|item| item.display_value().width())
            .max()
            .unwrap_or(0);
        widest.min(usize::from(self.width) / 2).max(1)
    }

    /// One row of the list, for the item at `index`, `value_cols` wide in its
    /// value column, at most `room` columns in all.
    fn row(
        &self,
        index: usize,
        item: &Suggestion,
        value_cols: usize,
        digits: usize,
        room: usize,
        use_ansi_coloring: bool,
    ) -> String {
        let selected = index == self.selected;
        let mut row = String::from(if selected { "> " } else { "  " });
        let style = &self.settings.color;
        if self.numbered {
            let number = format!("{index:>digits$} ");
            row.push_str(&paint(
                use_ansi_coloring.then_some(style.description_style),
                &number,
            ));
        }
        let value = item.display_value();
        let shown = truncate_with_ansi(value, value_cols);
        if use_ansi_coloring {
            let indices = get_match_indices(
                &shown,
                &item.match_indices,
                &self.completions.shortest_base_string,
            );
            let (text, matched) = if selected {
                (&style.selected_text_style, &style.selected_match_style)
            } else {
                (
                    item.style.as_ref().unwrap_or(&style.text_style),
                    &style.match_style,
                )
            };
            row.push_str(&style_suggestion(&shown, &indices, text, matched, None));
            row.push_str(RESET);
        } else {
            row.push_str(&shown);
        }
        row.push_str(&" ".repeat(value_cols.saturating_sub(shown.width())));
        if let Some(description) = &item.description {
            let used = 2 + usize::from(self.numbered) * (digits + 1) + value_cols + 2;
            let left = room.saturating_sub(used);
            let description = one_line(description);
            if left >= MIN_DESCRIPTION && !description.is_empty() {
                row.push_str("  ");
                row.push_str(&paint(
                    use_ansi_coloring.then_some(style.description_style),
                    &truncate_with_ansi(&description, left),
                ));
            }
        }
        row
    }

    /// The column the list starts at: under the word being completed, moved
    /// left as far as it has to for `cols` columns to fit.
    fn indent(&self, cols: usize) -> usize {
        let word = self.completions.shortest_base_string.width();
        let anchor = usize::from(self.cursor_column).saturating_sub(word);
        anchor.min(usize::from(self.width).saturating_sub(cols + 1))
    }
}

impl Menu for PanelMenu {
    fn settings(&self) -> &MenuSettings {
        &self.settings
    }

    fn is_active(&self) -> bool {
        self.active
    }

    fn can_quick_complete(&self) -> bool {
        true
    }

    fn can_partially_complete(
        &mut self,
        values_updated: bool,
        editor: &mut Editor,
        completer: &mut dyn Completer,
    ) -> bool {
        if !values_updated {
            self.update_values(editor, completer);
        }
        if self.completions.common_prefix(editor) {
            self.update_values(editor, completer);
            true
        } else {
            false
        }
    }

    fn set_active(&mut self, active: bool) {
        self.active = active;
    }

    fn clear_input(&mut self) {
        self.input = None;
    }

    fn on_activate(&mut self) {
        self.completions = CompletionDisplay::default();
        self.phase.on_activate();
    }

    fn menu_event(&mut self, event: MenuEvent) {
        self.handle_menu_event(&event);
        self.event = Some(event);
    }

    fn reset_position(&mut self) {
        self.selected = 0;
        self.offset = 0;
    }

    fn update_values(&mut self, editor: &mut Editor, completer: &mut dyn Completer) {
        let (input, pos) = resolve_completer_input(editor, &mut self.input, &self.settings);
        // A row selector picks from the list as it is: the completer is asked
        // about the line without it, and the spans the answer carries are the
        // line's without it.
        let in_buffer = row_selector(editor.get_buffer(), editor.completion_point());
        let in_input = row_selector(&input, pos);
        let (Some(in_buffer), Some(in_input)) = (in_buffer, in_input) else {
            self.selector = None;
            let (result, base_ranges) = completer.complete_with_base_ranges(&input, pos);
            self.phase.note(&result);
            if let Some(completions) = CompletionDisplay::from_result(result, &base_ranges, editor)
            {
                self.completions = completions;
                self.reset_position();
            }
            return;
        };
        let cursor = editor.completion_point();
        self.selector = Some((in_buffer.start, cursor - in_buffer.start));
        let query = format!("{}{}", &input[..in_input.start], &input[pos..]);
        let (result, base_ranges) = completer.complete_with_base_ranges(&query, in_input.start);
        self.phase.note(&result);
        let buffer = editor.get_buffer();
        let mut stripped = Editor::default();
        stripped.edit_buffer(
            |line| {
                line.set_buffer(format!(
                    "{}{}",
                    &buffer[..in_buffer.start],
                    &buffer[cursor..]
                ));
                line.set_insertion_point(in_buffer.start);
            },
            UndoBehavior::CreateUndoPoint,
        );
        if let Some(completions) = CompletionDisplay::from_result(result, &base_ranges, &stripped) {
            self.completions = completions;
            self.reset_position();
        }
        if let Some(index) = in_input.index {
            self.select(index);
        }
    }

    fn update_working_details(
        &mut self,
        editor: &mut Editor,
        completer: &mut dyn Completer,
        painter: &Painter,
    ) {
        if let Some(event) = self.event.take() {
            self.apply_event(event, editor, completer);
        }
        self.width = painter.screen_width();
        self.rows = available_lines(painter, self.min_rows(), self.max_rows).max(1);
        self.follow_selection();
    }

    fn replace_in_buffer(&self, editor: &mut Editor) {
        // The selector goes with the word it picked for: the spans were made
        // for the line without it.
        if let Some((start, len)) = self.selector {
            let end = start + len;
            if editor
                .get_buffer()
                .get(start..end)
                .is_some_and(|text| text.starts_with('!'))
            {
                editor.edit_buffer(
                    |buffer| {
                        buffer.replace_range(start..end, "");
                        buffer.set_insertion_point(start);
                    },
                    UndoBehavior::CreateUndoPoint,
                );
            }
        }
        self.completions
            .accept(self.selected, editor, self.settings.output_mode);
    }

    fn menu_required_lines(&self, _terminal_columns: u16) -> u16 {
        let len = u16::try_from(self.get_values().len()).unwrap_or(u16::MAX);
        len.clamp(1, self.max_rows)
    }

    fn menu_string(&self, available_lines: u16, use_ansi_coloring: bool) -> String {
        let values = self.get_values();
        if values.is_empty() {
            return if self.phase.awaiting_results() {
                String::new()
            } else {
                paint(
                    use_ansi_coloring.then_some(self.settings.color.description_style),
                    "  no completions",
                )
            };
        }
        let window = self.window();
        let rows = usize::from(available_lines.max(1)).min(window.len());
        let window = window.start..window.start + rows;
        let digits = (values.len() - 1).to_string().len();
        let value_cols = self.value_columns();
        let room = usize::from(self.width).saturating_sub(1);
        let mut lines: Vec<String> = window
            .clone()
            .map(|index| {
                self.row(
                    index,
                    &values[index],
                    value_cols,
                    digits,
                    room,
                    use_ansi_coloring,
                )
            })
            .collect();
        let after = values.len() - window.end;
        if after > 0 {
            if let Some(last) = lines.last_mut() {
                last.push_str(&paint(
                    use_ansi_coloring.then_some(self.settings.color.description_style),
                    &format!(" +{after}"),
                ));
            }
        }
        let cols = lines
            .iter()
            .map(|line| strip_width(line))
            .max()
            .unwrap_or(0)
            .min(room);
        let indent = " ".repeat(self.indent(cols));
        lines
            .into_iter()
            .map(|line| {
                format!(
                    "{indent}{}",
                    truncate_with_ansi(&line, room.saturating_sub(indent.len()))
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn min_rows(&self) -> u16 {
        1
    }

    fn get_values(&self) -> &[Suggestion] {
        self.completions.suggestions()
    }

    fn results_are_provisional(&self) -> bool {
        self.phase.provisional()
    }

    fn is_awaiting_first_answer(&self) -> bool {
        self.phase.awaiting_first_answer()
    }

    fn set_cursor_pos(&mut self, pos: (u16, u16)) {
        self.cursor_column = pos.0;
    }

    fn selection_at(
        &self,
        _column: u16,
        menu_row: u16,
        _terminal_columns: u16,
        available_lines: u16,
    ) -> Option<usize> {
        let window = self.window();
        let row = usize::from(menu_row);
        (row < usize::from(available_lines.max(1)) && row < window.len())
            .then_some(window.start + row)
    }

    fn set_selection(&mut self, index: usize) {
        self.select(index);
    }
}

/// A row selector right before the cursor: `!`, then the digits of a row or
/// none yet.
struct RowSelector {
    /// Where the `!` is.
    start: usize,
    /// The row it names, once it names one.
    index: Option<usize>,
}

/// The row selector `line` has right before `cursor`, if any. A `!` after
/// another, as in `!!`, is a history designator.
fn row_selector(line: &str, cursor: usize) -> Option<RowSelector> {
    let before = line.get(..cursor)?;
    let digits = before.trim_end_matches(|c: char| c.is_ascii_digit());
    let start = digits.strip_suffix('!')?.len();
    if line[..start].ends_with('!') {
        return None;
    }
    let number = &before[start + 1..];
    let index = if number.is_empty() {
        None
    } else {
        Some(number.parse().ok()?)
    };
    Some(RowSelector { start, index })
}

/// `text` on one row: each line break, a `\r\n` included, as a space.
fn one_line(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains('\n') {
        std::borrow::Cow::Owned(text.replace("\r\n", " ").replace('\n', " "))
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

/// `text` in `style`, or bare without one.
fn paint(style: Option<Style>, text: &str) -> String {
    match style {
        Some(style) => style.paint(text).to_string(),
        None => text.to_owned(),
    }
}

/// Columns `text` takes, its SGR left out.
fn strip_width(text: &str) -> usize {
    crate::painting::strip_ansi(text).width()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CompletionResult, Span};
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    /// Answers the words starting with the one before the cursor, which they
    /// replace, each with a description.
    struct Words(&'static [&'static str]);

    impl Completer for Words {
        fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
            let before = &line[..pos];
            let start = before.rfind(' ').map_or(0, |space| space + 1);
            let word = &before[start..];
            CompletionResult::fresh(
                self.0
                    .iter()
                    .filter(|value| value.starts_with(word))
                    .map(|value| Suggestion {
                        value: (*value).to_string(),
                        description: Some(format!("about {value}")),
                        span: Span::new(start, pos),
                        ..Suggestion::default()
                    })
                    .collect::<Vec<_>>(),
            )
        }
    }

    const WORDS: &[&str] = &["alpha", "bravo", "charlie", "delta", "echo", "foxtrot"];

    fn editor_with(line: &str, cursor: usize) -> Editor {
        let mut editor = Editor::default();
        editor.edit_buffer(
            |buffer| {
                buffer.set_buffer(line.to_string());
                buffer.set_insertion_point(cursor);
            },
            UndoBehavior::CreateUndoPoint,
        );
        editor
    }

    /// A menu opened over `line`, the cursor at its end, its list `rows` rows.
    fn opened(line: &str, rows: u16) -> (PanelMenu, Editor) {
        let mut menu = PanelMenu::default().with_max_rows(rows);
        let mut editor = editor_with(line, line.len());
        menu.menu_event(MenuEvent::Activate(false));
        menu.event = None;
        menu.rows = rows;
        menu.width = 40;
        menu.apply_event(MenuEvent::Activate(false), &mut editor, &mut Words(WORDS));
        (menu, editor)
    }

    #[test]
    fn the_list_shows_each_suggestion_with_its_description_and_the_selection() {
        let (menu, _) = opened("cd ", 3);
        assert_eq!(
            menu.menu_string(3, false),
            "> alpha    about alpha\n  bravo    about bravo\n  charlie  about charlie +3"
        );
    }

    #[test]
    fn the_list_hangs_under_the_word_and_moves_left_to_fit() {
        let (mut menu, _) = opened("cd b", 2);
        menu.set_cursor_pos((10, 0));
        // `b` starts at column 9.
        assert!(menu.menu_string(2, false).starts_with("         > bravo"));
        menu.set_cursor_pos((39, 0));
        let rows = menu.menu_string(2, false);
        assert!(rows.lines().all(|row| row.width() < 40), "{rows:?}");
    }

    #[test]
    fn numbered_rows_show_the_number_a_selector_picks() {
        let (mut menu, _) = opened("cd ", 3);
        menu.numbered = true;
        let rows = menu.menu_string(3, false);
        assert!(rows.starts_with("> 0 alpha"), "{rows:?}");
        assert!(
            rows.lines().nth(1).unwrap().starts_with("  1 bravo"),
            "{rows:?}"
        );
    }

    /// The window follows the selection and keeps rows after it in view, and a
    /// page moves the selection a list's height at once.
    #[test]
    fn the_window_follows_the_selection() {
        let (mut menu, mut editor) = opened("cd ", 4);
        for _ in 0..3 {
            menu.apply_event(MenuEvent::NextElement, &mut editor, &mut Words(WORDS));
        }
        assert_eq!(menu.selected, 3);
        assert_eq!(menu.window(), 1..5);
        menu.apply_event(MenuEvent::NextPage, &mut editor, &mut Words(WORDS));
        assert_eq!(menu.selected, 5);
        assert_eq!(menu.window(), 2..6);
        menu.apply_event(MenuEvent::NextElement, &mut editor, &mut Words(WORDS));
        assert_eq!(
            (menu.selected, menu.window()),
            (0, 0..4),
            "wraps to the top"
        );
    }

    #[test]
    fn a_click_picks_the_row_drawn_there() {
        let (mut menu, mut editor) = opened("cd ", 4);
        for _ in 0..4 {
            menu.apply_event(MenuEvent::NextElement, &mut editor, &mut Words(WORDS));
        }
        let window = menu.window();
        assert_eq!(menu.selection_at(5, 0, 40, 4), Some(window.start));
        assert_eq!(menu.selection_at(5, 3, 40, 4), Some(window.start + 3));
        assert_eq!(menu.selection_at(5, 4, 40, 4), None);
        menu.set_selection(window.start);
        assert_eq!(menu.selected, window.start);
    }

    /// A row selector after the word keeps the list for the word, highlights the
    /// row it numbers, and taking it replaces the word and the selector
    /// (nushell/nushell#19477).
    #[rstest]
    #[case::empty_line("!2", 2, "charlie", "charlie")]
    #[case::after_a_command("cd !0", 5, "alpha", "cd alpha")]
    #[case::text_after_the_cursor("cd !1 | pwd", 5, "bravo", "cd bravo | pwd")]
    fn a_row_selector_picks_from_the_list(
        #[case] line: &str,
        #[case] cursor: usize,
        #[case] highlighted: &str,
        #[case] taken: &str,
    ) {
        let mut menu = PanelMenu::default();
        let mut editor = editor_with(line, cursor);
        menu.menu_event(MenuEvent::Activate(false));
        menu.update_values(&mut editor, &mut Words(WORDS));

        assert_eq!(menu.get_values().len(), WORDS.len());
        assert_eq!(menu.get_values()[menu.selected].value, highlighted);
        menu.replace_in_buffer(&mut editor);
        assert_eq!(editor.get_buffer(), taken);
    }

    #[rstest]
    #[case::bare("!", 1, Some((0, None)))]
    #[case::numbered("cd !12", 6, Some((3, Some(12))))]
    #[case::after_a_word("cd doc!2", 8, Some((6, Some(2))))]
    #[case::before_the_cursor_only("cd !2 x", 7, None)]
    #[case::history_designator("!!", 2, None)]
    #[case::history_designator_numbered("!!2", 3, None)]
    #[case::no_bang("cd 12", 5, None)]
    #[case::too_large("!99999999999999999999999", 24, None)]
    fn a_row_selector_is_a_bang_and_digits_before_the_cursor(
        #[case] line: &str,
        #[case] cursor: usize,
        #[case] expected: Option<(usize, Option<usize>)>,
    ) {
        let found = row_selector(line, cursor).map(|selector| (selector.start, selector.index));
        assert_eq!(found, expected);
    }

    /// A description is one row: its line breaks, a `\r\n` included, show as
    /// spaces.
    #[test]
    fn a_description_with_line_breaks_is_drawn_on_one_row() {
        assert_eq!(one_line("list\r\nthe files\nhere"), "list the files here");
    }
}
