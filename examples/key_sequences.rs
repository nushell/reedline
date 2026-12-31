// Bind sequences of keys, in a built-in edit mode and in one of your own.
//
// cargo run --example key_sequences          # emacs
// cargo run --example key_sequences -- own   # the mode below
//
// `j` `k` clears the line, `Ctrl-x` `Ctrl-u` puts it in uppercase. A lone `j`
// is typed after half a second.

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use reedline::{
    default_emacs_keybindings, DefaultPrompt, EditCommand, EditMode, Emacs, Keybindings,
    PromptEditMode, Reedline, ReedlineEvent, ReedlineRawEvent, Signal,
};
use std::{io, time::Duration};

/// Types text, and leaves every other key to its table.
struct Own {
    keybindings: Keybindings,
}

impl EditMode for Own {
    // Only the keys no sequence took arrive here.
    fn parse_event(&mut self, event: ReedlineRawEvent) -> ReedlineEvent {
        let Event::Key(KeyEvent {
            code, modifiers, ..
        }) = event.into()
        else {
            return ReedlineEvent::None;
        };
        match (self.keybindings.find_binding(modifiers, code), code) {
            (Some(event), _) => event,
            (None, KeyCode::Char(c)) if modifiers.difference(KeyModifiers::SHIFT).is_empty() => {
                ReedlineEvent::Edit(vec![EditCommand::InsertChar(c)])
            }
            _ => ReedlineEvent::None,
        }
    }

    fn edit_mode(&self) -> PromptEditMode {
        PromptEditMode::Custom("own".into())
    }

    // All a mode has to add to have sequences. One with commands of several
    // keys returns `None` in the middle of one.
    fn sequence_bindings(&self, _first: &KeyEvent) -> Option<&Keybindings> {
        Some(&self.keybindings)
    }
}

fn main() -> io::Result<()> {
    let mut keybindings = default_emacs_keybindings();
    keybindings.add_sequence(
        [
            (KeyModifiers::NONE, KeyCode::Char('j')),
            (KeyModifiers::NONE, KeyCode::Char('k')),
        ],
        ReedlineEvent::Edit(vec![EditCommand::Clear]),
    );
    keybindings.add_sequence(
        [
            (KeyModifiers::CONTROL, KeyCode::Char('x')),
            (KeyModifiers::CONTROL, KeyCode::Char('u')),
        ],
        ReedlineEvent::Edit(vec![
            EditCommand::SelectAll,
            EditCommand::UppercaseSelection,
        ]),
    );

    let edit_mode: Box<dyn EditMode> = if std::env::args().any(|arg| arg == "own") {
        Box::new(Own { keybindings })
    } else {
        Box::new(Emacs::new(keybindings))
    };
    let mut line_editor = Reedline::create()
        .with_edit_mode(edit_mode)
        .with_key_sequence_timeout(Some(Duration::from_millis(500)));

    loop {
        match line_editor.read_line(&DefaultPrompt::default())? {
            Signal::Success(buffer) => println!("We processed: {buffer}"),
            _ => return Ok(()),
        }
    }
}
