mod helix_keybindings;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
pub use helix_keybindings::{
    default_helix_insert_keybindings, default_helix_normal_keybindings,
    default_helix_select_keybindings,
};

use super::{is_plain_char, is_text_char, parse_non_key_event};

use crate::{
    enums::EventStatus, Direction, EditCommand, EditMode, FindStop, Granularity, Keybindings,
    MotionTarget, PromptEditMode, PromptHelixMode, ReedlineEvent, TextObject, TextObjectScope,
    TextObjectType, WordEdge, WordKind,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HelixMode {
    Normal,
    Insert,
    Select,
}

impl From<PromptHelixMode> for HelixMode {
    fn from(mode: PromptHelixMode) -> Self {
        match mode {
            PromptHelixMode::Normal => HelixMode::Normal,
            PromptHelixMode::Insert => HelixMode::Insert,
            PromptHelixMode::Select => HelixMode::Select,
        }
    }
}

/// A prefix key waiting for its argument.
///
/// `Find` and `Replace` take an arbitrary char as data, so no finite key
/// sequence can spell them; `Goto` takes one key from a fixed set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    /// `f`/`F`/`t`/`T` are waiting for the character to find.
    Find {
        direction: Direction,
        stop: FindStop,
    },
    /// `r` is waiting for the replacement character.
    Replace,
    /// `g` is waiting for the goto target (`h`/`l`/`g`/`e`).
    Goto,
    /// `m` is waiting for the matching action
    MatchStepOne,
    /// `m`-`a`/`i`/`s`/`d`/`r` is waiting for the surrounding character
    MatchStepTwo(MatchAction),
    /// `mr` is waiting for the second text object
    MatchReplace(TextObjectType),
    /// `Space` is waiting for the system clipboard command (`y`/`Y`/`p`/`P`/`R`).
    #[cfg(feature = "system_clipboard")]
    Space,
}

/// Every parse_event will result in one of three outcomes:
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// Absorb the `ReedlineRawEvent` -> change state -> continue parsing
    Absorb(Pending),
    /// Execute an `Action` matching the completed sequence
    Execute(Action),
    /// Reject a miss-typed sequence
    Reject,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verb {
    SelectingMotion(MotionTarget),
    CollapsingMotion(MotionTarget),
    Collapse(Direction),
    Deselect,
    OnSelection(Op),
    Submit,
    ChangeMode,
    Undo,
    Redo,
    Paste(Direction),
    /// `Space p`/`Space P`. [`Verb::Paste`] from the system clipboard.
    #[cfg(feature = "system_clipboard")]
    PasteSystem(Direction),
    /// Open a blank line below (`Forward`, `o`) or above (`Backward`, `O`).
    OpenLine(Direction),
    /// `%`. Whole-buffer, so both edges move and no [`MotionTarget`] applies.
    SelectAll,
    /// `x`. Selection-shaped rather than motion-shaped: it moves both edges,
    /// which no [`MotionTarget`] can express.
    SelectLine,
    /// `j`/`k`. Does not lower to a [`MotionTarget`]: which of line movement
    /// and history traversal applies is decided by the engine against the
    /// *whole* buffer, above where a motion resolves.
    LineOrHistory(Direction),
    /// `h`/`l`. A grapheme step that, like `j`/`k`, lets an open menu take the
    /// key first in normal mode, and for `l` a history hint before that.
    GraphemeOrMenu(Direction),
    /// `m`. Apply action onto surrounding characters
    Match(Match),
}

