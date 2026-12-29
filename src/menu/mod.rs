mod columnar_menu;
mod description_menu;
mod ide_menu;
mod list_menu;
pub mod menu_functions;

use crate::core_editor::Editor;
use crate::History;
use crate::{completion::history::HistoryCompleter, painting::Painter, Completer, Suggestion};
pub use columnar_menu::ColumnarMenu;
pub use columnar_menu::TraversalDirection;
pub use description_menu::DescriptionMenu;
pub use ide_menu::DescriptionMode;
pub use ide_menu::IdeMenu;
pub use list_menu::DescriptionPosition;
pub use list_menu::ListMenu;
use nu_ansi_term::{Color, Style};

/// Struct to store the menu style
pub struct MenuTextStyle {
    /// Text style for selected text in a menu
    pub selected_text_style: Style,
    /// Text style for not selected text in the menu
    pub text_style: Style,
    /// Text style for the item description
    pub description_style: Style,
    /// Text style of the parts of the suggestions that match the
    /// typed text when the suggestion is selected
    pub selected_match_style: Style,
    /// Text style of the parts of the suggestions that match the
    /// typed text
    pub match_style: Style,
}

impl Default for MenuTextStyle {
    fn default() -> Self {
        Self {
            selected_text_style: Color::Green.bold().reverse(),
            text_style: Color::DarkGray.normal(),
            description_style: Color::Yellow.normal(),
            selected_match_style: Color::Green.bold().reverse().underline(),
            match_style: Style::default().underline(),
        }
    }
}

/// Menu events.
#[derive(Clone)]
pub enum MenuEvent {
    /// Activation event for the menu. When the bool is true it means that the values
    /// have already being updated. This is true when the option `quick_completions` is true
    Activate(bool),
    /// Deactivation event
    Deactivate,
    /// Line buffer edit event. When the bool is true it means that the values
    /// have already being updated. This is true when the option `quick_completions` is true
    Edit(bool),
    /// Selecting next element in the menu
    NextElement,
    /// Selecting previous element in the menu
    PreviousElement,
    /// Moving up in the menu
    MoveUp,
    /// Moving down in the menu
    MoveDown,
    /// Moving left in the menu
    MoveLeft,
    /// Moving right in the menu
    MoveRight,
    /// Move to next page
    NextPage,
    /// Move to previous page
    PreviousPage,
}

/// Where a menu is drawn below the cursor's row: on rows it has to itself,
/// or over what those rows hold. See [`Menu::placement`].
///
/// The rows [`Menu::menu_string`] returns are rows of the screen either
/// way, counted from its first column. The placement only says how much of
/// them is the menu's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MenuPlacement {
    /// The rows are the menu's from the first column to the last. Whatever
    /// else would be drawn below the cursor's row, the rest of a buffer of
    /// several lines, is not drawn while the menu is open.
    #[default]
    Block,
    /// Of each row only the `width` columns from `column` are the menu's,
    /// and the menu draws nothing but blanks outside them. The lines of
    /// the buffer below the cursor's stay, and the rectangle is drawn over
    /// them:
    ///
    /// ```text
    /// > ls fi|            the cursor after `fi`
    /// : cat╭──────╮txt    the second line, under the box
    /// : pwd│file_a│
    ///      │file_b│
    ///      ╰──────╯
    /// ```
    ///
    /// The rectangle takes the rows it needs and moves nothing: it is
    /// drawn over whatever is in its way, a status line and the prompt
    /// footer below the buffer included, as a completion box is in an
    /// editor.
    Anchored {
        /// The first screen column of the rectangle.
        column: u16,
        /// Columns the rectangle takes.
        width: u16,
    },
}

/// Trait that defines how a menu will be printed by the painter
pub trait Menu: Send {
    /// Get MenuSettings
    ///
    /// The default `name` and `indicator` read through here, and the engine
    /// looks a menu up by `name` on every menu event, so a menu has to own a
    /// [`MenuSettings`] and hand it out.
    fn settings(&self) -> &MenuSettings;

    /// Menu name
    fn name(&self) -> &str {
        &self.settings().name
    }

