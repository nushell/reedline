use {
    crate::{enums::ReedlineEvent, EditCommand},
    crossterm::event::{KeyCode, KeyModifiers},
    serde::{Deserialize, Serialize},
    std::collections::HashMap,
};

/// One key press as a binding names it: a key and the modifiers held with it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Hash, Debug)]
pub struct KeyCombination {
    /// The modifiers held with the key
    pub modifier: KeyModifiers,
    /// The key itself
    pub key_code: KeyCode,
}

impl KeyCombination {
    /// The key without Shift, which stands in for a shifted key that is
    /// unbound. A character is typed differently with Shift, so it has none.
    fn unshifted(&self) -> Option<Self> {
        let shifted = self.modifier.contains(KeyModifiers::SHIFT);
        (shifted && !matches!(self.key_code, KeyCode::Char(_))).then(|| Self {
            modifier: self.modifier - KeyModifiers::SHIFT,
            key_code: self.key_code,
        })
    }
}

impl From<(KeyModifiers, KeyCode)> for KeyCombination {
    fn from((modifier, key_code): (KeyModifiers, KeyCode)) -> Self {
        Self { modifier, key_code }
    }
}

/// Main definition of editor keybindings
///
/// A binding is a single key or a sequence of keys. A key may be both, bound
/// itself and the start of a longer sequence.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(from = "StoredKeybindings", into = "StoredKeybindings")]
pub struct Keybindings {
    root: Node,
}

/// What the keys typed so far lead to.
#[derive(Clone, Debug, Default)]
struct Node {
    /// The event bound to exactly these keys.
    event: Option<ReedlineEvent>,
    /// Where each further key leads. No node is left without an event below it.
    next: HashMap<KeyCombination, Node>,
}

impl Node {
    /// The first thing `pick` finds at a node that `keys` lead to.
    ///
    /// A shifted key can lead to two nodes, its own and that of the unshifted
    /// key. Its own is asked first, and the other still counts when that has
    /// nothing: a sequence starting with `Shift-Left` must not take the
    /// binding of `Left` away from it.
    fn find<'a, T>(
        &'a self,
        keys: &[KeyCombination],
        pick: &impl Fn(&'a Node) -> Option<T>,
    ) -> Option<T> {
        let Some((key, rest)) = keys.split_first() else {
            return pick(self);
        };
        let through = |key: &KeyCombination| self.next.get(key)?.find(rest, pick);
        through(key).or_else(|| through(&key.unshifted()?))
    }

    fn remove(&mut self, keys: &[KeyCombination]) -> Option<ReedlineEvent> {
        let Some((key, rest)) = keys.split_first() else {
            return self.event.take();
        };
        let node = self.next.get_mut(key)?;
        let event = node.remove(rest);
        if node.event.is_none() && node.next.is_empty() {
            self.next.remove(key);
        }
        event
    }

    fn collect<'a>(
        &'a self,
        keys: &mut Vec<KeyCombination>,
        found: &mut Vec<(Vec<KeyCombination>, &'a ReedlineEvent)>,
    ) {
        found.extend(self.event.iter().map(|event| (keys.clone(), event)));
        for (key, node) in &self.next {
            keys.push(key.clone());
            node.collect(keys, found);
            keys.pop();
        }
    }
}

/// The serialized form, which keeps single keys where they were before there
/// were sequences.
#[derive(Serialize, Deserialize)]
#[serde(rename = "Keybindings")]
struct StoredKeybindings {
    bindings: HashMap<KeyCombination, ReedlineEvent>,
    #[serde(default)]
    sequences: Vec<(Vec<KeyCombination>, ReedlineEvent)>,
}

impl From<StoredKeybindings> for Keybindings {
    fn from(stored: StoredKeybindings) -> Self {
        let mut keybindings = Self::new();
        for (key, event) in stored.bindings {
            keybindings.add_sequence([key], event);
        }
        for (keys, event) in stored.sequences {
            keybindings.add_sequence(keys, event);
        }
        keybindings
    }
}