/// Every matching action possible
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchAction {
    /// `i`. Selects inside a text object
    Inner,
    /// `a`. Select around a text object
    Around,
    /// `s`. Insert a text object around the selection
    Set,
    /// `d`. Delete the nearest text object around the cursor head
    Delete,
    /// `r`. Replace a text object by another around the cursor head
    Replace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Match {
    text_object: TextObjectType,
    /// Useful for replace match action
    text_object2: Option<TextObjectType>,
    action: MatchAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Cut,
    Change,
    Yank,
    Replace(char),
    /// `~`. Keeps the selection, like `Yank`, so a further op reuses the span.
    Switchcase,
    /// `` ` ``. Keeps the selection, as `Switchcase` does.
    Lowercase,
    /// `R`. Replace the selection with the yanked text.
    ReplaceWithYanked,
    /// `Space y`/`Space Y`. `Yank` into the system clipboard.
    #[cfg(feature = "system_clipboard")]
    YankSystem,
    /// `Space R`. `ReplaceWithYanked` from the system clipboard.
    #[cfg(feature = "system_clipboard")]
    ReplaceWithSystem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Action {
    count: usize,
    verb: Verb,
    next_mode: Option<HelixMode>,
}

impl Action {
    /// Emit `cmd` once per count.
    ///
    /// Valid only when repeating the event composes, i.e. the op re-reads
    /// the cursor each time. Motions and undo qualify; paste won't, since
    /// it writes a cursor derived from what it just inserted.
    fn repeated(self, cmd: EditCommand) -> ReedlineEvent {
        ReedlineEvent::Edit(vec![cmd; self.count])
    }
}

/// Shorthand for the `Outcome::Execute(Action { .. })` arms of the key tables.
fn exec(count: usize, verb: Verb, next_mode: Option<HelixMode>) -> Outcome {
    Outcome::Execute(Action {
        count,
        verb,
        next_mode,
    })
}

/// The word-family target of `w`/`b`/`e` and their WORD (`W`/`B`/`E`) twins.
fn word(kind: WordKind, edge: WordEdge, direction: Direction) -> MotionTarget {
    MotionTarget::Word {
        kind,
        edge,
        direction,
    }
}

/// This parses incoming input `Event`s like a Helix/Kakoune-style editor: motions are
/// selection first, lowered onto the editor's [`MotionTarget`](crate::MotionTarget) verb vocabulary.
#[derive(Debug, Clone)]
pub struct Helix {
    /// Keybinding lookup table for insert mode
    insert_keybindings: Keybindings,
    /// Keybinding lookup table for normal mode
    normal_keybindings: Keybindings,
    /// Keybinding lookup table for select mode
    select_keybindings: Keybindings,
    mode: HelixMode,
    /// Count prefix being accumulated (`3w`).
    count: Option<usize>,
    /// Prefix key waiting for its argument (`f`/`r`/`g`/`m`/`Space`).
    pending: Option<Pending>,
    /// Whether a menu was open as this batch of input arrived, see
    /// [`EditMode::set_menu_open`].
    menu_open: bool,
}

impl EditMode for Helix {
    fn parse_event(&mut self, event: crate::ReedlineRawEvent) -> crate::ReedlineEvent {
        match event.into() {
            Event::Key(key) => match self.mode {
                HelixMode::Insert => self.dispatch_insert(key),
                _ => self.dispatch(key),
            },
            event => parse_non_key_event(event),
        }
    }
    fn edit_mode(&self) -> crate::PromptEditMode {
        match self.mode {
            HelixMode::Insert => PromptEditMode::Helix(PromptHelixMode::Insert),
            HelixMode::Normal => PromptEditMode::Helix(PromptHelixMode::Normal),
            HelixMode::Select => PromptEditMode::Helix(PromptHelixMode::Select),
        }
    }
    fn handle_mode_specific_event(&mut self, event: ReedlineEvent) -> EventStatus {
        match event {
            ReedlineEvent::SwitchMode(PromptEditMode::Helix(target)) => {
                // `dispatch` drops the sequence before a bound chord fires, so
                // no binding gets here with one armed. Reset anyway, rather
                // than lean on that guarantee from over here.
                self.pending = None;
                self.count = None;
                self.mode = HelixMode::from(target);
                EventStatus::Handled
            }
            _ => EventStatus::Inapplicable,
        }
    }

    fn set_menu_open(&mut self, open: bool) {
        self.menu_open = open;
    }
}

impl Helix {
    /// Replace the insert-mode keybinding table, keeping the normal-mode
    /// default.
    ///
    /// Layer onto the defaults rather than starting from
    /// [`Keybindings::empty`]: the table is consulted before the state machine
    /// runs, so an empty one silently drops every bound key.
    ///
    ///     # use reedline::{default_helix_insert_keybindings, Helix};
    ///     let mut bindings = default_helix_insert_keybindings();
    ///     // bindings.add_binding(..);
    ///     let helix = Helix::default().with_insert_keybindings(bindings);
    #[must_use]
    pub fn with_insert_keybindings(mut self, keybindings: Keybindings) -> Self {
        self.insert_keybindings = keybindings;
        self
    }

    /// Replace the normal-mode keybinding table, keeping the insert- and
    /// select-mode defaults. Consulted before the state machine, so a binding
    /// here shadows the built-in key of the same name.
    #[must_use]
    pub fn with_normal_keybindings(mut self, keybindings: Keybindings) -> Self {
        self.normal_keybindings = keybindings;
        self
    }

    /// Replace the select-mode keybinding table, keeping the other defaults.
    /// Layer onto [`default_helix_select_keybindings`] rather than the normal
    /// table, or the extending navigation twins (arrows, `Home`/`End`, ...)
    /// fall back to their mode-blind normal-mode behavior.
    #[must_use]
    pub fn with_select_keybindings(mut self, keybindings: Keybindings) -> Self {
        self.select_keybindings = keybindings;
        self
    }

    /// The keybinding table `dispatch` reads, so normal or select.
    fn keybindings(&self) -> &Keybindings {
        match self.mode {
            HelixMode::Select => &self.select_keybindings,
            _ => &self.normal_keybindings,
        }
    }

    fn dispatch(&mut self, key: KeyEvent) -> ReedlineEvent {
        // Insert should never use this code-path.
        debug_assert!(self.mode != HelixMode::Insert);

        // The table comes first, except for a key the machine claims:
        // - `Esc` always reaches it, otherwise modes get stranded;
        // - a plain `1`-`9` starts or continues a count;
        // - a half-typed sequence takes any character, which is its next count
        //   digit or its pending argument, so a binding cannot steal it.
        // Anything else mid-sequence would only be rejected, so a chord bound
        // in the table fires instead of being eaten and abandons the sequence,
        // which is how vi treats its own `cache`.
        let mid_sequence = self.pending.is_some() || self.count.is_some();
        let claimed = match key.code {
            KeyCode::Esc => true,
            KeyCode::Char('1'..='9') if key.modifiers == KeyModifiers::NONE => true,
            KeyCode::Char(_) => mid_sequence && is_text_char(key.modifiers),
            _ => false,
        };
        if !claimed {
            if let Some(event) = self.keybindings().find_binding(key.modifiers, key.code) {
                self.pending = None;
                self.count = None;
                return event;
            }
        }

        // `Esc` always reaches the machine (see above): drop the pending prefix
        // so `interpret` can deselect or leave select mode instead of rejecting
        // the non-char key in `complete_pending`.
        let outcome = match (
            self.pending.take().filter(|_| key.code != KeyCode::Esc),
            key.code,
        ) {
            // Handle a pending key event
            (Some(pending), _) => complete_pending(pending, self.count.unwrap_or(1), key),
            // Handle a count modifier
            (None, KeyCode::Char(c @ '0'..='9'))
                if key.modifiers == KeyModifiers::NONE && (c != '0' || self.count.is_some()) =>
            {
                // Cap the count: every consumer repeats O(count) work on one
                // keystroke, so an absurd prefix must not freeze the REPL.
                self.count = Some(
                    self.count
                        .unwrap_or(0)
                        .saturating_mul(10)
                        .saturating_add(c.to_digit(10).unwrap_or(0) as usize)
                        .min(u16::MAX as usize),
                );
                return ReedlineEvent::None;
            }
            // Unbound or claimed, so the helix machine reads it.
            (None, _) => interpret(self.mode, self.count, key),
        };

        match outcome {
            Outcome::Absorb(pending) => {
                self.pending = Some(pending);
                ReedlineEvent::None
            }
            Outcome::Execute(action) => {
                self.count = None;
                let event = lower(action, self.mode);
                if let Some(next_mode) = action.next_mode {
                    self.mode = next_mode;
                }
                event
            }
            Outcome::Reject => {
                self.count = None;
                ReedlineEvent::None
            }
        }
    }
    fn dispatch_insert(&mut self, key: KeyEvent) -> ReedlineEvent {
        // handle esc first since it has to always reach the machine
        if matches!(key.code, KeyCode::Esc) {
            // Over an open menu it only closes the menu and stays in insert
            // (#767). Decided here, since the keys after it in one batch are
            // parsed before any event runs.
            if self.menu_open {
                return ReedlineEvent::Multiple(vec![
                    ReedlineEvent::MenuCancel,
                    ReedlineEvent::Repaint,
                ]);
            }
            self.mode = HelixMode::Normal;
            return ReedlineEvent::Multiple(vec![ReedlineEvent::Esc, ReedlineEvent::Repaint]);
        }
        if let Some(event) = self
            .insert_keybindings
            .find_binding(key.modifiers, key.code)
        {
            return event;
        }
        match key.code {
            KeyCode::Enter if key.modifiers == KeyModifiers::NONE => ReedlineEvent::Enter,
            KeyCode::Char(ch) if is_text_char(key.modifiers) => {
                ReedlineEvent::Edit(vec![EditCommand::InsertChar(ch)])
            }
            _ => ReedlineEvent::None,
        }
    }
}
impl Default for Helix {
    fn default() -> Self {
        Self {
            insert_keybindings: default_helix_insert_keybindings(),
            normal_keybindings: default_helix_normal_keybindings(),
            select_keybindings: default_helix_select_keybindings(),
            mode: HelixMode::Insert,
            count: None,
            pending: None,
            menu_open: false,
        }
    }
}

/// Complete a pending sequence
fn complete_pending(pending: Pending, count: usize, key: KeyEvent) -> Outcome {
    let ch = match key.code {
        KeyCode::Char(ch) if is_text_char(key.modifiers) => ch,
        _ => return Outcome::Reject,
    };

    match pending {
        Pending::Find { direction, stop } => exec(
            count,
            Verb::SelectingMotion(MotionTarget::Find {
                ch,
                direction,
                stop,
            }),
            None,
        ),
        Pending::Replace => exec(count, Verb::OnSelection(Op::Replace(ch)), None),
        Pending::Goto => {
            let target = match ch {
                'h' => MotionTarget::LineEdge(Direction::Backward),
                'l' => MotionTarget::LineEdge(Direction::Forward),
                'g' => MotionTarget::BufferEdge(Direction::Backward),
                'e' => MotionTarget::BufferEdge(Direction::Forward),
                's' => MotionTarget::LineStartNonBlank,
                _ => return Outcome::Reject,
            };
            exec(count, Verb::CollapsingMotion(target), None)
        }
        Pending::MatchStepOne => {
            let target = match ch {
                // A count would only bounce between the two brackets, so
                // helix ignores it.
                'm' => {
                    return exec(
                        1,
                        Verb::CollapsingMotion(MotionTarget::MatchingBracket),
                        None,
                    )
                }
                'a' => MatchAction::Around,
                'i' => MatchAction::Inner,
                's' => MatchAction::Set,
                'd' => MatchAction::Delete,
                'r' => MatchAction::Replace,
                _ => return Outcome::Reject,
            };
            Outcome::Absorb(Pending::MatchStepTwo(target))
        }
        Pending::MatchStepTwo(action) => {
            // `m` names the closest pair, except after `ms`, which has to know
            // what to insert and takes it as a literal `m` pair, as upstream.
            let text_object = if ch == 'm' && !matches!(action, MatchAction::Set) {
                Some(TextObjectType::AnyPair)
            } else {
                TextObjectType::from_char(ch)
            };
            let Some(text_object) = text_object else {
                return Outcome::Reject;
            };
            let edits_pair = !matches!(action, MatchAction::Inner | MatchAction::Around);
            if edits_pair && !text_object.is_pair() {
                return Outcome::Reject;
            }
            if matches!(action, MatchAction::Replace) {
                return Outcome::Absorb(Pending::MatchReplace(text_object));
            }
            exec(
                count,
                Verb::Match(Match {
                    text_object,
                    text_object2: None,
                    action,
                }),
                None,
            )
        }
        Pending::MatchReplace(old) => {
            // The new pair is inserted, so it needs its characters.
            let Some(new) = TextObjectType::from_char(ch).filter(|new| new.to_chars().is_some())
            else {
                return Outcome::Reject;
            };

            exec(
                count,
                Verb::Match(Match {
                    text_object: old,
                    text_object2: Some(new),
                    action: MatchAction::Replace,
                }),
                None,
            )
        }
        // Each mirrors its plain twin, `next_mode` included. One selection
        // makes upstream's "all selections" `y` and "main selection" `Y` the
        // same command.
        #[cfg(feature = "system_clipboard")]
        Pending::Space => {
            let verb = match ch {
                'y' | 'Y' => Verb::OnSelection(Op::YankSystem),
                'p' => Verb::PasteSystem(Direction::Forward),
                'P' => Verb::PasteSystem(Direction::Backward),
                'R' => Verb::OnSelection(Op::ReplaceWithSystem),
                _ => return Outcome::Reject,
            };
            exec(count, verb, Some(HelixMode::Normal))
        }
    }
}

/// Interpret a state
///
/// `count` stays `Option` so a typed `1` is distinguishable from no count;
/// only the goto prefix cares.
fn interpret(mode: HelixMode, count: Option<usize>, key: KeyEvent) -> Outcome {
    // Reject any non-typeable char. Alt-modified keys reach the keybinding table
    // in `dispatch` instead, which is where `Alt-d` and ``Alt-` `` are bound.
    if let KeyCode::Char(_) = key.code {
        if !is_plain_char(key.modifiers) {
            return Outcome::Reject;
        }
    }
    // Helix reads `3gg` as "go to line 3", which has no `MotionTarget` yet, so
    // a counted `g` falls through to the reject arm rather than acting as `gg`.
    if key.code == KeyCode::Char('g') && count.is_none() {
        return Outcome::Absorb(Pending::Goto);
    }
    let count = count.unwrap_or(1);
    match key.code {
        KeyCode::Char(ch) => match ch {
            'f' => Outcome::Absorb(Pending::Find {
                direction: Direction::Forward,
                stop: FindStop::On,
            }),
            'F' => Outcome::Absorb(Pending::Find {
                direction: Direction::Backward,
                stop: FindStop::On,
            }),
            't' => Outcome::Absorb(Pending::Find {
                direction: Direction::Forward,
                stop: FindStop::Before,
            }),
            'T' => Outcome::Absorb(Pending::Find {
                direction: Direction::Backward,
                stop: FindStop::Before,
            }),
            'r' => Outcome::Absorb(Pending::Replace),
            'm' => Outcome::Absorb(Pending::MatchStepOne),
            // Without the feature there is no clipboard to reach, so `Space`
            // falls through to the reject arm.
            #[cfg(feature = "system_clipboard")]
            ' ' => Outcome::Absorb(Pending::Space),
            'w' => exec(
                count,
                Verb::SelectingMotion(word(WordKind::Word, WordEdge::Start, Direction::Forward)),
                None,
            ),
            'b' => exec(
                count,
                Verb::SelectingMotion(word(WordKind::Word, WordEdge::Start, Direction::Backward)),
                None,
            ),
            'e' => exec(
                count,
                Verb::SelectingMotion(word(WordKind::Word, WordEdge::End, Direction::Forward)),
                None,
            ),
            'W' => exec(
                count,
                Verb::SelectingMotion(word(
                    WordKind::LongWord,
                    WordEdge::Start,
                    Direction::Forward,
                )),
                None,
            ),
            'B' => exec(
                count,
                Verb::SelectingMotion(word(
                    WordKind::LongWord,
                    WordEdge::Start,
                    Direction::Backward,
                )),
                None,
            ),
            'E' => exec(
                count,
                Verb::SelectingMotion(word(WordKind::LongWord, WordEdge::End, Direction::Forward)),
                None,
            ),
            'l' => exec(count, Verb::GraphemeOrMenu(Direction::Forward), None),
            'h' => exec(count, Verb::GraphemeOrMenu(Direction::Backward), None),
            'j' => exec(count, Verb::LineOrHistory(Direction::Forward), None),
            'k' => exec(count, Verb::LineOrHistory(Direction::Backward), None),
            'x' => exec(count, Verb::SelectLine, None),
            '%' => exec(count, Verb::SelectAll, None),
            '~' => exec(count, Verb::OnSelection(Op::Switchcase), None),
            '`' => exec(count, Verb::OnSelection(Op::Lowercase), None),
            // Insert at the line's first non-blank, append past its last
            // grapheme. Both collapse first: insert mode rests between
            // graphemes, so the block cursor must not survive the switch.
            'I' => exec(
                count,
                Verb::CollapsingMotion(MotionTarget::LineStartNonBlank),
                Some(HelixMode::Insert),
            ),
            'A' => exec(
                count,
                Verb::CollapsingMotion(MotionTarget::LineEdge(Direction::Forward)),
                Some(HelixMode::Insert),
            ),
            'v' => match mode {
                HelixMode::Normal => exec(count, Verb::ChangeMode, Some(HelixMode::Select)),
                HelixMode::Select => exec(count, Verb::ChangeMode, Some(HelixMode::Normal)),
                _ => Outcome::Reject,
            },
            'i' => exec(
                count,
                Verb::Collapse(Direction::Backward),
                Some(HelixMode::Insert),
            ),
            'a' => exec(
                count,
                Verb::Collapse(Direction::Forward),
                Some(HelixMode::Insert),
            ),
            'd' => exec(count, Verb::OnSelection(Op::Cut), Some(HelixMode::Normal)),
            'c' => exec(
                count,
                Verb::OnSelection(Op::Change),
                Some(HelixMode::Insert),
            ),
            'y' => exec(count, Verb::OnSelection(Op::Yank), Some(HelixMode::Normal)),
            'R' => exec(
                count,
                Verb::OnSelection(Op::ReplaceWithYanked),
                Some(HelixMode::Normal),
            ),
            'o' => exec(
                count,
                Verb::OpenLine(Direction::Forward),
                Some(HelixMode::Insert),
            ),
            'O' => exec(
                count,
                Verb::OpenLine(Direction::Backward),
                Some(HelixMode::Insert),
            ),
            'u' => exec(count, Verb::Undo, None),
            'U' => exec(count, Verb::Redo, None),
            'p' => exec(
                count,
                Verb::Paste(Direction::Forward),
                Some(HelixMode::Normal),
            ),
            'P' => exec(
                count,
                Verb::Paste(Direction::Backward),
                Some(HelixMode::Normal),
            ),
            _ => Outcome::Reject,
        },
        KeyCode::Enter => exec(count, Verb::Submit, Some(HelixMode::Insert)),
        // Esc deviates from helix, which keeps the selection in normal mode:
        // the single engine-level `Esc` event both dismisses menus and clears
        // the selection, and with `;` not yet bound it is also the only way to
        // drop a selection.
        KeyCode::Esc => match mode {
            HelixMode::Normal => exec(count, Verb::Deselect, None),
            HelixMode::Select => exec(count, Verb::ChangeMode, Some(HelixMode::Normal)),
            HelixMode::Insert => Outcome::Reject,
        },
        _ => Outcome::Reject,
    }
}

/// The edit event running `command` against the system clipboard.
#[cfg(feature = "system_clipboard")]
fn on_system_clipboard(command: EditCommand) -> ReedlineEvent {
    ReedlineEvent::Edit(vec![EditCommand::OnSystemClipboard(Box::new(command))])
}

/// Lowers an `Action` onto `ReedlineEvent`
fn lower(action: Action, mode: HelixMode) -> ReedlineEvent {
    let event = match action.verb {
        // The two motion verbs differ only in what normal mode does with the
        // span; select mode extends either way.
        Verb::SelectingMotion(target) | Verb::CollapsingMotion(target) => match mode {
            HelixMode::Normal => action.repeated(match action.verb {
                Verb::SelectingMotion(_) => EditCommand::Select(target),
                _ => EditCommand::Move(target),
            }),
            HelixMode::Select => action.repeated(EditCommand::Extend(target)),
            HelixMode::Insert => {
                // unreachable at runtime: dispatch guards against insert mode
                ReedlineEvent::None
            }
        },
        Verb::OnSelection(op) => match op {
            // Helix has no linewise register: `d` and `c` cut exactly the
            // selection, whatever it spans. They differ only in `next_mode`,
            // which `interpret` already set.
            Op::Cut | Op::Change => ReedlineEvent::Edit(vec![EditCommand::CutSelection {
                granularity: Granularity::CharWise,
            }]),
            Op::Yank => ReedlineEvent::Edit(vec![EditCommand::CopySelection]),
            Op::Replace(ch) => ReedlineEvent::Edit(vec![EditCommand::ReplaceChar(ch)]),
            Op::Switchcase => ReedlineEvent::Edit(vec![EditCommand::SwitchcaseSelection]),
            Op::Lowercase => ReedlineEvent::Edit(vec![EditCommand::LowercaseSelection]),
            Op::ReplaceWithYanked => ReedlineEvent::Edit(vec![EditCommand::ReplaceSelection {
                count: action.count,
            }]),
            // Not `OnSystemClipboard(CopySelection)`: that would fill the cut
            // buffer too, and helix writes the `+` register alone.
            #[cfg(feature = "system_clipboard")]
            Op::YankSystem => ReedlineEvent::Edit(vec![EditCommand::CopySelectionSystem]),
            #[cfg(feature = "system_clipboard")]
            Op::ReplaceWithSystem => on_system_clipboard(EditCommand::ReplaceSelection {
                count: action.count,
            }),
        },
        Verb::Collapse(dir) => ReedlineEvent::Edit(vec![EditCommand::CollapseSelection(dir)]),
        // Only the first open seeks; the rest go *above* the blank line it just
        // made. A repeated `InsertNewlineBelow` would find no `\n` past that
        // line and append at the buffer end, and a plain `InsertNewline` would
        // delete the resting selection, which under `BlockOverNewline` always
        // covers a grapheme.
        Verb::OpenLine(direction) => {
            let first = match direction {
                Direction::Forward => EditCommand::InsertNewlineBelow,
                Direction::Backward => EditCommand::InsertNewlineAbove,
            };
            let mut cmds = vec![first];
            cmds.resize(action.count, EditCommand::InsertNewlineAbove);
            ReedlineEvent::Edit(cmds)
        }
        Verb::Undo => action.repeated(EditCommand::Undo),
        Verb::Redo => action.repeated(EditCommand::Redo),
        // Upstream's `paste_impl` selects what it pasted in normal mode only;
        // from select mode the selection stays where it was.
        Verb::Paste(direction) => ReedlineEvent::Edit(vec![EditCommand::PasteAtSelectionEdge {
            direction,
            count: action.count,
            select_pasted: mode == HelixMode::Normal,
        }]),
        #[cfg(feature = "system_clipboard")]
        Verb::PasteSystem(direction) => on_system_clipboard(EditCommand::PasteAtSelectionEdge {
            direction,
            count: action.count,
            select_pasted: mode == HelixMode::Normal,
        }),
        // Each press grows the selection one line, thus a count is just the
        // command repeated: it re-reads the selection every time.
        Verb::SelectAll => ReedlineEvent::Edit(vec![EditCommand::SelectAll]),
        Verb::SelectLine => action.repeated(EditCommand::SelectLine),
        Verb::Match(m) => match m.action {
            MatchAction::Inner => action.repeated(EditCommand::SelectTextObject(TextObject {
                scope: TextObjectScope::Inner,
                object_type: m.text_object,
                check_next: false,
            })),
            MatchAction::Around => action.repeated(EditCommand::SelectTextObject(TextObject {
                scope: TextObjectScope::Around,
                object_type: m.text_object,
                check_next: false,
            })),
            MatchAction::Set => ReedlineEvent::Edit(vec![EditCommand::AddTextObject {
                text_object: m.text_object,
            }]),
            MatchAction::Delete => ReedlineEvent::Edit(vec![EditCommand::RemoveTextObject {
                text_object: m.text_object,
            }]),
            MatchAction::Replace => {
                let Some(new) = m.text_object2 else {
                    // Should not happened, but just in case...
                    return ReedlineEvent::None;
                };
                ReedlineEvent::Edit(vec![EditCommand::ReplaceTextObject {
                    old: m.text_object,
                    new,
                }])
            }
        },
        Verb::Deselect => ReedlineEvent::Multiple(vec![ReedlineEvent::Esc, ReedlineEvent::Repaint]),
        Verb::ChangeMode => ReedlineEvent::None,
        // `Up`/`Down` already carry the whole rule: move by line while another
        // line is there, walk history at the buffer edge, and prefix-search it
        // when the caret sits at the buffer end. A menu takes the keys first, or
        // `j` would move the caret out from under an open one.
        //
        // Select mode extends by line instead and never reaches history, which
        // would replace the buffer the selection is anchored in. `Multiple`
        // carries the count, since `repeated` only multiplies `EditCommand`s.
        Verb::LineOrHistory(direction) => {
            let event = match mode {
                // `MoveLine*`, not `Extend(MotionTarget::Line)`: the target lands
                // on the line *start*, while `line_down_target` keeps the column,
                // so only this reaches the grapheme normal mode would land on.
                HelixMode::Select => ReedlineEvent::Edit(vec![match direction {
                    Direction::Forward => EditCommand::MoveLineDown { select: true },
                    Direction::Backward => EditCommand::MoveLineUp { select: true },
                }]),
                _ => ReedlineEvent::UntilFound(match direction {
                    Direction::Forward => vec![ReedlineEvent::MenuDown, ReedlineEvent::Down],
                    Direction::Backward => vec![ReedlineEvent::MenuUp, ReedlineEvent::Up],
                }),
            };
            ReedlineEvent::Multiple(vec![event; action.count])
        }
        // As `j`/`k`, and as vi's `h`/`l` and the arrow keys: an open menu takes
        // the key first, and `l` takes a history hint before that (#1185). Select
        // mode only extends, since accepting a hint inserts text.
        Verb::GraphemeOrMenu(direction) => {
            let target = MotionTarget::Grapheme(direction);
            if mode == HelixMode::Select {
                action.repeated(EditCommand::Extend(target))
            } else {
                let motion = ReedlineEvent::Edit(vec![EditCommand::Move(target)]);
                let step = ReedlineEvent::UntilFound(match direction {
                    Direction::Forward => vec![
                        ReedlineEvent::HistoryHintComplete,
                        ReedlineEvent::MenuRight,
                        motion,
                    ],
                    Direction::Backward => vec![ReedlineEvent::MenuLeft, motion],
                });
                ReedlineEvent::Multiple(vec![step; action.count])
            }
        }
        // Collapse forward first, as `a` does. The resting selection outlives the
        // `next_mode` flip to insert, so `InsertNewline` on incomplete input
        // opens with `delete_selection` and eats the covered grapheme, and
        // `submit_buffer`'s final repaint leaves the selection highlight in the
        // scrollback. Forward specifically: the break belongs *past* the covered
        // grapheme, where `Deselect` would land before it and vi's `MoveRight`
        // one beyond, since a helix head already sits on the far edge.
        Verb::Submit => {
            return ReedlineEvent::Multiple(vec![
                ReedlineEvent::Edit(vec![EditCommand::CollapseSelection(Direction::Forward)]),
                ReedlineEvent::Enter,
            ]);
        }
    };

    if action.next_mode.is_some() {
        ReedlineEvent::Multiple(vec![event, ReedlineEvent::Repaint])
    } else {
        event
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{ReedlineRawEvent, TextObjectBracket};
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> ReedlineRawEvent {
        ReedlineRawEvent::try_from(Event::Key(KeyEvent::new(code, modifiers))).unwrap()
    }

    fn chr(c: char) -> ReedlineRawEvent {
        let modifiers = if c.is_ascii_uppercase() {
            KeyModifiers::SHIFT
        } else {
            KeyModifiers::NONE
        };
        key(KeyCode::Char(c), modifiers)
    }

    fn kev(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn normal() -> Helix {
        Helix {
            mode: HelixMode::Normal,
            ..Default::default()
        }
    }

    fn w() -> MotionTarget {
        word(WordKind::Word, WordEdge::Start, Direction::Forward)
    }

    // ---- insert path ----

    #[test]
    fn defaults_to_insert_and_inserts_chars() {
        let mut helix = Helix::default();
        assert_eq!(
            helix.edit_mode(),
            PromptEditMode::Helix(PromptHelixMode::Insert)
        );
        assert_eq!(
            helix.parse_event(chr('a')),
            ReedlineEvent::Edit(vec![EditCommand::InsertChar('a')])
        );
    }

    #[test]
    fn insert_accepts_altgr_chars() {
        let mut helix = Helix::default();
        assert_eq!(
            helix.parse_event(key(
                KeyCode::Char('µ'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            )),
            ReedlineEvent::Edit(vec![EditCommand::InsertChar('µ')])
        );
    }

    #[test]
    fn insert_esc_enters_normal() {
        let mut helix = Helix::default();
        assert_eq!(
            helix.parse_event(key(KeyCode::Esc, KeyModifiers::NONE)),
            ReedlineEvent::Multiple(vec![ReedlineEvent::Esc, ReedlineEvent::Repaint])
        );
        assert_eq!(helix.mode, HelixMode::Normal);
    }

    #[test]
    fn insert_enter_submits_only_without_modifiers() {
        let mut helix = Helix::default();
        assert_eq!(
            helix.parse_event(key(KeyCode::Enter, KeyModifiers::NONE)),
            ReedlineEvent::Enter
        );
        // unbound Enter chords must not submit
        assert_eq!(
            helix.parse_event(key(KeyCode::Enter, KeyModifiers::CONTROL)),
            ReedlineEvent::None
        );
    }

    // ---- motions ----

    #[rstest]
    #[case('w', WordKind::Word, WordEdge::Start, Direction::Forward)]
    #[case('W', WordKind::LongWord, WordEdge::Start, Direction::Forward)]
    #[case('e', WordKind::Word, WordEdge::End, Direction::Forward)]
    #[case('E', WordKind::LongWord, WordEdge::End, Direction::Forward)]
    #[case('b', WordKind::Word, WordEdge::Start, Direction::Backward)]
    #[case('B', WordKind::LongWord, WordEdge::Start, Direction::Backward)]
    fn word_motions_select_in_normal_mode(
        #[case] c: char,
        #[case] kind: WordKind,
        #[case] edge: WordEdge,
        #[case] direction: Direction,
    ) {
        let mut helix = normal();
        assert_eq!(
            helix.parse_event(chr(c)),
            ReedlineEvent::Edit(vec![EditCommand::Select(word(kind, edge, direction))])
        );
    }

    #[rstest]
    #[case("mi(", EditCommand::SelectTextObject(TextObject {
        scope: TextObjectScope::Inner,
        object_type: TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        check_next: false,
    }))]
    #[case("ma(", EditCommand::SelectTextObject(TextObject {
        scope: TextObjectScope::Around,
        object_type: TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        check_next: false,
    }))]
    #[case("ms(", EditCommand::AddTextObject{text_object: TextObjectType::Brackets(TextObjectBracket::Parenthesis)})]
    #[case("md(", EditCommand::RemoveTextObject{text_object: TextObjectType::Brackets(TextObjectBracket::Parenthesis)})]
    #[case("mr([", EditCommand::ReplaceTextObject{old: TextObjectType::Brackets(TextObjectBracket::Parenthesis), new: TextObjectType::Brackets(TextObjectBracket::SquareBracket)})]
    #[case("mim", EditCommand::SelectTextObject(TextObject {
        scope: TextObjectScope::Inner,
        object_type: TextObjectType::AnyPair,
        check_next: false,
    }))]
    #[case("mam", EditCommand::SelectTextObject(TextObject {
        scope: TextObjectScope::Around,
        object_type: TextObjectType::AnyPair,
        check_next: false,
    }))]
    #[case("mdm", EditCommand::RemoveTextObject{text_object: TextObjectType::AnyPair})]
    #[case("mrm[", EditCommand::ReplaceTextObject{old: TextObjectType::AnyPair, new: TextObjectType::Brackets(TextObjectBracket::SquareBracket)})]
    #[case("msm", EditCommand::AddTextObject{text_object: TextObjectType::Pair { left: 'm', right: 'm' }})]
    fn match_in_normal_mode(#[case] inputs: &str, #[case] expected_event: EditCommand) {
        let mut helix = normal();
        for c in inputs[0..inputs.len() - 1].chars() {
            assert_eq!(helix.parse_event(chr(c)), ReedlineEvent::None);
        }
        let Some(c) = inputs.chars().last() else {
            unreachable!();
        };
        assert_eq!(
            helix.parse_event(chr(c)),
            ReedlineEvent::Edit(vec![expected_event])
        );
    }

    #[rstest]
    #[case("msw")]
    #[case("mdw")]
    #[case("mrw")]
    #[case("mr(w")]
    fn match_rejects_a_word_where_it_edits_a_pair(#[case] inputs: &str) {
        let mut helix = normal();
        let events: Vec<_> = inputs.chars().map(|c| helix.parse_event(chr(c))).collect();
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, ReedlineEvent::Edit(_))),
            "{inputs} produced {events:?}"
        );
    }

    #[test]
    fn word_motion_extends_in_select_mode() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('v'));
        assert_eq!(
            helix.parse_event(chr('w')),
            ReedlineEvent::Edit(vec![EditCommand::Extend(w())])
        );
    }

    /// What normal-mode `l` emits per count step: take a history hint, else
    /// step an open menu, else move.
    fn l_step() -> ReedlineEvent {
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::HistoryHintComplete,
            ReedlineEvent::MenuRight,
            ReedlineEvent::Edit(vec![EditCommand::Move(MotionTarget::Grapheme(
                Direction::Forward,
            ))]),
        ])
    }

    /// What normal-mode `h` emits per count step: step an open menu, else move.
    fn h_step() -> ReedlineEvent {
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::MenuLeft,
            ReedlineEvent::Edit(vec![EditCommand::Move(MotionTarget::Grapheme(
                Direction::Backward,
            ))]),
        ])
    }

    #[test]
    fn h_and_l_fall_back_in_normal_extend_in_select() {
        let mut helix = normal();
        assert_eq!(
            helix.parse_event(chr('h')),
            ReedlineEvent::Multiple(vec![h_step()])
        );
        assert_eq!(
            helix.parse_event(chr('l')),
            ReedlineEvent::Multiple(vec![l_step()])
        );
        let _ = helix.parse_event(chr('v'));
        assert_eq!(
            helix.parse_event(chr('h')),
            ReedlineEvent::Edit(vec![EditCommand::Extend(MotionTarget::Grapheme(
                Direction::Backward
            ))])
        );
        assert_eq!(
            helix.parse_event(chr('l')),
            ReedlineEvent::Edit(vec![EditCommand::Extend(MotionTarget::Grapheme(
                Direction::Forward
            ))])
        );
    }

    #[test]
    fn counted_l_repeats_the_fallback_chain() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('2'));
        assert_eq!(
            helix.parse_event(chr('l')),
            ReedlineEvent::Multiple(vec![l_step(), l_step()])
        );
    }

    // ---- counts ----

    #[test]
    fn count_repeats_motion() {
        let mut helix = normal();
        assert_eq!(helix.parse_event(chr('3')), ReedlineEvent::None);
        assert_eq!(
            helix.parse_event(chr('w')),
            ReedlineEvent::Edit(vec![EditCommand::Select(w()); 3])
        );
        assert_eq!(helix.count, None);
    }

    #[test]
    fn x_selects_a_line_once_per_count() {
        // Repeating composes here: each application re-reads the selection and
        // grows it by one line.
        let mut helix = normal();
        assert_eq!(
            helix.parse_event(chr('x')),
            ReedlineEvent::Edit(vec![EditCommand::SelectLine])
        );
        assert_eq!(helix.parse_event(chr('3')), ReedlineEvent::None);
        assert_eq!(
            helix.parse_event(chr('x')),
            ReedlineEvent::Edit(vec![EditCommand::SelectLine; 3])
        );
    }

    #[test]
    fn count_accumulates_digits() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('1'));
        let _ = helix.parse_event(chr('2'));
        assert_eq!(
            helix.parse_event(chr('w')),
            ReedlineEvent::Edit(vec![EditCommand::Select(w()); 12])
        );
    }

    #[test]
    fn leading_zero_is_not_a_count() {
        let mut helix = normal();
        assert_eq!(helix.parse_event(chr('0')), ReedlineEvent::None);
        assert_eq!(
            helix.parse_event(chr('w')),
            ReedlineEvent::Edit(vec![EditCommand::Select(w())])
        );
    }

    #[test]
    fn a_bound_chord_ends_a_live_count() {
        // #693 lets live sequence state win over the table so a binding cannot
        // hijack an argument. A `Ctrl` chord is no argument, so it fires, and
        // `Ctrl-C` after a count is not swallowed.
        let mut helix = normal();
        let _ = helix.parse_event(chr('3'));
        assert_eq!(
            helix.parse_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            ReedlineEvent::CtrlC
        );
        // the chord killed the count
        assert_eq!(
            helix.parse_event(chr('w')),
            ReedlineEvent::Edit(vec![EditCommand::Select(w())])
        );
    }

    #[test]
    fn ctrl_c_uses_common_control_binding() {
        let mut helix = normal();
        assert_eq!(
            helix.parse_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            ReedlineEvent::CtrlC
        );
    }

    // ---- the select-mode keybinding table ----

    #[test]
    fn select_mode_consults_its_own_table() {
        // Arrows mirror their modal siblings: `l` extends by grapheme, `k`
        // moves by line without reaching menus or history.
        let mut helix = normal();
        let _ = helix.parse_event(chr('v'));
        assert_eq!(
            helix.parse_event(key(KeyCode::Right, KeyModifiers::NONE)),
            ReedlineEvent::Edit(vec![EditCommand::Extend(MotionTarget::Grapheme(
                Direction::Forward
            ))])
        );
        assert_eq!(
            helix.parse_event(key(KeyCode::Up, KeyModifiers::NONE)),
            ReedlineEvent::Edit(vec![EditCommand::MoveLineUp { select: true }])
        );
    }

    #[test]
    fn normal_mode_arrows_keep_menu_navigation() {
        // The select table must not leak into normal mode, where an open menu
        // takes the arrows first.
        let mut helix = normal();
        assert_eq!(
            helix.parse_event(key(KeyCode::Left, KeyModifiers::NONE)),
            ReedlineEvent::UntilFound(vec![ReedlineEvent::MenuLeft, ReedlineEvent::Left])
        );
    }

    #[test]
    fn mm_moves_to_the_matching_bracket_and_extends_in_select_mode() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('m'));
        assert_eq!(
            helix.parse_event(chr('m')),
            ReedlineEvent::Edit(vec![EditCommand::Move(MotionTarget::MatchingBracket)])
        );
        let _ = helix.parse_event(chr('v'));
        let _ = helix.parse_event(chr('m'));
        assert_eq!(
            helix.parse_event(chr('m')),
            ReedlineEvent::Edit(vec![EditCommand::Extend(MotionTarget::MatchingBracket)])
        );
    }

    #[test]
    fn select_mode_backspace_extends() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('v'));
        assert_eq!(
            helix.parse_event(key(KeyCode::Backspace, KeyModifiers::NONE)),
            ReedlineEvent::Edit(vec![EditCommand::Extend(MotionTarget::Grapheme(
                Direction::Backward
            ))])
        );
    }

    #[test]
    fn select_mode_home_and_end_extend_to_the_line_edges() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('v'));
        assert_eq!(
            helix.parse_event(key(KeyCode::Home, KeyModifiers::NONE)),
            ReedlineEvent::Edit(vec![EditCommand::Extend(MotionTarget::LineEdge(
                Direction::Backward
            ))])
        );
        assert_eq!(
            helix.parse_event(key(KeyCode::End, KeyModifiers::NONE)),
            ReedlineEvent::Edit(vec![EditCommand::Extend(MotionTarget::LineEdge(
                Direction::Forward
            ))])
        );
    }

    #[test]
    fn custom_select_table_shadows_the_default() {
        let mut bindings = default_helix_select_keybindings();
        bindings.add_binding(
            KeyModifiers::NONE,
            KeyCode::Right,
            ReedlineEvent::ClearScreen,
        );
        let mut helix = Helix {
            mode: HelixMode::Normal,
            ..Default::default()
        }
        .with_select_keybindings(bindings);
        // normal mode still uses the untouched normal table
        assert_eq!(
            helix.parse_event(key(KeyCode::Right, KeyModifiers::NONE)),
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::HistoryHintComplete,
                ReedlineEvent::MenuRight,
                ReedlineEvent::Right,
            ])
        );
        let _ = helix.parse_event(chr('v'));
        assert_eq!(
            helix.parse_event(key(KeyCode::Right, KeyModifiers::NONE)),
            ReedlineEvent::ClearScreen
        );
    }

    // ---- pending sequences ----

    #[test]
    fn find_waits_for_char_then_selects() {
        let mut helix = normal();
        assert_eq!(helix.parse_event(chr('f')), ReedlineEvent::None);
        assert_eq!(
            helix.parse_event(chr('x')),
            ReedlineEvent::Edit(vec![EditCommand::Select(MotionTarget::Find {
                ch: 'x',
                direction: Direction::Forward,
                stop: FindStop::On,
            })])
        );
    }

    #[test]
    fn till_backward_uses_stop_before() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('T'));
        assert_eq!(
            helix.parse_event(chr('a')),
            ReedlineEvent::Edit(vec![EditCommand::Select(MotionTarget::Find {
                ch: 'a',
                direction: Direction::Backward,
                stop: FindStop::Before,
            })])
        );
    }

    #[test]
    fn count_survives_into_pending() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('2'));
        let _ = helix.parse_event(chr('f'));
        let target = MotionTarget::Find {
            ch: 'x',
            direction: Direction::Forward,
            stop: FindStop::On,
        };
        assert_eq!(
            helix.parse_event(chr('x')),
            ReedlineEvent::Edit(vec![EditCommand::Select(target); 2])
        );
    }

    #[test]
    fn find_accepts_altgr_argument() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('f'));
        assert_eq!(
            helix.parse_event(key(
                KeyCode::Char('@'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            )),
            ReedlineEvent::Edit(vec![EditCommand::Select(MotionTarget::Find {
                ch: '@',
                direction: Direction::Forward,
                stop: FindStop::On,
            })])
        );
    }

    #[test]
    fn altgr_char_is_not_a_command() {
        let mut helix = normal();
        assert_eq!(
            helix.parse_event(key(
                KeyCode::Char('w'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            )),
            ReedlineEvent::None
        );
        assert_eq!(helix.pending, None);
    }

    #[test]
    fn replace_waits_for_char() {
        let mut helix = normal();
        assert_eq!(helix.parse_event(chr('r')), ReedlineEvent::None);
        assert_eq!(
            helix.parse_event(chr('z')),
            ReedlineEvent::Edit(vec![EditCommand::ReplaceChar('z')])
        );
    }

    // ---- goto ----

    #[rstest]
    #[case('h', MotionTarget::LineEdge(Direction::Backward))]
    #[case('l', MotionTarget::LineEdge(Direction::Forward))]
    #[case('g', MotionTarget::BufferEdge(Direction::Backward))]
    #[case('e', MotionTarget::BufferEdge(Direction::Forward))]
    fn goto_moves_in_normal_and_extends_in_select(#[case] c: char, #[case] target: MotionTarget) {
        let mut helix = normal();
        assert_eq!(helix.parse_event(chr('g')), ReedlineEvent::None);
        assert_eq!(
            helix.parse_event(chr(c)),
            ReedlineEvent::Edit(vec![EditCommand::Move(target)])
        );

        let _ = helix.parse_event(chr('v'));
        let _ = helix.parse_event(chr('g'));
        assert_eq!(
            helix.parse_event(chr(c)),
            ReedlineEvent::Edit(vec![EditCommand::Extend(target)])
        );
    }

    #[test]
    fn g_absorbs_without_emitting() {
        let mut helix = normal();
        assert_eq!(helix.parse_event(chr('g')), ReedlineEvent::None);
        assert_eq!(helix.pending, Some(Pending::Goto));
    }

    #[rstest]
    #[case('h', MotionTarget::LineEdge(Direction::Backward))]
    #[case('l', MotionTarget::LineEdge(Direction::Forward))]
    #[case('e', MotionTarget::BufferEdge(Direction::Forward))]
    fn goto_shadows_the_bare_binding_for_the_same_key(
        #[case] c: char,
        #[case] target: MotionTarget,
    ) {
        // `dispatch` checks `pending` before the table and before `interpret`.
        let mut helix = normal();
        let bare = helix.parse_event(chr(c));
        assert_ne!(bare, ReedlineEvent::Edit(vec![EditCommand::Move(target)]));

        let _ = helix.parse_event(chr('g'));
        assert_eq!(
            helix.parse_event(chr(c)),
            ReedlineEvent::Edit(vec![EditCommand::Move(target)])
        );
    }

    #[test]
    fn goto_keeps_select_mode() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('v'));
        let _ = helix.parse_event(chr('g'));
        let _ = helix.parse_event(chr('h'));
        assert_eq!(helix.mode, HelixMode::Select);
    }

    #[test]
    fn unbound_goto_target_rejects_and_clears() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('g'));
        assert_eq!(helix.parse_event(chr('z')), ReedlineEvent::None);
        assert_eq!(helix.pending, None);
        // the machine is usable again, not stuck holding the prefix
        assert_eq!(
            helix.parse_event(chr('w')),
            ReedlineEvent::Edit(vec![EditCommand::Select(w())])
        );
    }

    #[test]
    fn esc_cancels_pending_goto() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('g'));
        let _ = helix.parse_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(helix.pending, None);
        // `h` is a grapheme step again, not a goto target
        assert_eq!(
            helix.parse_event(chr('h')),
            ReedlineEvent::Multiple(vec![h_step()])
        );
    }

    #[test]
    fn a_live_count_rejects_the_goto_prefix() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('3'));
        assert_eq!(helix.parse_event(chr('g')), ReedlineEvent::None);
        assert_eq!(helix.pending, None);
        assert_eq!(helix.count, None);
        assert_eq!(helix.parse_event(chr('g')), ReedlineEvent::None);
        assert_eq!(helix.pending, Some(Pending::Goto));
    }

    #[test]
    fn a_typed_one_is_still_a_count() {
        // `unwrap_or(1)` here would make `1gg` silently become `gg`.
        let mut helix = normal();
        let _ = helix.parse_event(chr('1'));
        assert_eq!(helix.count, Some(1));
        assert_eq!(helix.parse_event(chr('g')), ReedlineEvent::None);
        assert_eq!(helix.pending, None);
    }

    #[test]
    fn esc_cancels_pending_sequence() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('2'));
        let _ = helix.parse_event(chr('f'));
        let _ = helix.parse_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(helix.count, None);
        assert_eq!(helix.pending, None);
        // the next key is interpreted fresh, not as a find argument
        assert_eq!(
            helix.parse_event(chr('w')),
            ReedlineEvent::Edit(vec![EditCommand::Select(w())])
        );
    }

    #[test]
    fn esc_leaves_select_mode_with_a_pending_prefix() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('v'));
        assert_eq!(helix.mode, HelixMode::Select);
        assert_eq!(helix.parse_event(chr('g')), ReedlineEvent::None);
        assert_eq!(helix.pending, Some(Pending::Goto));
        let _ = helix.parse_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(helix.mode, HelixMode::Normal);
        assert_eq!(helix.pending, None);
        assert_eq!(helix.count, None);
    }

    #[test]
    fn esc_deselects_with_a_pending_prefix() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('f'));
        assert_eq!(
            helix.parse_event(key(KeyCode::Esc, KeyModifiers::NONE)),
            ReedlineEvent::Multiple(vec![ReedlineEvent::Esc, ReedlineEvent::Repaint])
        );
        assert_eq!(helix.pending, None);
        assert_eq!(helix.count, None);
    }

    // ---- operators and mode transitions ----

    #[rstest]
    #[case('d', Op::Cut, Some(HelixMode::Normal))]
    #[case('c', Op::Change, Some(HelixMode::Insert))]
    #[case('y', Op::Yank, Some(HelixMode::Normal))]
    fn operator_next_mode_is_mode_independent(
        #[case] c: char,
        #[case] op: Op,
        #[case] next_mode: Option<HelixMode>,
    ) {
        // operators leave select mode; `next_mode` must not depend on where
        // they started (this is where the copy-paste bugs lived)
        for mode in [HelixMode::Normal, HelixMode::Select] {
            assert_eq!(
                interpret(mode, None, kev(KeyCode::Char(c), KeyModifiers::NONE)),
                Outcome::Execute(Action {
                    count: 1,
                    verb: Verb::OnSelection(op),
                    next_mode,
                })
            );
        }
    }

    #[rstest]
    #[case('i', Direction::Backward)]
    #[case('a', Direction::Forward)]
    fn insert_entries_collapse_to_an_edge(#[case] c: char, #[case] direction: Direction) {
        for mode in [HelixMode::Normal, HelixMode::Select] {
            assert_eq!(
                interpret(mode, None, kev(KeyCode::Char(c), KeyModifiers::NONE)),
                Outcome::Execute(Action {
                    count: 1,
                    verb: Verb::Collapse(direction),
                    next_mode: Some(HelixMode::Insert),
                })
            );
        }
    }

    #[test]
    fn v_toggles_between_normal_and_select() {
        assert_eq!(
            interpret(
                HelixMode::Normal,
                None,
                kev(KeyCode::Char('v'), KeyModifiers::NONE)
            ),
            Outcome::Execute(Action {
                count: 1,
                verb: Verb::ChangeMode,
                next_mode: Some(HelixMode::Select),
            })
        );
        assert_eq!(
            interpret(
                HelixMode::Select,
                None,
                kev(KeyCode::Char('v'), KeyModifiers::NONE)
            ),
            Outcome::Execute(Action {
                count: 1,
                verb: Verb::ChangeMode,
                next_mode: Some(HelixMode::Normal),
            })
        );
    }

    #[test]
    fn esc_deselects_in_normal_and_leaves_select() {
        assert_eq!(
            interpret(
                HelixMode::Normal,
                None,
                kev(KeyCode::Esc, KeyModifiers::NONE)
            ),
            Outcome::Execute(Action {
                count: 1,
                verb: Verb::Deselect,
                next_mode: None,
            })
        );
        assert_eq!(
            interpret(
                HelixMode::Select,
                None,
                kev(KeyCode::Esc, KeyModifiers::NONE)
            ),
            Outcome::Execute(Action {
                count: 1,
                verb: Verb::ChangeMode,
                next_mode: Some(HelixMode::Normal),
            })
        );
    }

    #[test]
    fn operators_leave_select_mode() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('v'));
        assert_eq!(
            helix.parse_event(chr('d')),
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::Edit(vec![EditCommand::CutSelection {
                    granularity: Granularity::CharWise,
                }]),
                ReedlineEvent::Repaint,
            ])
        );
        assert_eq!(helix.mode, HelixMode::Normal);
    }

    #[test]
    fn c_cuts_and_enters_insert() {
        let mut helix = normal();
        assert_eq!(
            helix.parse_event(chr('c')),
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::Edit(vec![EditCommand::CutSelection {
                    granularity: Granularity::CharWise,
                }]),
                ReedlineEvent::Repaint,
            ])
        );
        assert_eq!(helix.mode, HelixMode::Insert);
    }

    #[test]
    fn y_copies_and_stays_normal() {
        let mut helix = normal();
        assert_eq!(
            helix.parse_event(chr('y')),
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::Edit(vec![EditCommand::CopySelection]),
                ReedlineEvent::Repaint,
            ])
        );
        assert_eq!(helix.mode, HelixMode::Normal);
    }

    #[test]
    fn esc_in_normal_deselects() {
        let mut helix = normal();
        assert_eq!(
            helix.parse_event(key(KeyCode::Esc, KeyModifiers::NONE)),
            ReedlineEvent::Multiple(vec![ReedlineEvent::Esc, ReedlineEvent::Repaint])
        );
        assert_eq!(helix.mode, HelixMode::Normal);
    }

    #[test]
    fn esc_returns_from_select_despite_table_binding() {
        // Esc is exempt from the table lookup; the generic Esc binding must
        // not strand select mode
        let mut helix = normal();
        let _ = helix.parse_event(chr('v'));
        let _ = helix.parse_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(helix.mode, HelixMode::Normal);
    }

    #[test]
    fn enter_collapses_then_submits_and_enters_insert() {
        // Enter must still escape the repaint rule: `next_mode` would otherwise
        // append a `Repaint` that the submitting `Enter` never reaches, since
        // the engine returns on the first `Exits`. Asserted on the event rather
        // than driven, since escaping that wrapping is not observable from the
        // editor's state.
        let mut helix = normal();
        assert_eq!(
            helix.parse_event(key(KeyCode::Enter, KeyModifiers::NONE)),
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::Edit(vec![EditCommand::CollapseSelection(Direction::Forward)]),
                ReedlineEvent::Enter,
            ])
        );
        assert_eq!(helix.mode, HelixMode::Insert);
    }

    // ---- undo / redo ----

    #[rstest]
    #[case('u', EditCommand::Undo)]
    #[case('U', EditCommand::Redo)]
    fn undo_redo_lower_to_bare_edits(#[case] c: char, #[case] expected: EditCommand) {
        // `next_mode` is None, so these must escape the repaint wrap in `lower`:
        // no mode indicator changed, and an `Edit` repaints on its own. `U`
        // arrives with SHIFT, which `is_plain_char` accepts.
        let mut helix = normal();
        assert_eq!(
            helix.parse_event(chr(c)),
            ReedlineEvent::Edit(vec![expected])
        );
    }

    #[test]
    fn count_repeats_undo() {
        // This is the reason undo lives in the machine rather than the binding
        // table: `dispatch` only consults the table while no count is live, so a
        // table-bound `u` would give a working `u` and a silently dead `3u`.
        let mut helix = normal();
        let _ = helix.parse_event(chr('3'));
        assert_eq!(
            helix.parse_event(chr('u')),
            ReedlineEvent::Edit(vec![EditCommand::Undo; 3])
        );
        assert_eq!(helix.count, None);
    }

    #[rstest]
    #[case('u', EditCommand::Undo)]
    #[case('U', EditCommand::Redo)]
    fn undo_redo_keep_select_mode(#[case] c: char, #[case] expected: EditCommand) {
        // Select mode is sticky: only operators and Esc leave it, and undo is
        // neither. Asserted on the machine rather than on `interpret`'s
        // `next_mode`, since "the mode survives" is the actual claim.
        let mut helix = normal();
        let _ = helix.parse_event(chr('v'));
        assert_eq!(
            helix.parse_event(chr(c)),
            ReedlineEvent::Edit(vec![expected])
        );
        assert_eq!(helix.mode, HelixMode::Select);
    }

    // ---- paste ----

    #[rstest]
    #[case('p', Direction::Forward)]
    #[case('P', Direction::Backward)]
    fn paste_carries_the_edge_direction(#[case] c: char, #[case] direction: Direction) {
        // `next_mode` is `Some`, so the repaint rule wraps the edit — same shape
        // the operators produce.
        let mut helix = normal();
        assert_eq!(
            helix.parse_event(chr(c)),
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::Edit(vec![EditCommand::PasteAtSelectionEdge {
                    direction,
                    count: 1,
                    select_pasted: true,
                }]),
                ReedlineEvent::Repaint,
            ])
        );
    }

    #[test]
    fn paste_from_select_mode_keeps_the_selection() {
        // Upstream only selects the pasted text when pasting in normal mode.
        let mut helix = normal();
        let _ = helix.parse_event(chr('v'));
        assert_eq!(
            helix.parse_event(chr('p')),
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::Edit(vec![EditCommand::PasteAtSelectionEdge {
                    direction: Direction::Forward,
                    count: 1,
                    select_pasted: false,
                }]),
                ReedlineEvent::Repaint,
            ])
        );
    }

    #[test]
    fn paste_carries_the_count_in_the_command() {
        // Paste must not go through `Action::repeated`: repeating the event
        // re-anchors at each paste, so the selection would end up covering only
        // the last copy. One command carrying 3, not three commands.
        let mut helix = normal();
        let _ = helix.parse_event(chr('3'));
        assert_eq!(
            helix.parse_event(chr('p')),
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::Edit(vec![EditCommand::PasteAtSelectionEdge {
                    direction: Direction::Forward,
                    count: 3,
                    select_pasted: true,
                }]),
                ReedlineEvent::Repaint,
            ])
        );
        assert_eq!(helix.count, None);
    }

    #[rstest]
    #[case('p')]
    #[case('P')]
    fn paste_leaves_select_mode(#[case] c: char) {
        let mut helix = normal();
        let _ = helix.parse_event(chr('v'));
        let _ = helix.parse_event(chr(c));
        assert_eq!(helix.mode, HelixMode::Normal);
    }

    #[rstest]
    #[case('p', KeyModifiers::NONE, Direction::Forward)]
    #[case('P', KeyModifiers::SHIFT, Direction::Backward)]
    fn paste_next_mode_is_mode_independent(
        #[case] c: char,
        #[case] modifiers: KeyModifiers,
        #[case] direction: Direction,
    ) {
        // Like the operators, paste's `next_mode` must not depend on where it
        // started: it returns to normal from select and is inert in normal.
        for mode in [HelixMode::Normal, HelixMode::Select] {
            assert_eq!(
                interpret(mode, None, kev(KeyCode::Char(c), modifiers)),
                Outcome::Execute(Action {
                    count: 1,
                    verb: Verb::Paste(direction),
                    next_mode: Some(HelixMode::Normal),
                })
            );
        }
    }

    #[test]
    fn paste_event_produces_insert_string() {
        let mut helix = Helix::default();
        let paste = ReedlineRawEvent::try_from(Event::Paste("hello".to_string())).unwrap();
        assert_eq!(
            helix.parse_event(paste),
            ReedlineEvent::Edit(vec![EditCommand::InsertString("hello".to_string())])
        );
    }

    // ---- replace with yanked ----

    #[test]
    fn replace_with_yanked_carries_the_count_and_leaves_select_mode() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('v'));
        let _ = helix.parse_event(chr('2'));
        assert_eq!(
            helix.parse_event(chr('R')),
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::Edit(vec![EditCommand::ReplaceSelection { count: 2 }]),
                ReedlineEvent::Repaint,
            ])
        );
        assert_eq!(helix.mode, HelixMode::Normal);
    }

    // ---- system clipboard (`Space` prefix) ----

    #[cfg(feature = "system_clipboard")]
    mod system_clipboard {
        use super::*;
        use pretty_assertions::assert_eq;

        fn yank() -> ReedlineEvent {
            ReedlineEvent::Edit(vec![EditCommand::CopySelectionSystem])
        }

        fn paste(direction: Direction, count: usize) -> ReedlineEvent {
            on_system_clipboard(EditCommand::PasteAtSelectionEdge {
                direction,
                count,
                select_pasted: true,
            })
        }

        fn replace(count: usize) -> ReedlineEvent {
            on_system_clipboard(EditCommand::ReplaceSelection { count })
        }

        #[rstest]
        #[case::yank('y', yank())]
        #[case::yank_main('Y', yank())]
        #[case::paste_after('p', paste(Direction::Forward, 1))]
        #[case::paste_before('P', paste(Direction::Backward, 1))]
        #[case::replace('R', replace(1))]
        fn space_reaches_the_system_clipboard(#[case] c: char, #[case] expected: ReedlineEvent) {
            let mut helix = normal();
            assert_eq!(helix.parse_event(chr(' ')), ReedlineEvent::None);
            assert_eq!(helix.pending, Some(Pending::Space));
            assert_eq!(
                helix.parse_event(chr(c)),
                ReedlineEvent::Multiple(vec![expected, ReedlineEvent::Repaint])
            );
            assert_eq!(helix.pending, None);
        }

        #[rstest]
        #[case::paste('p', paste(Direction::Forward, 3))]
        #[case::replace('R', replace(3))]
        fn count_before_space_rides_in_the_command(
            #[case] c: char,
            #[case] expected: ReedlineEvent,
        ) {
            // As with `3p`: one command carrying 3, so every copy ends up
            // selected.
            let mut helix = normal();
            let _ = helix.parse_event(chr('3'));
            let _ = helix.parse_event(chr(' '));
            assert_eq!(
                helix.parse_event(chr(c)),
                ReedlineEvent::Multiple(vec![expected, ReedlineEvent::Repaint])
            );
            assert_eq!(helix.count, None);
        }

        #[rstest]
        #[case('y')]
        #[case('p')]
        #[case('R')]
        fn space_commands_leave_select_mode(#[case] c: char) {
            let mut helix = normal();
            let _ = helix.parse_event(chr('v'));
            let _ = helix.parse_event(chr(' '));
            let _ = helix.parse_event(chr(c));
            assert_eq!(helix.mode, HelixMode::Normal);
        }

        #[test]
        fn an_unknown_key_after_space_is_dropped() {
            // `w` must not run as a motion once `Space` has claimed it.
            let mut helix = normal();
            let _ = helix.parse_event(chr(' '));
            assert_eq!(helix.parse_event(chr('w')), ReedlineEvent::None);
            assert_eq!(helix.pending, None);
        }

        #[rstest]
        #[case::bare(&[' '])]
        #[case::with_a_count(&['3', ' '])]
        fn esc_drops_a_half_typed_space(#[case] prefix: &[char]) {
            let mut helix = normal();
            for &c in prefix {
                let _ = helix.parse_event(chr(c));
            }
            assert_eq!(helix.pending, Some(Pending::Space));

            let _ = helix.parse_event(key(KeyCode::Esc, KeyModifiers::NONE));

            assert_eq!(helix.pending, None);
            assert_eq!(helix.count, None);
            // The next key is an ordinary one again: a plain yank into the
            // cut buffer, once.
            assert_eq!(
                helix.parse_event(chr('y')),
                ReedlineEvent::Multiple(vec![
                    ReedlineEvent::Edit(vec![EditCommand::CopySelection]),
                    ReedlineEvent::Repaint,
                ])
            );
        }
    }

    #[cfg(not(feature = "system_clipboard"))]
    #[test]
    fn space_is_inert_without_the_system_clipboard() {
        let mut helix = normal();
        assert_eq!(helix.parse_event(chr(' ')), ReedlineEvent::None);
        assert_eq!(helix.pending, None);
        // The next key is an ordinary one again, not a `Space` argument.
        assert_eq!(
            helix.parse_event(chr('y')),
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::Edit(vec![EditCommand::CopySelection]),
                ReedlineEvent::Repaint,
            ])
        );
    }

    // ---- open line ----

    #[rstest]
    #[case('o', EditCommand::InsertNewlineBelow)]
    #[case('O', EditCommand::InsertNewlineAbove)]
    fn open_line_enters_insert(#[case] c: char, #[case] expected: EditCommand) {
        let mut helix = normal();
        assert_eq!(
            helix.parse_event(chr(c)),
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::Edit(vec![expected]),
                ReedlineEvent::Repaint,
            ])
        );
        assert_eq!(helix.mode, HelixMode::Insert);
    }

    #[rstest]
    #[case('o', KeyModifiers::NONE, Direction::Forward)]
    #[case('O', KeyModifiers::SHIFT, Direction::Backward)]
    fn open_line_next_mode_is_mode_independent(
        #[case] c: char,
        #[case] modifiers: KeyModifiers,
        #[case] direction: Direction,
    ) {
        for mode in [HelixMode::Normal, HelixMode::Select] {
            assert_eq!(
                interpret(mode, None, kev(KeyCode::Char(c), modifiers)),
                Outcome::Execute(Action {
                    count: 1,
                    verb: Verb::OpenLine(direction),
                    next_mode: Some(HelixMode::Insert),
                })
            );
        }
    }

    #[test]
    fn count_seeks_once_then_opens_above() {
        let mut helix = normal();
        let _ = helix.parse_event(chr('3'));
        assert_eq!(
            helix.parse_event(chr('o')),
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::Edit(vec![
                    EditCommand::InsertNewlineBelow,
                    EditCommand::InsertNewlineAbove,
                    EditCommand::InsertNewlineAbove,
                ]),
                ReedlineEvent::Repaint,
            ])
        );
        assert_eq!(helix.count, None);
    }

    // ---- switch mode event ----

    #[rstest]
    #[case(PromptHelixMode::Insert, HelixMode::Insert)]
    #[case(PromptHelixMode::Select, HelixMode::Select)]
    #[case(PromptHelixMode::Normal, HelixMode::Normal)]
    fn switch_mode_event_switches_the_machine(
        #[case] target: PromptHelixMode,
        #[case] expected: HelixMode,
    ) {
        let mut helix = normal();
        let status = helix
            .handle_mode_specific_event(ReedlineEvent::SwitchMode(PromptEditMode::Helix(target)));
        assert!(matches!(status, EventStatus::Handled));
        assert_eq!(helix.mode, expected);
    }

    #[test]
    fn switch_mode_event_declines_another_machine() {
        let mut helix = normal();
        let status =
            helix.handle_mode_specific_event(ReedlineEvent::SwitchMode(PromptEditMode::Emacs));
        assert!(matches!(status, EventStatus::Inapplicable));
        assert_eq!(helix.mode, HelixMode::Normal);
    }

    // ---- bindings during a half-typed sequence ----

    /// A key that can be neither part of a count nor a pending argument goes
    /// to the table even mid-sequence, as it does in vi, so a chord like the
    /// demo's F5 is never eaten. The abandoned sequence must not leak into
    /// the next key.
    #[rstest]
    #[case::after_a_count(&['3'])]
    #[case::after_a_pending_find(&['f'])]
    #[case::after_a_pending_goto(&['g'])]
    #[case::after_a_count_and_a_pending_find(&['3', 'f'])]
    fn a_bound_chord_fires_during_a_half_typed_sequence(
        #[case] prefix: &[char],
        #[values(
            (KeyCode::F(5), KeyModifiers::NONE, ReedlineEvent::ClearScreen),
            (KeyCode::Char('t'), KeyModifiers::CONTROL, ReedlineEvent::ClearScrollback),
            (KeyCode::Char('d'), KeyModifiers::ALT, ReedlineEvent::ClearScreen)
        )]
        chord: (KeyCode, KeyModifiers, ReedlineEvent),
    ) {
        let (code, modifiers, bound) = chord;
        let mut bindings = default_helix_normal_keybindings();
        bindings.add_binding(modifiers, code, bound.clone());
        let mut helix = normal().with_normal_keybindings(bindings);
        for c in prefix {
            helix.parse_event(chr(*c));
        }

        assert_eq!(helix.parse_event(key(code, modifiers)), bound);
        assert_eq!(helix.pending, None);
        assert_eq!(helix.count, None);
    }

    /// A character key still belongs to the sequence: a binding on a letter
    /// must not steal the argument of `f`.
    #[test]
    fn a_bound_character_does_not_steal_a_pending_argument() {
        let mut bindings = default_helix_normal_keybindings();
        bindings.add_binding(
            KeyModifiers::NONE,
            KeyCode::Char('x'),
            ReedlineEvent::ClearScreen,
        );
        let mut helix = normal().with_normal_keybindings(bindings);

        helix.parse_event(chr('f'));
        assert_ne!(helix.parse_event(chr('x')), ReedlineEvent::ClearScreen);
    }

    /// An unbound chord mid-sequence stays what it was: the sequence is
    /// rejected and nothing fires.
    #[test]
    fn an_unbound_chord_still_rejects_a_half_typed_sequence() {
        let mut helix = normal();
        helix.parse_event(chr('3'));
        helix.parse_event(chr('f'));

        assert_eq!(
            helix.parse_event(key(KeyCode::F(9), KeyModifiers::NONE)),
            ReedlineEvent::None
        );
        assert_eq!(helix.pending, None);
        assert_eq!(helix.count, None);
    }

    #[test]
    fn switch_mode_event_abandons_a_half_typed_sequence() {
        let mut helix = normal();
        // Arm a count and a pending find; the switch must clear both so the
        // next key is not eaten as the find argument in the new mode.
        helix.parse_event(chr('3'));
        helix.parse_event(chr('f'));
        assert!(helix.pending.is_some(), "setup: find is armed");

        helix.handle_mode_specific_event(ReedlineEvent::SwitchMode(PromptEditMode::Helix(
            PromptHelixMode::Insert,
        )));
        assert_eq!(helix.pending, None);
        assert_eq!(helix.count, None);
        assert_eq!(helix.mode, HelixMode::Insert);
    }
}