    /// Menu indicator
    fn indicator(&self) -> &str {
        &self.settings().marker
    }

    /// Checks if the menu is active
    fn is_active(&self) -> bool;

    /// Set active state
    fn set_active(&mut self, active: bool);

    /// Clear input
    fn clear_input(&mut self);

    /// Called after Activate event.
    fn on_activate(&mut self) {}

    /// Called after Deactivate event.
    fn on_deactivate(&mut self) {}

    /// Handle Activate/Deactivate events.
    fn handle_menu_event(&mut self, event: &MenuEvent) {
        match event {
            MenuEvent::Activate(_) => {
                self.set_active(true);
                self.on_activate();
            }
            MenuEvent::Deactivate => {
                self.set_active(false);
                self.clear_input();
                self.on_deactivate();
            }
            _ => {}
        }
    }

    /// Handle menu event
    fn menu_event(&mut self, event: MenuEvent);

    /// A menu may not be allowed to quick complete because it needs to stay
    /// active even with one element
    fn can_quick_complete(&self) -> bool;

    /// The completion menu can try to find the common string and replace it
    /// in the given line buffer
    fn can_partially_complete(
        &mut self,
        values_updated: bool,
        editor: &mut Editor,
        completer: &mut dyn Completer,
    ) -> bool;

    /// Updates the values presented in the menu
    /// This function needs to be defined in the trait because when the menu is
    /// activated or the `quick_completion` option is true, the len of the values
    /// is calculated to know if there is only one value so it can be selected
    /// immediately
    fn update_values(&mut self, editor: &mut Editor, completer: &mut dyn Completer);

    /// Resets the menu's selection back to its initial position.
    fn reset_position(&mut self);

    /// Whether to draw the selected entry as selected. The engine hides it
    /// while a menu built [`with_preselect(false)`](MenuBuilder::with_preselect)
    /// has no entry chosen. A menu that ignores this always draws it, so one
    /// built `with_preselect(false)` has to honor it, or it shows an entry as
    /// selected that Enter does not take.
    fn set_selection_shown(&mut self, _shown: bool) {}

    /// Handles a menu event that reloads the menu's contents
    fn reload(&mut self, updated: bool, editor: &mut Editor, completer: &mut dyn Completer) {
        self.reset_position();
        if !updated {
            self.update_values(editor, completer);
        }
    }

    /// The working details of a menu are values that could change based on
    /// the menu conditions before it being printed, such as the number or size
    /// of columns, etc.
    /// In this function should be defined how the menu event is treated since
    /// it is called just before painting the menu
    fn update_working_details(
        &mut self,
        editor: &mut Editor,
        completer: &mut dyn Completer,
        painter: &Painter,
    );

    /// Indicates how to replace in the line buffer the selected value from the menu
    fn replace_in_buffer(&self, editor: &mut Editor);

    /// Calculates the real required lines for the menu considering how many lines
    /// wrap the terminal or if entries have multiple lines
    fn menu_required_lines(&self, terminal_columns: u16) -> u16;

    /// Creates the menu representation as a string which will be painted by the painter
    ///
    /// Rows are separated by `\n`. The painter's writer adds the `\r` that
    /// raw mode needs, and leaves a `\r\n` as it is.
    fn menu_string(&self, available_lines: u16, use_ansi_coloring: bool) -> String;

    /// Minimum rows that should be displayed by the menu
    fn min_rows(&self) -> u16;

    /// Gets cached values from menu that will be displayed
    fn get_values(&self) -> &[Suggestion];

    /// Whether the values currently held may still be superseded, because the
    /// last request came back [`Pending`](crate::CompletionResult::Pending) or
    /// [`Stale`](crate::CompletionResult::Stale).
    ///
    /// Such values display and navigate normally, but nothing final may be
    /// decided from them: a lone stale suggestion cannot be accepted, since its
    /// span belongs to another line.
    fn results_are_provisional(&self) -> bool {
        false
    }

    /// Whether the menu is activated but not yet drawn, having heard no answer
    /// about the line on screen. It claims no prompt indicator and reserves no
    /// rows, so a menu about to be closed by a lone suggestion never appears.
    fn is_awaiting_first_answer(&self) -> bool {
        false
    }