impl From<Keybindings> for StoredKeybindings {
    fn from(keybindings: Keybindings) -> Self {
        let mut stored = Self {
            bindings: HashMap::new(),
            sequences: vec![],
        };
        for (keys, event) in keybindings.iter() {
            match keys.as_slice() {
                [key] => {
                    stored.bindings.insert(key.clone(), event.clone());
                }
                _ => stored.sequences.push((keys, event.clone())),
            }
        }
        stored
    }
}

impl Keybindings {
    /// New keybining
    pub fn new() -> Self {
        Self::default()
    }

    /// Defines an empty keybinding object
    pub fn empty() -> Self {
        Self::new()
    }

    /// Adds a keybinding
    ///
    /// An empty [`ReedlineEvent::UntilFound`] is accepted; it never matches
    /// anything and behaves like an unbound key.
    pub fn add_binding(
        &mut self,
        modifier: KeyModifiers,
        key_code: KeyCode,
        command: ReedlineEvent,
    ) {
        self.add_sequence([(modifier, key_code)], command);
    }

    /// Adds a binding for keys pressed one after the other
    ///
    /// Bindings for the first keys of the sequence, or for longer ones that
    /// start with it, stay as they are. A sequence without keys is ignored.
    ///
    /// Keys that turn out not to complete a sequence do what they would have
    /// done without it. See
    /// [`with_key_sequence_timeout`](crate::Reedline::with_key_sequence_timeout)
    /// for how long the next key may take.
    ///
    /// ```
    /// use reedline::{KeyCode, KeyModifiers, Keybindings, ReedlineEvent};
    ///
    /// let mut keybindings = Keybindings::new();
    /// keybindings.add_sequence(
    ///     [
    ///         (KeyModifiers::CONTROL, KeyCode::Char('x')),
    ///         (KeyModifiers::CONTROL, KeyCode::Char('e')),
    ///     ],
    ///     ReedlineEvent::OpenEditor,
    /// );
    ///
    /// let ctrl_x = (KeyModifiers::CONTROL, KeyCode::Char('x')).into();
    /// assert!(keybindings.is_prefix(&[ctrl_x]));
    /// ```
    pub fn add_sequence<K: Into<KeyCombination>>(
        &mut self,
        keys: impl IntoIterator<Item = K>,
        command: ReedlineEvent,
    ) {
        let mut keys = keys.into_iter().map(Into::into).peekable();
        if keys.peek().is_none() {
            return;
        }
        let node = keys.fold(&mut self.root, |node, key| {
            node.next.entry(key).or_default()
        });
        node.event = Some(command);
    }

    /// Find a keybinding based on the modifier and keycode.
    ///
    /// If a shifted non-character key is unbound, try again without Shift.
    pub fn find_binding(&self, modifier: KeyModifiers, key_code: KeyCode) -> Option<ReedlineEvent> {
        self.find_sequence(&[KeyCombination { modifier, key_code }])
    }

    /// Find the event bound to exactly these keys, one after the other
    ///
    /// Shift is ignored where [`find_binding`](Self::find_binding) ignores it.
    pub fn find_sequence(&self, keys: &[KeyCombination]) -> Option<ReedlineEvent> {
        self.root.find(keys, &|node| node.event.clone())
    }

    /// Whether a longer sequence starts with these keys
    pub fn is_prefix(&self, keys: &[KeyCombination]) -> bool {
        self.root
            .find(keys, &|node| (!node.next.is_empty()).then_some(()))
            .is_some()
    }

    /// Remove a keybinding
    ///
    /// Returns `Some(ReedlineEvent)` if the key combination was previously bound to a particular [`ReedlineEvent`].
    /// Longer sequences that start with the key stay bound.
    pub fn remove_binding(
        &mut self,
        modifier: KeyModifiers,
        key_code: KeyCode,
    ) -> Option<ReedlineEvent> {
        self.remove_sequence(&[KeyCombination { modifier, key_code }])
    }

    /// Remove the binding of exactly these keys, and return its event
    ///
    /// Longer sequences that start with them stay bound.
    pub fn remove_sequence(&mut self, keys: &[KeyCombination]) -> Option<ReedlineEvent> {
        self.root.remove(keys)
    }

