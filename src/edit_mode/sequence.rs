use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

use std::time::{Duration, Instant};

use super::{is_text_char, EditMode, KeyCombination, Keybindings};
use crate::{PromptEditMode, ReedlineEvent};

/// A piece of input on its way to the edit mode.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Input {
    /// As it came from the terminal. A key may start or continue a sequence.
    Fresh(Event),
    /// A key no sequence took, thus the edit mode's own.
    Single(KeyEvent),
    /// The event bound to a sequence that is complete.
    Bound(ReedlineEvent),
}

/// The keys typed so far of a bound sequence that is not complete.
///
/// Works on the table the edit mode hands out, so the rules are the same in
/// every mode.
#[derive(Debug)]
pub(crate) struct PendingKeys {
    keys: Vec<KeyEvent>,
    /// How long to wait for the next key.
    pub(crate) timeout: Option<Duration>,
    /// Until when that is, for the keys typed so far.
    until: Option<Instant>,
}

impl Default for PendingKeys {
    fn default() -> Self {
        Self {
            keys: vec![],
            timeout: Some(Duration::from_millis(500)),
            until: None,
        }
    }
}

impl PendingKeys {
    pub(crate) fn len(&self) -> usize {
        self.keys.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Take the next key, and return what is decided by it: nothing while a
    /// longer sequence may still follow.
    pub(crate) fn advance(&mut self, key: KeyEvent, mode: &dyn EditMode) -> Vec<Input> {
        let first = *self.keys.first().unwrap_or(&key);
        let table = mode.sequence_bindings(&first);
        self.keys.push(key);
        if table.is_some_and(|table| is_prefix(table, &self.keys)) {
            self.until = self
                .timeout
                .and_then(|timeout| Instant::now().checked_add(timeout));
            return vec![];
        }
        if self.keys.len() > 1 {
            if let Some(event) = table.and_then(|table| find(table, &self.keys)) {
                self.keys.clear();
                return vec![Input::Bound(event)];
            }
        }
        self.keys.pop();
        if self.keys.is_empty() {
            return vec![Input::Single(key)];
        }
        let mut decided = self.give_up(mode);
        decided.push(Input::Fresh(Event::Key(key)));
        decided
    }

    /// Stop waiting for the rest of a sequence. The longest binding in the
    /// pending keys runs, and the keys after it start over.
    pub(crate) fn give_up(&mut self, mode: &dyn EditMode) -> Vec<Input> {
        let keys = std::mem::take(&mut self.keys);
        let Some(first) = keys.first() else {
            return vec![];
        };
        // The mode knows itself what a single key is bound to.
        let (bound, taken) = mode
            .sequence_bindings(first)
            .and_then(|table| {
                (2..=keys.len())
                    .rev()
                    .find_map(|len| Some((Input::Bound(find(table, &keys[..len])?), len)))
            })
            .unwrap_or((Input::Single(*first), 1));
        let rest = keys[taken..]
            .iter()
            .map(|key| Input::Fresh(Event::Key(*key)));
        std::iter::once(bound).chain(rest).collect()
    }

    /// Hand the keys back as if none had been looked at.
    pub(crate) fn take(&mut self) -> Vec<Input> {
        let keys = std::mem::take(&mut self.keys);
        let fresh = |key| Input::Fresh(Event::Key(key));
        keys.into_iter().map(fresh).collect()
    }

    /// How long to wait for the next key. `None` when nothing ends the wait
    /// but a key.
    pub(crate) fn wait(&self, mode: &dyn EditMode) -> Option<Duration> {
        let until = self.until?;
        self.gives_up(mode)
            .then(|| until.saturating_duration_since(Instant::now()))
    }

    /// Whether giving up would do anything. A lone `Ctrl-x` that is not bound
    /// itself has nothing to run, so it can wait for the rest forever.
    fn gives_up(&self, mode: &dyn EditMode) -> bool {
        let Some(first) = self.keys.first() else {
            return false;
        };
        let chord = KeyModifiers::CONTROL | KeyModifiers::ALT;
        let inert = match first.code {
            // `Alt` and a character is `Esc` and the character in vi.
            KeyCode::Char(_) if matches!(mode.edit_mode(), PromptEditMode::Vi(_)) => {
                first.modifiers.contains(KeyModifiers::CONTROL) && !is_text_char(first.modifiers)
            }
            KeyCode::Char(_) => !is_text_char(first.modifiers),
            KeyCode::F(_) => true,
            _ => first.modifiers.intersects(chord),
        };
        !inert || self.start_is_bound(mode)
    }

    /// Whether the keys, or the first of them, are bound as they are.
    fn start_is_bound(&self, mode: &dyn EditMode) -> bool {
        let table = self
            .keys
            .first()
            .and_then(|key| mode.sequence_bindings(key));
        table.is_some_and(|table| {
            (1..=self.keys.len()).any(|len| find(table, &self.keys[..len]).is_some())
        })
    }

    /// The text the keys insert if the sequence is given up, for a mode that
    /// inserts text. Empty when one of them does something else.
    pub(crate) fn text(&self, mode: &dyn EditMode) -> String {
        if self.start_is_bound(mode) {
            return String::new();
        }
        let inserts = |key: &KeyEvent| match key.code {
            KeyCode::Char(c) if is_text_char(key.modifiers) => {
                let table = mode.sequence_bindings(key)?;
                let shifted = key.modifiers == KeyModifiers::SHIFT;
                find(table, &[*key]).is_none().then(|| {
                    if shifted {
                        c.to_ascii_uppercase()
                    } else {
                        c
                    }
                })
            }
            _ => None,
        };
        let text: Option<String> = self.keys.iter().map(inserts).collect();
        text.unwrap_or_default()
    }
}

/// The two ways a table may name the keys: as they came, and with a character
/// typed with a modifier in lowercase, `Shift` and `a` for an `A`.
fn spellings(keys: &[KeyEvent]) -> [Vec<KeyCombination>; 2] {
    let spell = |lowercase: bool| {
        keys.iter()
            .map(|key| {
                let code = match key.code {
                    KeyCode::Char(c) if lowercase && key.modifiers != KeyModifiers::NONE => {
                        KeyCode::Char(c.to_ascii_lowercase())
                    }
                    code => code,
                };
                (key.modifiers, code).into()
            })
            .collect()
    };
    [spell(false), spell(true)]
}

fn find(table: &Keybindings, keys: &[KeyEvent]) -> Option<ReedlineEvent> {
    spellings(keys)
        .iter()
        .find_map(|keys| table.find_sequence(keys))
}

fn is_prefix(table: &Keybindings, keys: &[KeyEvent]) -> bool {
    spellings(keys).iter().any(|keys| table.is_prefix(keys))
}