    /// Whether the menu is on screen. An active menu still awaiting its first answer
    /// is not: it takes input, but claims no indicator and reserves no rows.
    fn is_visible(&self) -> bool {
        self.is_active() && !self.is_awaiting_first_answer()
    }

    /// Sets the position of the cursor (currently only required by the IDE menu)
    fn set_cursor_pos(&mut self, _pos: (u16, u16)) {
        // empty implementation to make it optional
    }

    /// Where the rows of [`Menu::menu_string`] go, as the menu stands
    /// after [`Menu::update_working_details`]: on rows of their own, which
    /// is the default, or as a rectangle over the lines below the cursor's.
    /// See [`MenuPlacement`].
    ///
    /// `use_ansi_coloring` is what `menu_string` is called with, for a
    /// menu that draws something more without color, as a selection marker
    /// beside its entries.
    fn placement(&self, _use_ansi_coloring: bool) -> MenuPlacement {
        MenuPlacement::Block
    }

    /// Get the index of the entry in (`column`, `menu_row`), where `column` is
    /// the terminal column and `menu_row` is the zero-indexed row starting from
    /// the first line of the menu. `available_lines` is the maximum amount of
    /// lines that the menu can take.
    fn selection_at(
        &self,
        _column: u16,
        _menu_row: u16,
        _terminal_columns: u16,
        _available_lines: u16,
    ) -> Option<usize> {
        None
    }

    /// Select the entry with the given index.
    fn set_selection(&mut self, _index: usize) {}
}

/// Struct to store configuration for a menu.
pub struct MenuSettings {
    /// Menu name
    name: String,
    /// Menu coloring
    color: MenuTextStyle,
    /// Menu marker when active
    marker: String,
    /// Use buffer diff after activation. Ignored if input_mode set.
    only_buffer_difference: bool,
    /// Optional override for completer input handling.
    /// If `Some`, takes precedence over `only_buffer_difference`.
    input_mode: Option<InputMode>,
    /// Optional override for the buffer range replaced on selection.
    /// If `None`, the menu uses `Suggestion::span` as-is.
    output_mode: Option<OutputMode>,
    /// Punctuation that extends a completable word, when the menu should close
    /// at the end of the word it was opened for. `None` keeps it open for the
    /// rest of the line.
    word_chars: Option<String>,
    /// Whether the first entry counts as chosen when the menu opens. Without
    /// it, Enter submits the line until the user moves to an entry.
    preselect: bool,
    /// Whether the selected entry is drawn as selected right now. Kept by the
    /// engine through [`Menu::set_selection_shown`], not configured.
    pub(crate) selection_shown: bool,
}

impl Default for MenuSettings {
    fn default() -> Self {
        Self {
            name: "menu".to_string(),
            color: MenuTextStyle::default(),
            marker: "| ".to_string(),
            only_buffer_difference: false,
            input_mode: None,
            output_mode: None,
            word_chars: None,
            preselect: true,
            selection_shown: true,
        }
    }
}

impl MenuSettings {
    /// MenuSettings builder with name
    #[must_use]
    pub fn with_name(mut self, name: &str) -> Self {
        self.name = name.to_string();
        self
    }

    /// MenuSettings builder with color
    #[must_use]
    pub fn with_color(mut self, color: MenuTextStyle) -> Self {
        self.color = color;
        self
    }

    /// Set marker
    #[must_use]
    pub fn with_marker(mut self, marker: &str) -> Self {
        self.marker = marker.to_string();
        self
    }

    /// MenuSettings builder with only_buffer_difference.
    /// Consider `with_input_mode` for finer control; the bool is ignored when
    /// `input_mode` is set.
    #[must_use]
    pub fn with_only_buffer_difference(mut self, only_buffer_difference: bool) -> Self {
        self.only_buffer_difference = only_buffer_difference;
        self
    }

    /// Set the input mode. If set, this overrides `only_buffer_difference`.
    #[must_use]
    pub fn with_input_mode(mut self, mode: InputMode) -> Self {
        self.input_mode = Some(mode);
        self
    }