    /// All bindings with the keys they are bound to, in no particular order
    pub fn iter(&self) -> impl Iterator<Item = (Vec<KeyCombination>, &ReedlineEvent)> {
        let mut found = vec![];
        self.root.collect(&mut vec![], &mut found);
        found.into_iter()
    }
}

pub(super) fn edit_bind(command: EditCommand) -> ReedlineEvent {
    ReedlineEvent::Edit(vec![command])
}

/// Add the basic special keybindings
///
/// `Ctrl-C`, `Ctrl-D`, `Ctrl-O`, `Ctrl-R`
/// + `Esc`
/// + `Ctrl-O` to open the external editor
pub(super) fn add_common_control_bindings(kb: &mut Keybindings) {
    use KeyCode as KC;
    use KeyModifiers as KM;

    kb.add_binding(KM::NONE, KC::Esc, ReedlineEvent::Esc);
    kb.add_binding(KM::CONTROL, KC::Char('c'), ReedlineEvent::CtrlC);
    kb.add_binding(KM::CONTROL, KC::Char('d'), ReedlineEvent::CtrlD);
    kb.add_binding(KM::CONTROL, KC::Char('l'), ReedlineEvent::ClearScreen);
    kb.add_binding(KM::CONTROL, KC::Char('r'), ReedlineEvent::SearchHistory);
    kb.add_binding(KM::CONTROL, KC::Char('o'), ReedlineEvent::OpenEditor);
}
/// Add the arrow navigation and its `Ctrl` variants
pub(super) fn add_common_navigation_bindings(kb: &mut Keybindings) {
    use EditCommand as EC;
    use KeyCode as KC;
    use KeyModifiers as KM;

    // Arrow keys without modifier
    kb.add_binding(
        KM::NONE,
        KC::Up,
        ReedlineEvent::UntilFound(vec![ReedlineEvent::MenuUp, ReedlineEvent::Up]),
    );
    kb.add_binding(
        KM::NONE,
        KC::Down,
        ReedlineEvent::UntilFound(vec![ReedlineEvent::MenuDown, ReedlineEvent::Down]),
    );
    kb.add_binding(
        KM::NONE,
        KC::Left,
        ReedlineEvent::UntilFound(vec![ReedlineEvent::MenuLeft, ReedlineEvent::Left]),
    );
    kb.add_binding(
        KM::NONE,
        KC::PageUp,
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::MenuPagePrevious,
            ReedlineEvent::FirstHistory,
        ]),
    );
    kb.add_binding(
        KM::NONE,
        KC::PageDown,
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::MenuPageNext,
            ReedlineEvent::LeaveHistory,
        ]),
    );
    kb.add_binding(
        KM::NONE,
        KC::Right,
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::HistoryHintComplete,
            ReedlineEvent::MenuRight,
            ReedlineEvent::Right,
        ]),
    );

    // Ctrl Left and Right
    kb.add_binding(
        KM::CONTROL,
        KC::Left,
        edit_bind(EC::MoveWordLeft { select: false }),
    );
    kb.add_binding(
        KM::CONTROL,
        KC::Right,
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::HistoryHintWordComplete,
            edit_bind(EC::MoveWordRight { select: false }),
        ]),
    );
    // Home/End & ctrl+a/ctrl+e
    kb.add_binding(
        KM::NONE,
        KC::Home,
        edit_bind(EC::MoveToLineStart { select: false }),
    );
    kb.add_binding(
        KM::CONTROL,
        KC::Char('a'),
        edit_bind(EC::MoveToLineStart { select: false }),
    );
    kb.add_binding(
        KM::NONE,
        KC::End,
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::HistoryHintComplete,
            edit_bind(EC::MoveToLineEnd { select: false }),
        ]),
    );
    kb.add_binding(
        KM::CONTROL,
        KC::Char('e'),
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::HistoryHintComplete,
            edit_bind(EC::MoveToLineEnd { select: false }),
        ]),
    );
    // Ctrl Home/End
    kb.add_binding(
        KM::CONTROL,
        KC::Home,
        edit_bind(EC::MoveToStart { select: false }),
    );
    kb.add_binding(
        KM::CONTROL,
        KC::End,
        edit_bind(EC::MoveToEnd { select: false }),
    );
    // EMACS arrows
    kb.add_binding(
        KM::CONTROL,
        KC::Char('p'),
        ReedlineEvent::UntilFound(vec![ReedlineEvent::MenuUp, ReedlineEvent::Up]),
    );
    kb.add_binding(
        KM::CONTROL,
        KC::Char('n'),
        ReedlineEvent::UntilFound(vec![ReedlineEvent::MenuDown, ReedlineEvent::Down]),
    );

    // Jump to the start/end of the buffer
    kb.add_binding(KM::ALT, KC::Char('<'), ReedlineEvent::ToStart);
    kb.add_binding(KM::ALT, KC::Char('>'), ReedlineEvent::ToEnd);
    // For kitty keyboard protocol
    kb.add_binding(KM::SHIFT | KM::ALT, KC::Char(','), ReedlineEvent::ToStart);
    kb.add_binding(KM::SHIFT | KM::ALT, KC::Char('.'), ReedlineEvent::ToEnd);
}

