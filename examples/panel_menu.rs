// Create a reedline object whose completions show in one panel under the word
// cargo run --example panel_menu
//
// "h" [Tab] opens the panel under the word. [Tab] and the arrow keys move the
// selection, [Enter] takes it, and a click selects a row. Typing `!2` after
// the word picks the row numbered 2.
//
// With REEDLINE_FRAME_PAINTER=1 the frame painter draws it.

use reedline::{
    default_emacs_keybindings, DefaultCompleter, DefaultPrompt, Emacs, KeyCode, KeyModifiers,
    MenuBuilder, MouseClickMode, PanelMenu, Reedline, ReedlineEvent, ReedlineMenu, Signal,
};
use std::io;

fn main() -> io::Result<()> {
    let commands = [
        "hello world",
        "hello world reedline",
        "hello another",
        "help",
        "history",
        "history clear",
    ]
    .map(String::from)
    .to_vec();
    let completer = Box::new(DefaultCompleter::new_with_wordlen(commands, 1));

    let mut keybindings = default_emacs_keybindings();
    keybindings.add_binding(
        KeyModifiers::NONE,
        KeyCode::Tab,
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::Menu("completion_menu".to_string()),
            ReedlineEvent::MenuNext,
        ]),
    );

    let panel = PanelMenu::default()
        .with_name("completion_menu")
        .with_max_rows(6)
        .with_numbers(true);
    let mut line_editor = Reedline::create()
        .with_completer(completer)
        .with_menu(ReedlineMenu::EngineCompleter(Box::new(panel)))
        .with_mouse_click(MouseClickMode::Enabled)
        .with_edit_mode(Box::new(Emacs::new(keybindings)));
    let prompt = DefaultPrompt::default();

    loop {
        match line_editor.read_line(&prompt)? {
            Signal::Success(buffer) => println!("We processed: {buffer}"),
            Signal::CtrlD | Signal::CtrlC(_) => {
                println!("\nAborted!");
                break Ok(());
            }
            _ => {}
        }
    }
}