    /// Set the output mode. If unset, the menu uses `Suggestion::span` as-is.
    #[must_use]
    pub fn with_output_mode(mut self, mode: OutputMode) -> Self {
        self.output_mode = Some(mode);
        self
    }

    /// Close the menu once a typed character can no longer extend the word it
    /// was opened for. See [`MenuBuilder::with_word_chars`].
    #[must_use]
    pub fn with_word_chars(mut self, word_chars: impl Into<String>) -> Self {
        self.word_chars = Some(word_chars.into());
        self
    }

    /// Whether the first entry counts as chosen when the menu opens. See
    /// [`MenuBuilder::with_preselect`].
    #[must_use]
    pub fn with_preselect(mut self, preselect: bool) -> Self {
        self.preselect = preselect;
        self
    }

    /// Whether the first entry counts as chosen when the menu opens. True
    /// unless set otherwise.
    pub fn preselects(&self) -> bool {
        self.preselect
    }

    /// Whether `c` ends the word this menu was opened for. Always false when
    /// the menu has no word characters set, which is the default.
    pub fn word_ends_at(&self, c: char) -> bool {
        self.word_chars
            .as_ref()
            .is_some_and(|word_chars| !c.is_alphanumeric() && !word_chars.contains(c))
    }

    /// Resolves input_mode and only_buffer_difference into concrete InputMode.
    /// `input_mode` wins if set; otherwise falls back to the bool.
    pub fn effective_input_mode(&self) -> InputMode {
        self.input_mode.unwrap_or(if self.only_buffer_difference {
            InputMode::Diff
        } else {
            InputMode::CursorPrefix
        })
    }
}

/// Controls what the menu hands to its completer.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    /// Completer receives only the text typed after menu activation.
    /// Equivalent to `only_buffer_difference: true`.
    Diff,
    /// Completer receives the buffer up to the cursor (`buffer[..cursor]`).
    /// Equivalent to `only_buffer_difference: false`.
    CursorPrefix,
    /// Completer receives the entire buffer including text after the cursor.
    /// No bool equivalent.
    FullBuffer,
}

/// Controls what range of the buffer the menu replaces when a suggestion is selected.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    /// Replace the range specified by `Suggestion::span`.
    /// Equivalent to leaving `output_mode` unset.
    SuggestedSpan,
    /// Replace the entire buffer (`0..buffer.len()`), ignoring `Suggestion::span`.
    FullBuffer,
    /// Keep `Suggestion::span.start`, force `end = buffer.len()`.
    ExtendToEnd,
}

/// Common builder for all menus
pub trait MenuBuilder: Menu + Sized {
    /// Get mutable MenuSettings
    /// required for the builder functions
    fn settings_mut(&mut self) -> &mut MenuSettings;

    /// Menu builder with new name
    #[must_use]
    fn with_name(mut self, name: &str) -> Self {
        self.settings_mut().name = name.to_string();
        self
    }

    /// Menu builder with new value for text style
    #[must_use]
    fn with_text_style(mut self, color: Style) -> Self {
        self.settings_mut().color.text_style = color;
        self
    }

    /// Menu builder with new value for selected text style
    #[must_use]
    fn with_selected_text_style(mut self, color: Style) -> Self {
        self.settings_mut().color.selected_text_style = color;
        self
    }

    /// Menu builder with new value for description style
    #[must_use]
    fn with_description_text_style(mut self, color: Style) -> Self {
        self.settings_mut().color.description_style = color;
        self
    }

    /// Menu builder with new value for match style
    /// This is the style of the part of the input text, the suggestions
    /// are based on
    #[must_use]
    fn with_match_text_style(mut self, color: Style) -> Self {
        self.settings_mut().color.match_style = color;
        self
    }

    /// Menu builder with new value for selected match style
    /// This is the style of the part of the input text, the suggestions
    /// are based on
    #[must_use]
    fn with_selected_match_text_style(mut self, color: Style) -> Self {
        self.settings_mut().color.selected_match_style = color;
        self
    }