/// Rebind the navigation set for a mode that holds a selection open (vi
/// visual, helix select), on top of [`add_common_navigation_bindings`].
///
/// Each key extends like the modal motion it stands for instead of moving,
/// which would drop the selection and start a new one. Up/Down never reach
/// menus or history, since history traversal would replace the buffer the
/// selection is anchored in, and no key accepts a history hint, since that
/// inserts text.
///
/// `left` and `right` are the grapheme steps, passed in since the two
/// machines lower `h`/`l` to different commands and a key should equal its
/// own twin. `Backspace` follows `left`, as it follows `h` in normal.
pub(crate) fn add_extending_navigation_bindings(
    kb: &mut Keybindings,
    left: EditCommand,
    right: EditCommand,
) {
    use crate::{Direction as D, MotionTarget as MT, WordEdge, WordKind};
    use KeyCode as KC;
    use KeyModifiers as KM;

    let extend = |target: MT| edit_bind(EditCommand::Extend(target));

    // `h`/`l` by grapheme, with Backspace following `h`.
    kb.add_binding(KM::NONE, KC::Left, edit_bind(left.clone()));
    kb.add_binding(KM::NONE, KC::Right, edit_bind(right));
    kb.add_binding(KM::NONE, KC::Backspace, edit_bind(left));
    let word = |direction: D| MT::Word {
        kind: WordKind::Word,
        edge: WordEdge::Start,
        direction,
    };
    let line_up = || edit_bind(EditCommand::MoveLineUp { select: true });
    let line_down = || edit_bind(EditCommand::MoveLineDown { select: true });

    // `k`/`j` by line, with the emacs-style aliases following them.
    kb.add_binding(KM::NONE, KC::Up, line_up());
    kb.add_binding(KM::NONE, KC::Down, line_down());
    kb.add_binding(KM::CONTROL, KC::Char('p'), line_up());
    kb.add_binding(KM::CONTROL, KC::Char('n'), line_down());
    // Word chords, the `b`/`w` twins.
    kb.add_binding(KM::CONTROL, KC::Left, extend(word(D::Backward)));
    kb.add_binding(KM::CONTROL, KC::Right, extend(word(D::Forward)));
    // Line edges on Home/End and their emacs aliases.
    kb.add_binding(KM::NONE, KC::Home, extend(MT::LineEdge(D::Backward)));
    kb.add_binding(KM::NONE, KC::End, extend(MT::LineEdge(D::Forward)));
    kb.add_binding(
        KM::CONTROL,
        KC::Char('a'),
        extend(MT::LineEdge(D::Backward)),
    );
    kb.add_binding(KM::CONTROL, KC::Char('e'), extend(MT::LineEdge(D::Forward)));
    // Buffer edges on Ctrl-Home/End and the Alt-</> jumps.
    kb.add_binding(KM::CONTROL, KC::Home, extend(MT::BufferEdge(D::Backward)));
    kb.add_binding(KM::CONTROL, KC::End, extend(MT::BufferEdge(D::Forward)));
    kb.add_binding(KM::ALT, KC::Char('<'), extend(MT::BufferEdge(D::Backward)));
    kb.add_binding(KM::ALT, KC::Char('>'), extend(MT::BufferEdge(D::Forward)));
    // The kitty keyboard protocol spellings of Alt-</>.
    kb.add_binding(
        KM::SHIFT | KM::ALT,
        KC::Char(','),
        extend(MT::BufferEdge(D::Backward)),
    );
    kb.add_binding(
        KM::SHIFT | KM::ALT,
        KC::Char('.'),
        extend(MT::BufferEdge(D::Forward)),
    );
}

