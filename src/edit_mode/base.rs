use crossterm::event::KeyEvent;

use crate::{
    enums::{EventStatus, ReedlineEvent, ReedlineRawEvent},
    Keybindings, PromptEditMode,
};

/// Define the style of parsing for the edit events
/// Available default options:
/// - Emacs
/// - Vi
/// - Helix
pub trait EditMode: Send {
    /// Translate the given user input event into what the `LineEditor` understands
    fn parse_event(&mut self, event: ReedlineRawEvent) -> ReedlineEvent;

    /// What to display in the prompt indicator
    fn edit_mode(&self) -> PromptEditMode;

    /// Handles events that apply only to specific edit modes.
    ///
    /// This is also how a [`ReedlineEvent::SwitchMode`] finds its machine. The
    /// engine offers the target to the active mode and then to every standby
    /// registered with `Reedline::with_additional_edit_mode`, and activates the
    /// first one to answer `EventStatus::Handled`. So a mode has to:
    ///
    /// - answer `Handled` for every [`PromptEditMode`] it can report from
    ///   [`edit_mode`](Self::edit_mode), moving into that state and dropping
    ///   any half-typed sequence, or no binding can ever reach it;
    /// - answer `Inapplicable` for everything else *without changing state*,
    ///   since a standby that declines stays a standby and would otherwise be
    ///   left altered by a switch that went elsewhere.
    ///
    /// The engine never asks about the state the active machine already
    /// reports: that switch is declined up front as not a move. A machine
    /// still answers `Handled` for it, since as a standby it may be asked for
    /// the very state it rests in.
    ///
    /// The default declines everything, which suits a mode that is only ever
    /// the active one.
    ///
    /// Only the machine's own state changes here. Any cursor repair the flip
    /// implies is the engine's job, stated over the rest policy the mode maps
    /// to — see `Reedline::change_edit_mode`.
    fn handle_mode_specific_event(&mut self, _event: ReedlineEvent) -> EventStatus {
        EventStatus::Inapplicable
    }

    /// Told before a batch of input is parsed whether a menu is open, for a
    /// mode whose keys mean something else over one, as vi's insert-mode `Esc`,
    /// which closes the menu and stays in insert.
    ///
    /// The state is the one from before the batch: a menu an earlier key of
    /// the same batch opens or closes is not seen, as the mode a key leaves is
    /// seen by the next one only because the mode decides it while parsing.
    ///
    /// The default ignores it.
    fn set_menu_open(&mut self, _open: bool) {}

    /// The table with the sequences that may start with `first`, or `None`
    /// when the mode wants that key for itself, such as the character after a
    /// vi `f`.
    ///
    /// The engine follows [sequences](Keybindings::add_sequence) in front of
    /// the mode. It asks before each key while no sequence is pending, and
    /// [`parse_event`](Self::parse_event) sees only the keys no sequence took.
    /// Single keys stay with the mode, which has to look them up itself.
    ///
    /// The default has no sequences.
    fn sequence_bindings(&self, _first: &KeyEvent) -> Option<&Keybindings> {
        None
    }

    /// Hand over the count typed before a sequence that is about to run, and
    /// drop whatever else is half typed. The engine repeats the sequence's
    /// event that often.
    ///
    /// The default is for a mode without counts.
    fn take_count(&mut self) -> usize {
        1
    }

    /// The count typed so far, for the engine to show in place of the prompt
    /// indicator, through
    /// [`render_prompt_count_indicator`](crate::Prompt::render_prompt_count_indicator).
    ///
    /// The default shows none, and neither do vi and helix.
    fn pending_count(&self) -> Option<usize> {
        None
    }
}