    /// Menu builder with new value for marker
    #[must_use]
    fn with_marker(mut self, marker: &str) -> Self {
        self.settings_mut().marker = marker.to_string();
        self
    }

    /// Set only_buffer_difference. Ignored when input_mode set.
    #[must_use]
    fn with_only_buffer_difference(mut self, only_buffer_difference: bool) -> Self {
        self.settings_mut().only_buffer_difference = only_buffer_difference;
        self
    }

    /// Menu builder with new value for input_mode. Overrides `only_buffer_difference` when set.
    #[must_use]
    fn with_input_mode(mut self, mode: InputMode) -> Self {
        self.settings_mut().input_mode = Some(mode);
        self
    }

    /// Menu builder with new value for output_mode. Defaults to `OutputMode::SuggestedSpan` when unset.
    #[must_use]
    fn with_output_mode(mut self, mode: OutputMode) -> Self {
        self.settings_mut().output_mode = Some(mode);
        self
    }

    /// Close this menu once a typed character can no longer extend the word it
    /// was opened for, instead of refiltering for the rest of the line.
    ///
    /// An alphanumeric character always extends a word; `word_chars` lists the
    /// punctuation that also does. `"_."` suits SQL identifiers, `"_-./"`
    /// suits paths. A menu that never calls this keeps the default, no word
    /// characters, and stays open for the rest of the line, which is what a
    /// menu filtering on whole command lines, such as a history menu, wants.
    ///
    /// Only characters typed into the line end a word; text inserted whole,
    /// such as a bracketed paste, does not.
    #[must_use]
    fn with_word_chars(mut self, word_chars: impl Into<String>) -> Self {
        self.settings_mut().word_chars = Some(word_chars.into());
        self
    }

    /// Whether the first entry counts as chosen when the menu opens, as it
    /// does by default.
    ///
    /// With `false` nothing is chosen until the user moves to an entry or
    /// clicks one: the first [`MenuNext`](crate::ReedlineEvent::MenuNext),
    /// [`MenuDown`](crate::ReedlineEvent::MenuDown) or
    /// [`MenuRight`](crate::ReedlineEvent::MenuRight) chooses the first one,
    /// typed text that refilters the menu clears the choice again, and until
    /// then Enter submits the line as typed and closes the menu, instead of
    /// accepting an entry the user never looked at. A lone suggestion that
    /// quick completions accept is still accepted. A menu filtering on whole
    /// command lines, such as a history menu, wants the default.
    ///
    /// The engine cannot tell whether a menu acted on a move, so one the menu
    /// ignores chooses the first entry as well. A menu of your own has to
    /// implement [`Menu::set_selection_shown`] to go with this.
    #[must_use]
    fn with_preselect(mut self, preselect: bool) -> Self {
        self.settings_mut().preselect = preselect;
        self
    }
}

/// Allowed menus in Reedline
pub enum ReedlineMenu {
    /// Menu that uses Reedline's completer to update its values
    EngineCompleter(Box<dyn Menu>),
    /// Menu that uses the history as its completer
    HistoryMenu(Box<dyn Menu>),
    /// Menu that has its own Completer
    WithCompleter {
        /// Base menu
        menu: Box<dyn Menu>,
        /// External completer defined outside Reedline
        completer: Box<dyn Completer + Send>,
    },
}

impl ReedlineMenu {
    fn as_ref(&self) -> &dyn Menu {
        match self {
            Self::EngineCompleter(menu)
            | Self::HistoryMenu(menu)
            | Self::WithCompleter { menu, .. } => menu.as_ref(),
        }
    }

    fn as_mut(&mut self) -> &mut dyn Menu {
        match self {
            Self::EngineCompleter(menu)
            | Self::HistoryMenu(menu)
            | Self::WithCompleter { menu, .. } => menu.as_mut(),
        }
    }