/// Add basic functionality to edit
///
/// `Delete`, `Backspace` and the basic variants do delete words
pub(super) fn add_common_edit_bindings(kb: &mut Keybindings) {
    use EditCommand as EC;
    use KeyCode as KC;
    use KeyModifiers as KM;
    kb.add_binding(KM::NONE, KC::Backspace, edit_bind(EC::Backspace));
    kb.add_binding(KM::NONE, KC::Delete, edit_bind(EC::Delete));
    kb.add_binding(KM::CONTROL, KC::Backspace, edit_bind(EC::BackspaceWord));
    kb.add_binding(KM::CONTROL, KC::Delete, edit_bind(EC::DeleteWord));
    // Base commands should not affect cut buffer
    kb.add_binding(KM::CONTROL, KC::Char('h'), edit_bind(EC::Backspace));
    kb.add_binding(KM::CONTROL, KC::Char('w'), edit_bind(EC::BackspaceWord));
    #[cfg(feature = "system_clipboard")]
    kb.add_binding(
        KM::CONTROL | KM::SHIFT,
        KC::Char('x'),
        edit_bind(EC::CutSelectionSystem),
    );
    #[cfg(feature = "system_clipboard")]
    kb.add_binding(
        KM::CONTROL | KM::SHIFT,
        KC::Char('c'),
        edit_bind(EC::CopySelectionSystem),
    );
    #[cfg(feature = "system_clipboard")]
    kb.add_binding(
        KM::CONTROL | KM::SHIFT,
        KC::Char('v'),
        edit_bind(EC::PasteSystem),
    );
    kb.add_binding(KM::ALT, KC::Enter, edit_bind(EC::InsertNewline));
    kb.add_binding(KM::SHIFT, KC::Enter, edit_bind(EC::InsertNewline));
    kb.add_binding(KM::CONTROL, KC::Char('j'), ReedlineEvent::Enter);
}

pub(super) fn add_common_selection_bindings(kb: &mut Keybindings) {
    use EditCommand as EC;
    use KeyCode as KC;
    use KeyModifiers as KM;

    kb.add_binding(
        KM::SHIFT,
        KC::Up,
        edit_bind(EC::MoveLineUp { select: true }),
    );
    kb.add_binding(
        KM::SHIFT,
        KC::Down,
        edit_bind(EC::MoveLineDown { select: true }),
    );
    kb.add_binding(
        KM::SHIFT,
        KC::Left,
        edit_bind(EC::MoveLeft { select: true }),
    );
    kb.add_binding(
        KM::SHIFT,
        KC::Right,
        edit_bind(EC::MoveRight { select: true }),
    );
    kb.add_binding(
        KM::SHIFT | KM::CONTROL,
        KC::Left,
        edit_bind(EC::MoveWordLeft { select: true }),
    );
    kb.add_binding(
        KM::SHIFT | KM::CONTROL,
        KC::Right,
        edit_bind(EC::MoveWordRight { select: true }),
    );
    kb.add_binding(
        KM::SHIFT,
        KC::End,
        edit_bind(EC::MoveToLineEnd { select: true }),
    );
    kb.add_binding(
        KM::SHIFT | KM::CONTROL,
        KC::End,
        edit_bind(EC::MoveToEnd { select: true }),
    );
    kb.add_binding(
        KM::SHIFT,
        KC::Home,
        edit_bind(EC::MoveToLineStart { select: true }),
    );
    kb.add_binding(
        KM::SHIFT | KM::CONTROL,
        KC::Home,
        edit_bind(EC::MoveToStart { select: true }),
    );
    kb.add_binding(
        KM::CONTROL | KM::SHIFT,
        KC::Char('a'),
        edit_bind(EC::SelectAll),
    );
}

#[cfg(test)]
mod test {
    use super::*;