    pub(crate) fn can_partially_complete(
        &mut self,
        values_updated: bool,
        editor: &mut Editor,
        completer: &mut dyn Completer,
        history: &dyn History,
    ) -> bool {
        match self {
            Self::EngineCompleter(menu) => {
                menu.can_partially_complete(values_updated, editor, completer)
            }
            Self::HistoryMenu(menu) => {
                let mut history_completer = HistoryCompleter::new(history);
                menu.can_partially_complete(values_updated, editor, &mut history_completer)
            }
            Self::WithCompleter {
                menu,
                completer: own_completer,
            } => menu.can_partially_complete(values_updated, editor, own_completer.as_mut()),
        }
    }

    pub(crate) fn update_values(
        &mut self,
        editor: &mut Editor,
        completer: &mut dyn Completer,
        history: &dyn History,
    ) {
        match self {
            Self::EngineCompleter(menu) => menu.update_values(editor, completer),
            Self::HistoryMenu(menu) => {
                let mut history_completer = HistoryCompleter::new(history);
                menu.update_values(editor, &mut history_completer);
            }
            Self::WithCompleter {
                menu,
                completer: own_completer,
            } => {
                menu.update_values(editor, own_completer.as_mut());
            }
        }
    }

    pub(crate) fn update_working_details(
        &mut self,
        editor: &mut Editor,
        completer: &mut dyn Completer,
        history: &dyn History,
        painter: &Painter,
    ) {
        match self {
            Self::EngineCompleter(menu) => {
                menu.update_working_details(editor, completer, painter);
            }
            Self::HistoryMenu(menu) => {
                let mut history_completer = HistoryCompleter::new(history);
                menu.update_working_details(editor, &mut history_completer, painter);
            }
            Self::WithCompleter {
                menu,
                completer: own_completer,
            } => {
                menu.update_working_details(editor, own_completer.as_mut(), painter);
            }
        }
    }
}

impl Menu for ReedlineMenu {
    fn settings(&self) -> &MenuSettings {
        self.as_ref().settings()
    }

    fn name(&self) -> &str {
        self.as_ref().name()
    }

    fn indicator(&self) -> &str {
        self.as_ref().indicator()
    }

    fn is_active(&self) -> bool {
        self.as_ref().is_active()
    }

    fn set_active(&mut self, active: bool) {
        self.as_mut().set_active(active);
    }

    fn clear_input(&mut self) {
        self.as_mut().clear_input();
    }

    fn menu_event(&mut self, event: MenuEvent) {
        self.as_mut().menu_event(event);
    }

    fn can_quick_complete(&self) -> bool {
        self.as_ref().can_quick_complete()
    }

    fn can_partially_complete(
        &mut self,
        values_updated: bool,
        editor: &mut Editor,
        completer: &mut dyn Completer,
    ) -> bool {
        match self {
            Self::EngineCompleter(menu) | Self::HistoryMenu(menu) => {
                menu.can_partially_complete(values_updated, editor, completer)
            }
            Self::WithCompleter {
                menu,
                completer: own_completer,
            } => menu.can_partially_complete(values_updated, editor, own_completer.as_mut()),
        }
    }

    fn update_values(&mut self, editor: &mut Editor, completer: &mut dyn Completer) {
        match self {
            Self::EngineCompleter(menu) | Self::HistoryMenu(menu) => {
                menu.update_values(editor, completer);
            }
            Self::WithCompleter {
                menu,
                completer: own_completer,
            } => {
                menu.update_values(editor, own_completer.as_mut());
            }
        }
    }

    fn reset_position(&mut self) {
        self.as_mut().reset_position();
    }

    fn set_selection_shown(&mut self, shown: bool) {
        self.as_mut().set_selection_shown(shown);
    }

    fn update_working_details(
        &mut self,
        editor: &mut Editor,
        completer: &mut dyn Completer,
        painter: &Painter,
    ) {
        match self {
            Self::EngineCompleter(menu) | Self::HistoryMenu(menu) => {
                menu.update_working_details(editor, completer, painter);
            }
            Self::WithCompleter {
                menu,
                completer: own_completer,
            } => {
                menu.update_working_details(editor, own_completer.as_mut(), painter);
            }
        }
    }

    fn replace_in_buffer(&self, editor: &mut Editor) {
        self.as_ref().replace_in_buffer(editor);
    }

    fn menu_required_lines(&self, terminal_columns: u16) -> u16 {
        self.as_ref().menu_required_lines(terminal_columns)
    }

    fn menu_string(&self, available_lines: u16, use_ansi_coloring: bool) -> String {
        self.as_ref()
            .menu_string(available_lines, use_ansi_coloring)
    }

    fn min_rows(&self) -> u16 {
        self.as_ref().min_rows()
    }

    fn get_values(&self) -> &[Suggestion] {
        self.as_ref().get_values()
    }

    fn results_are_provisional(&self) -> bool {
        self.as_ref().results_are_provisional()
    }

    fn is_awaiting_first_answer(&self) -> bool {
        self.as_ref().is_awaiting_first_answer()
    }

    fn set_cursor_pos(&mut self, pos: (u16, u16)) {
        self.as_mut().set_cursor_pos(pos);
    }

    fn placement(&self, use_ansi_coloring: bool) -> MenuPlacement {
        self.as_ref().placement(use_ansi_coloring)
    }

    fn selection_at(
        &self,
        column: u16,
        menu_row: u16,
        terminal_columns: u16,
        available_lines: u16,
    ) -> Option<usize> {
        self.as_ref()
            .selection_at(column, menu_row, terminal_columns, available_lines)
    }

    fn set_selection(&mut self, index: usize) {
        self.as_mut().set_selection(index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case::bool_only_false(false, None, InputMode::CursorPrefix)]
    #[case::bool_only_true(true, None, InputMode::Diff)]
    #[case::enum_overrides_false_bool(false, Some(InputMode::Diff), InputMode::Diff)]
    #[case::enum_overrides_true_bool(true, Some(InputMode::CursorPrefix), InputMode::CursorPrefix)]
    #[case::full_buffer(true, Some(InputMode::FullBuffer), InputMode::FullBuffer)]
    fn test_effective_input_mode(
        #[case] only_buffer_difference: bool,
        #[case] input_mode: Option<InputMode>,
        #[case] expected: InputMode,
    ) {
        let mut settings =
            MenuSettings::default().with_only_buffer_difference(only_buffer_difference);
        if let Some(mode) = input_mode {
            settings = settings.with_input_mode(mode);
        }
        assert_eq!(settings.effective_input_mode(), expected);
    }

    /// Answers every query with one suggestion naming where it came from.
    struct Source(&'static str);

    impl Completer for Source {
        fn complete(&mut self, _line: &str, pos: usize) -> crate::CompletionResult {
            crate::CompletionResult::fresh(vec![Suggestion {
                value: self.0.to_string(),
                span: crate::Span { start: 0, end: pos },
                ..Default::default()
            }])
        }
    }

    #[derive(Clone, Copy)]
    enum Refresh {
        Values,
        WorkingDetails,
        PartialCompletion,
    }

    /// Each variant asks its own source: the engine's completer, the history,
    /// or the completer it was built with. That holds for every way the engine
    /// refreshes a menu.
    #[rstest]
    fn each_variant_completes_from_its_own_source(
        #[values(Refresh::Values, Refresh::WorkingDetails, Refresh::PartialCompletion)]
        refresh: Refresh,
    ) {
        use crate::{FileBackedHistory, HistoryItem, Painter, UndoBehavior};

        let mut history = FileBackedHistory::new(4).unwrap();
        history
            .save(HistoryItem::from_command_line("from history"))
            .unwrap();
        let menu = || Box::new(ColumnarMenu::default()) as Box<dyn Menu>;

        for (mut menu, source) in [
            (ReedlineMenu::EngineCompleter(menu()), "from engine"),
            (ReedlineMenu::HistoryMenu(menu()), "from history"),
            (
                ReedlineMenu::WithCompleter {
                    menu: menu(),
                    completer: Box::new(Source("from own")),
                },
                "from own",
            ),
        ] {
            let mut editor = Editor::default();
            editor.set_buffer("from".to_string(), UndoBehavior::CreateUndoPoint);
            let mut engine = Source("from engine");
            match refresh {
                Refresh::Values => menu.update_values(&mut editor, &mut engine, &history),
                Refresh::WorkingDetails => {
                    let mut painter = Painter::new(crate::painting::W::sink());
                    painter.handle_resize(40, 10);
                    menu.menu_event(MenuEvent::Activate(false));
                    menu.update_working_details(&mut editor, &mut engine, &history, &painter);
                }
                Refresh::PartialCompletion => {
                    menu.can_partially_complete(false, &mut editor, &mut engine, &history);
                }
            }
            let values: Vec<_> = menu.get_values().iter().map(|s| s.value.as_str()).collect();
            assert_eq!(values, [source]);
        }
    }

    fn row(value: impl Into<String>) -> Suggestion {
        Suggestion {
            value: value.into(),
            description: Some("about it".into()),
            ..Default::default()
        }
    }

    fn bare_rows(count: usize) -> Vec<Suggestion> {
        let row = Suggestion {
            value: "ab".into(),
            ..Default::default()
        };
        vec![row; count]
    }

    /// Rows and settings come from the host, and columns and rows are counted
    /// in `u16`: none of them may overflow the layout, at any terminal size.
    #[rstest]
    #[case::columnar_padding(ColumnarMenu::default().with_column_padding(usize::MAX), bare_rows(2))]
    #[case::description_padding(DescriptionMenu::default().with_column_padding(usize::MAX), bare_rows(2))]
    #[case::description_width(DescriptionMenu::default().with_column_width(Some(65_536)), bare_rows(2))]
    #[case::description_rows(DescriptionMenu::default().with_description_rows(usize::MAX), bare_rows(2))]
    #[case::description_selection_rows(DescriptionMenu::default().with_selection_rows(u16::MAX), bare_rows(2))]
    #[case::description_long_value(DescriptionMenu::default(), vec![row("x".repeat(65_540)), row("y")])]
    #[case::description_many_rows(DescriptionMenu::default().with_columns(7), bare_rows(65_535))]
    #[case::ide_long_value(IdeMenu::default().with_default_border(), vec![row("x".repeat(65_535))])]
    #[case::ide_many_rows(IdeMenu::default().with_default_border(), bare_rows(65_535))]
    #[case::ide_padding(IdeMenu::default().with_padding(u16::MAX), bare_rows(2))]
    #[case::ide_cursor_offset(IdeMenu::default().with_cursor_offset(i16::MAX), bare_rows(2))]
    #[case::ide_min_width(IdeMenu::default().with_min_completion_width(u16::MAX), vec![row("a")])]
    #[case::list_entry_lines(ListMenu::default().with_max_entry_lines(u16::MAX), bare_rows(2))]
    #[case::list_page_size(ListMenu::default().with_page_size(usize::MAX), bare_rows(40))]
    #[case::list_long_value(ListMenu::default(), vec![row("x".repeat(70_000)), row("y")])]
    fn no_row_or_setting_overflows_a_menu(
        #[case] mut menu: impl Menu,
        #[case] rows: Vec<Suggestion>,
    ) {
        struct Rows(crate::Suggestions);
        impl Completer for Rows {
            fn complete(&mut self, _line: &str, _pos: usize) -> crate::CompletionResult {
                crate::CompletionResult::fresh(self.0.clone())
            }
        }

        let mut completer = Rows(rows.into());
        let mut editor = Editor::default();
        let mut painter = Painter::new(crate::painting::W::sink());
        menu.menu_event(MenuEvent::Activate(false));
        for (width, height) in [(80, 24), (6, 24), (4, 24), (2, 3), (1, 1), (0, 0), (80, 24)] {
            painter.handle_resize(width, height);
            menu.set_cursor_pos((width.min(1), 0));
            for event in [
                None,
                Some(MenuEvent::PreviousElement),
                Some(MenuEvent::NextElement),
                Some(MenuEvent::NextPage),
                Some(MenuEvent::NextPage),
            ] {
                if let Some(event) = event {
                    menu.menu_event(event);
                }
                menu.update_working_details(&mut editor, &mut completer, &painter);
                menu.menu_required_lines(width);
                menu.min_rows();
                menu.menu_string(height, true);
                menu.menu_string(height, false);
                menu.selection_at(width, height, width, height);
            }
        }
    }
}