    #[rstest::rstest]
    #[case(KeyModifiers::NONE, KeyCode::Backspace, EditCommand::Backspace)]
    #[case(KeyModifiers::NONE, KeyCode::Delete, EditCommand::Delete)]
    #[case(KeyModifiers::CONTROL, KeyCode::Backspace, EditCommand::BackspaceWord)]
    fn shifted_deletion_keys_work_in_insert_modes(
        #[case] modifier: KeyModifiers,
        #[case] key_code: KeyCode,
        #[case] command: EditCommand,
    ) {
        use crate::{EditMode, Emacs, ReedlineRawEvent, Vi};
        use crossterm::event::{Event, KeyEvent};

        let key = || {
            ReedlineRawEvent::try_from(Event::Key(KeyEvent::new(
                key_code,
                modifier | KeyModifiers::SHIFT,
            )))
            .unwrap()
        };
        let expected = edit_bind(command);
        assert_eq!(Emacs::default().parse_event(key()), expected);
        assert_eq!(Vi::default().parse_event(key()), expected);
    }

    #[rstest::rstest]
    #[case(KeyModifiers::NONE, KeyCode::Backspace, true)]
    #[case(KeyModifiers::NONE, KeyCode::Delete, true)]
    #[case(KeyModifiers::CONTROL, KeyCode::Backspace, true)]
    #[case(KeyModifiers::ALT, KeyCode::Enter, true)]
    #[case(KeyModifiers::CONTROL | KeyModifiers::ALT, KeyCode::F(1), true)]
    #[case(KeyModifiers::NONE, KeyCode::Char('x'), false)]
    #[case(KeyModifiers::CONTROL, KeyCode::Char('x'), false)]
    fn shift_fallback_preserves_modifiers_and_explicit_bindings(
        #[case] modifier: KeyModifiers,
        #[case] key_code: KeyCode,
        #[case] falls_back: bool,
    ) {
        let mut kb = Keybindings::new();
        let shifted = modifier | KeyModifiers::SHIFT;
        assert_eq!(kb.find_binding(shifted, key_code), None);

        kb.add_binding(modifier, key_code, ReedlineEvent::Enter);
        assert_eq!(
            kb.find_binding(shifted, key_code),
            falls_back.then_some(ReedlineEvent::Enter)
        );

        kb.add_binding(shifted, key_code, ReedlineEvent::Esc);
        assert_eq!(kb.find_binding(shifted, key_code), Some(ReedlineEvent::Esc));
    }

    #[test]
    fn empty_until_found_is_accepted() {
        let mut kb = Keybindings::new();
        kb.add_binding(
            KeyModifiers::NONE,
            KeyCode::Char('x'),
            ReedlineEvent::UntilFound(vec![]),
        );
        assert_eq!(
            kb.find_binding(KeyModifiers::NONE, KeyCode::Char('x')),
            Some(ReedlineEvent::UntilFound(vec![]))
        );
    }

    #[test]
    fn rebinding_a_key_replaces_the_previous_event() {
        let mut kb = Keybindings::new();
        kb.add_binding(
            KeyModifiers::CONTROL,
            KeyCode::Char('r'),
            ReedlineEvent::SearchHistory,
        );
        kb.add_binding(
            KeyModifiers::CONTROL,
            KeyCode::Char('r'),
            ReedlineEvent::ClearScreen,
        );
        assert_eq!(
            kb.find_binding(KeyModifiers::CONTROL, KeyCode::Char('r')),
            Some(ReedlineEvent::ClearScreen)
        );
        assert_eq!(kb.iter().count(), 1);
    }

    #[test]
    fn remove_binding_returns_the_bound_event_and_unbinds() {
        let mut kb = Keybindings::new();
        kb.add_binding(
            KeyModifiers::NONE,
            KeyCode::Tab,
            ReedlineEvent::Menu("m".into()),
        );
        assert_eq!(
            kb.remove_binding(KeyModifiers::NONE, KeyCode::Tab),
            Some(ReedlineEvent::Menu("m".into()))
        );
        assert_eq!(kb.find_binding(KeyModifiers::NONE, KeyCode::Tab), None);
        assert_eq!(kb.remove_binding(KeyModifiers::NONE, KeyCode::Tab), None);
    }

    fn keys(codes: &[KeyCode]) -> Vec<KeyCombination> {
        let plain = |&code| (KeyModifiers::NONE, code).into();
        codes.iter().map(plain).collect()
    }

    #[test]
    fn a_key_can_be_bound_and_start_a_sequence() {
        let (j, jk) = (
            keys(&[KeyCode::Char('j')]),
            keys(&[KeyCode::Char('j'), KeyCode::Char('k')]),
        );
        let both = || {
            let mut kb = Keybindings::new();
            kb.add_sequence(jk.clone(), ReedlineEvent::Esc);
            kb.add_sequence(j.clone(), ReedlineEvent::Down);
            kb
        };

        let kb = both();
        assert_eq!(kb.find_sequence(&j), Some(ReedlineEvent::Down));
        assert_eq!(kb.find_sequence(&jk), Some(ReedlineEvent::Esc));
        assert!(kb.is_prefix(&j));
        assert!(!kb.is_prefix(&jk));

        // Without its own binding `j` still starts the sequence.
        let mut kb = both();
        assert_eq!(kb.remove_sequence(&j), Some(ReedlineEvent::Down));
        assert_eq!(kb.find_sequence(&j), None);
        assert_eq!(kb.find_sequence(&jk), Some(ReedlineEvent::Esc));

        // Without the sequence there is nothing left to wait for after `j`.
        let mut kb = both();
        assert_eq!(kb.remove_sequence(&jk), Some(ReedlineEvent::Esc));
        assert_eq!(kb.find_sequence(&j), Some(ReedlineEvent::Down));
        assert!(!kb.is_prefix(&j));
    }

    #[test]
    fn shift_fallback_works_along_a_sequence() {
        let shifted = |code| KeyCombination::from((KeyModifiers::SHIFT, code));
        let shift_left = [shifted(KeyCode::Left)];
        let shift_left_up = [shifted(KeyCode::Left), shifted(KeyCode::Up)];
        let mut kb = Keybindings::new();
        kb.add_sequence(keys(&[KeyCode::Left]), ReedlineEvent::Left);
        kb.add_sequence(keys(&[KeyCode::Left, KeyCode::Up]), ReedlineEvent::Up);
        assert!(kb.is_prefix(&shift_left));
        assert_eq!(kb.find_sequence(&shift_left_up), Some(ReedlineEvent::Up));

        // A sequence of its own hides neither of the two from `Shift-Left`.
        kb.add_sequence(
            [shifted(KeyCode::Left), shifted(KeyCode::Down)],
            ReedlineEvent::Down,
        );
        assert_eq!(kb.find_sequence(&shift_left), Some(ReedlineEvent::Left));
        assert_eq!(kb.find_sequence(&shift_left_up), Some(ReedlineEvent::Up));
    }

    #[test]
    fn a_sequence_without_keys_is_ignored() {
        let mut kb = Keybindings::new();
        kb.add_sequence(keys(&[]), ReedlineEvent::Esc);
        assert_eq!(kb.iter().count(), 0);
    }

    // Written before there were sequences.
    #[test]
    fn the_serialized_form_may_lack_sequences() {
        let kb: Keybindings = serde_json::from_str(r#"{"bindings":{}}"#).unwrap();
        assert_eq!(kb.iter().count(), 0);
    }

    #[test]
    fn the_serialized_form_keeps_single_keys_and_sequences() {
        let mut kb = Keybindings::new();
        kb.add_sequence(keys(&[KeyCode::Tab]), ReedlineEvent::MenuNext);
        kb.add_sequence(keys(&[KeyCode::Tab, KeyCode::Tab]), ReedlineEvent::Esc);

        let stored = StoredKeybindings::from(kb);
        assert_eq!(stored.bindings.len(), 1);
        let kb = Keybindings::from(stored);

        assert_eq!(
            kb.find_sequence(&keys(&[KeyCode::Tab])),
            Some(ReedlineEvent::MenuNext)
        );
        assert_eq!(
            kb.find_sequence(&keys(&[KeyCode::Tab, KeyCode::Tab])),
            Some(ReedlineEvent::Esc)
        );
    }
}
