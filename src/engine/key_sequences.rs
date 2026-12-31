//! Bound sequences of keys, through the engine and in every edit mode.

use super::*;
use crate::{
    default_emacs_keybindings, default_helix_insert_keybindings, default_helix_normal_keybindings,
    default_vi_insert_keybindings, default_vi_normal_keybindings, default_vi_visual_keybindings,
    DefaultPrompt, DefaultPromptSegment, Helix, Keybindings, MenuBuilder, Vi,
};
use rstest::rstest;

fn insert(text: &str) -> ReedlineEvent {
    ReedlineEvent::Edit(vec![EditCommand::InsertString(text.into())])
}

/// `C-x` is `Ctrl` and `x`, `A-x` with `Alt`, anything else longer than a
/// character a named key.
fn key(name: &str) -> KeyEvent {
    let (modifiers, name) = match name.split_once('-') {
        Some(("C", name)) => (KeyModifiers::CONTROL, name),
        Some(("A", name)) => (KeyModifiers::ALT, name),
        _ => (KeyModifiers::NONE, name),
    };
    let code = match name {
        "Esc" => KeyCode::Esc,
        "Enter" => KeyCode::Enter,
        "Left" => KeyCode::Left,
        "Right" => KeyCode::Right,
        "Space" => KeyCode::Char(' '),
        _ => KeyCode::Char(name.chars().next().unwrap()),
    };
    KeyEvent::new(code, modifiers)
}

fn bind(table: &mut Keybindings, keys: &str, event: ReedlineEvent) {
    let keys = keys.split(' ').map(key);
    table.add_sequence(keys.map(|key| (key.modifiers, key.code)), event);
}

fn engine(edit_mode: Box<dyn EditMode>) -> Reedline {
    let mut rl = Reedline::create()
        .with_ansi_colors(false)
        .with_mouse_click(MouseClickMode::Enabled)
        .with_edit_mode(edit_mode);
    rl.painter = Painter::new(W::screen(30, 6));
    rl.painter.handle_resize(30, 6);
    rl.painter.force_prompt_anchored_for_test(0);
    rl.repaint(&prompt()).unwrap();
    rl
}

fn prompt() -> DefaultPrompt {
    DefaultPrompt::new(
        DefaultPromptSegment::Basic("p".into()),
        DefaultPromptSegment::Empty,
    )
}

fn emacs(bindings: &[(&str, ReedlineEvent)]) -> Reedline {
    let mut table = default_emacs_keybindings();
    for (keys, event) in bindings {
        bind(&mut table, keys, event.clone());
    }
    engine(Box::new(Emacs::new(table)))
}

/// Type `keys`, each in a batch of its own unless `at_once`. `wait` lets the
/// time for the next key run out.
fn type_keys(rl: &mut Reedline, keys: &str, at_once: bool) -> Option<Signal> {
    let mut batch = vec![];
    for name in keys.split(' ') {
        if name != "wait" {
            batch.push(match name {
                "Paste" => Event::Paste("P".into()),
                _ => Event::Key(key(name)),
            });
            if at_once {
                continue;
            }
        }
        let events = std::mem::take(&mut batch);
        if let ControlFlow::Break(signal) = rl.process_input_batch(&prompt(), events).unwrap() {
            return Some(signal);
        }
        if name == "wait" && rl.pending_keys.wait(rl.edit_mode.as_ref()).is_some() {
            let _ = rl.give_up_pending_keys(&prompt()).unwrap();
        }
    }
    match rl.process_input_batch(&prompt(), batch).unwrap() {
        ControlFlow::Break(signal) => Some(signal),
        ControlFlow::Continue(()) => None,
    }
}

/// The first row without the prompt, and the column of the cursor in it.
fn screen(rl: &mut Reedline) -> (String, u16) {
    let row = rl.painter.screen_rows_for_test()[0].clone();
    let (column, _) = rl.painter.screen_cursor_for_test();
    let line = row.strip_prefix("p> ").unwrap_or_default();
    (line.to_string(), column - 3)
}

// The same in every mode that inserts text, however fast the keys come.
#[rstest]
#[case::completes("j k", "<jk>")]
#[case::another_key_follows("j z", "jz")]
#[case::its_first_key_starts_over("j j k", "j<jk>")]
#[case::out_of_time("j wait k", "jk")]
#[case::pasted_into("j Paste k", "jPk")]
#[case::first_key_is_bound_too("a z", "<a>z")]
#[case::longest("b b b b", "<bbbb>")]
#[case::longest_so_far("b b b z", "<bbb>z")]
#[case::chord("C-x C-e", "<xe>")]
#[case::chord_has_no_time_limit("C-x wait C-e", "<xe>")]
#[case::chord_broken_by_text("C-x z", "z")]
#[case::bound_chord_out_of_time("C-t wait k", "<t>k")]
#[case::chord_broken_by_a_sequence("C-x j k", "<jk>")]
fn a_sequence_runs_or_its_keys_do(
    #[values("emacs", "vi", "helix")] mode: &str,
    #[values(false, true)] at_once: bool,
    #[case] keys: &str,
    #[case] buffer: &str,
) {
    let mut table = match mode {
        "emacs" => default_emacs_keybindings(),
        "vi" => default_vi_insert_keybindings(),
        _ => default_helix_insert_keybindings(),
    };
    for (keys, text) in [
        ("j k", "<jk>"),
        ("a", "<a>"),
        ("a b", "<ab>"),
        ("b b", "<bb>"),
        ("b b b", "<bbb>"),
        ("b b b b", "<bbbb>"),
        ("C-x C-e", "<xe>"),
        ("C-t", "<t>"),
        ("C-t k", "<tk>"),
    ] {
        bind(&mut table, keys, insert(text));
    }
    let mut rl = engine(match mode {
        "emacs" => Box::new(Emacs::new(table)),
        "vi" => Box::new(Vi::new(
            table,
            default_vi_normal_keybindings(),
            default_vi_visual_keybindings(),
        )),
        _ => Box::new(Helix::default().with_insert_keybindings(table)),
    });

    type_keys(&mut rl, keys, at_once);

    assert_eq!(rl.current_buffer_contents(), buffer);
    assert_eq!(screen(&mut rl).0, buffer);
}

// Where characters are commands, a command being typed keeps its next key.
#[rstest]
#[case::vi_runs(false, "g x", "one jk two", 1)]
#[case::vi_repeats(false, "3 g x", "one jk two", 3)]
#[case::vi_command_with_the_same_start(false, "d w", "jk two", 0)]
#[case::vi_argument(false, "f j l", "one jk two", 5)]
#[case::vi_sequence_with_alt(false, "A-j A-k", "one jk two", 1)]
#[case::helix_runs(true, "g x", "one jk two", 1)]
#[case::helix_repeats(true, "3 g x", "one jk two", 3)]
#[case::helix_command_with_the_same_start(true, "l g h", "one jk two", 0)]
#[case::helix_argument(true, "f j l", "one jk two", 5)]
fn a_half_typed_command_keeps_its_keys(
    #[case] helix: bool,
    #[values(false, true)] at_once: bool,
    #[case] keys: &str,
    #[case] buffer: &str,
    #[case] cursor: usize,
) {
    let right = ReedlineEvent::Edit(vec![EditCommand::MoveRight { select: false }]);
    let mut table = if helix {
        default_helix_normal_keybindings()
    } else {
        default_vi_normal_keybindings()
    };
    for keys in ["g x", "d x", "j l", "A-j A-k"] {
        bind(&mut table, keys, right.clone());
    }
    let mut rl = engine(if helix {
        Box::new(Helix::default().with_normal_keybindings(table))
    } else {
        Box::new(Vi::new(
            default_vi_insert_keybindings(),
            table,
            default_vi_visual_keybindings(),
        ))
    });
    rl.run_edit_commands(&[EditCommand::InsertString("one jk two".into())]);
    type_keys(&mut rl, "Esc", false);
    rl.run_edit_commands(&[EditCommand::MoveToStart { select: false }]);

    type_keys(&mut rl, keys, at_once);

    assert_eq!(rl.current_buffer_contents(), buffer);
    assert_eq!(rl.current_insertion_point(), cursor);
}

#[rstest]
fn a_sequence_can_leave_insert_mode(#[values(false, true)] at_once: bool) {
    let mut insert = default_vi_insert_keybindings();
    let normal = PromptEditMode::Vi(PromptViMode::Normal);
    bind(&mut insert, "j k", ReedlineEvent::SwitchMode(normal));
    let mut rl = engine(Box::new(Vi::new(
        insert,
        default_vi_normal_keybindings(),
        default_vi_visual_keybindings(),
    )));

    type_keys(&mut rl, "a b c j k x", at_once);

    assert_eq!(rl.current_buffer_contents(), "ab");
}

// A waiting character is on the screen, in its place, and nowhere else.
#[rstest]
#[case::at_the_end("a b", "abj", 3, "abjz")]
#[case::inside_a_line("a b Left", "ajb", 2, "ajzb")]
fn a_waiting_character_shows_before_the_cursor(
    #[case] before: &str,
    #[case] shown: &str,
    #[case] cursor: u16,
    #[case] after_z: &str,
) {
    let mut rl = emacs(&[("j k", insert("!"))]);
    type_keys(&mut rl, before, false);

    type_keys(&mut rl, "j", false);
    assert_eq!(screen(&mut rl), (shown.into(), cursor));
    assert_eq!(rl.current_buffer_contents(), "ab");

    type_keys(&mut rl, "z", false);
    assert_eq!(screen(&mut rl), (after_z.into(), cursor + 1));
}

// Styled while it waits, by the highlighter once it is typed.
#[rstest]
#[case::by_default(None, "{underline}j")]
#[case::as_the_host_says(Some(Style::new().fg(Color::Red)), "{red}j")]
fn a_waiting_character_has_its_style(#[case] style: Option<Style>, #[case] drawn: &str) {
    let mut rl = emacs(&[("j k", insert("!"))]).with_ansi_colors(true);
    if let Some(style) = style {
        rl = rl.with_pending_key_style(style);
    }
    type_keys(&mut rl, "a", false);
    let typed = format!("{}j", rl.painter.screen_styles_for_test()[0]);

    type_keys(&mut rl, "j", false);
    let waiting = rl.painter.screen_styles_for_test()[0].clone();
    assert!(waiting.contains(drawn), "{waiting:?}");

    type_keys(&mut rl, "wait", false);
    assert_eq!(rl.painter.screen_styles_for_test()[0], typed);
}

#[test]
fn a_waiting_chord_shows_nothing() {
    let mut rl = emacs(&[("C-x j k", insert("!"))]);
    type_keys(&mut rl, "C-x j", false);
    assert_eq!(screen(&mut rl), (String::new(), 0));
}

/// Hints the rest of `just`, as history does.
struct JustHinter(String);

impl Hinter for JustHinter {
    fn handle(&mut self, line: &str, _: usize, _: &dyn History, _: bool, _: &str) -> String {
        self.0 = "just".strip_prefix(line).unwrap_or_default().into();
        self.0.clone()
    }
    fn complete_hint(&self) -> String {
        self.0.clone()
    }
    fn next_hint_token(&self) -> String {
        self.0.clone()
    }
}

#[rstest]
#[case::covers_the_start_of_the_hint("j", "just")]
#[case::takes_the_hint_away("u", "u")]
fn a_waiting_character_and_the_hint(#[case] typed: &str, #[case] shown: &str) {
    let mut rl = emacs(&[("j k", insert("!")), ("u k", insert("!"))])
        .with_hinter(Box::new(JustHinter(String::new())));
    // The hint shows once there is something to continue.
    rl.repaint(&prompt()).unwrap();

    type_keys(&mut rl, typed, false);

    assert_eq!(screen(&mut rl), (shown.into(), 1));
}

// The key that ends the wait moves in the menu for the line with the character
// in it.
#[test]
fn an_open_menu_follows_the_waiting_character() {
    let words = ["ja", "jb", "xa"].map(String::from).to_vec();
    let menu = MenuBuilder::with_name(crate::ColumnarMenu::default(), "menu");
    let mut rl = emacs(&[
        ("j k", insert("!")),
        ("C-t", ReedlineEvent::Menu("menu".into())),
    ])
    .with_completer(Box::new(DefaultCompleter::new_with_wordlen(words, 0)))
    .with_menu(ReedlineMenu::EngineCompleter(Box::new(menu)));

    type_keys(&mut rl, "C-t j Right Enter", false);

    assert_eq!(rl.current_buffer_contents(), "jb");
}

// The click was made on the screen with the characters in it.
#[test]
fn a_click_lands_where_the_waiting_characters_put_the_text() {
    let mut rl = emacs(&[("j u k", insert("!"))]);
    rl.run_edit_commands(&[
        EditCommand::InsertString("中b".into()),
        EditCommand::MoveToStart { select: false },
    ]);
    rl.repaint(&prompt()).unwrap();
    type_keys(&mut rl, "j u", false);
    assert_eq!(screen(&mut rl).0, "ju中b");

    let click = Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
        // The wide character takes two columns.
        column: "p> ju".len() as u16 + 2,
        row: 0,
        modifiers: KeyModifiers::NONE,
    });
    let _ = rl.process_input_batch(&prompt(), vec![click]).unwrap();

    assert_eq!(rl.current_buffer_contents(), "ju中b");
    assert_eq!(rl.current_insertion_point(), "ju中".len());
}

// The host command only ran once `m` showed that no sequence follows.
#[test]
fn keys_typed_after_one_that_ends_the_read_are_kept() {
    let mut rl = emacs(&[
        ("C-t", ReedlineEvent::ExecuteHostCommand("host".into())),
        ("C-t C-e", insert("!")),
    ]);
    let signal = type_keys(&mut rl, "a C-t m", false);
    assert!(matches!(signal, Some(Signal::HostCommand(_))));

    rl.begin_read();
    let _ = rl.process_unread_input(&prompt()).unwrap();
    type_keys(&mut rl, "s", false);
    assert_eq!(rl.current_buffer_contents(), "ams");
}

#[rstest]
#[case::text_of_the_paste("j", "jpq")]
#[case::bound_key("C-t", "<t>pq")]
fn a_paste_burst_keeps_the_waiting_key(#[case] waiting: &str, #[case] buffer: &str) {
    let mut rl = emacs(&[
        ("j k", insert("!")),
        ("C-t", insert("<t>")),
        ("C-t C-y", insert("!")),
    ]);
    type_keys(&mut rl, waiting, false);
    let mut rl = rl.with_paste_burst(Arc::new(super::tests::StubBurst {
        enter_newline: true,
        active: true,
    }));
    type_keys(&mut rl, "p q", true);
    assert_eq!(rl.current_buffer_contents(), buffer);
}

// What stays on the screen is the line that was handed over.
#[rstest]
#[case::submitted("a j Enter", "aj")]
#[case::cancelled("a j C-c", "aj")]
#[case::left_by_the_sequence("a j k", "a")]
fn no_waiting_character_is_left_behind(#[case] keys: &str, #[case] line: &str) {
    let mut rl = emacs(&[("j k", ReedlineEvent::ExecuteHostCommand("host".into()))]);
    let signal = type_keys(&mut rl, keys, false);
    match signal.expect("the line ends") {
        Signal::Success(buffer) | Signal::CtrlC(buffer) => assert_eq!(buffer, line),
        signal => assert!(matches!(signal, Signal::HostCommand(_))),
    }
    let rows = rl.painter.screen_history_for_test();
    assert_eq!(rows[0].trim_end(), format!("p> {line}"));
}

#[test]
fn a_sequence_does_not_reach_into_the_next_line() {
    let mut rl = emacs(&[("j k", insert("!"))]);
    type_keys(&mut rl, "j", false);
    rl.begin_read();
    type_keys(&mut rl, "k", false);
    assert_eq!(rl.current_buffer_contents(), "k");
}

// In vi it is `Esc` and the letter, which does something.
#[test]
fn an_unbound_alt_chord_waits_without_a_limit_in_emacs() {
    let mut rl = emacs(&[("A-q k", insert("!"))]);
    type_keys(&mut rl, "A-q wait k", false);
    assert_eq!(rl.current_buffer_contents(), "!");
}

#[test]
fn without_a_timeout_a_key_waits_for_the_next() {
    let mut rl = emacs(&[("j k", insert("!"))]).with_key_sequence_timeout(None);
    type_keys(&mut rl, "j wait k", false);
    assert_eq!(rl.current_buffer_contents(), "!");
}

/// The whole first row, prompt included.
fn row(rl: &mut Reedline) -> String {
    rl.painter.screen_rows_for_test()[0].clone()
}

// As readline does it, except that it still cuts a word with a count of zero.
#[rstest]
#[case::text("A-3 x", "one two threexxx")]
#[case::more_digits("A-1 2 x", "one two threexxxxxxxxxxxx")]
#[case::more_digits_with_alt("A-1 A-2 x", "one two threexxxxxxxxxxxx")]
#[case::zero("A-0 x", "one two three")]
#[case::zero_cut("A-0 C-w", "one two three")]
#[case::cut("A-2 C-w", "one ")]
#[case::moves("A-3 C-b x", "one two thxree")]
#[case::only_the_next_key("A-2 x y", "one two threexxy")]
#[case::digit_without_a_count("3 x", "one two three3x")]
#[case::unbound_key_drops_it("A-3 A-q x", "one two threex")]
#[case::escape_drops_it("A-3 Esc x", "one two threex")]
#[case::paste_drops_it("A-3 Paste x", "one two threePx")]
#[case::sequence("A-2 j k", "one two three!!")]
#[case::keys_of_no_sequence("A-2 j z", "one two threejjz")]
#[case::bound_digit("A-9 x", "one two three9x")]
fn an_emacs_count_repeats_the_next_key(
    #[values(false, true)] at_once: bool,
    #[case] keys: &str,
    #[case] buffer: &str,
) {
    let mut rl = emacs(&[("j k", insert("!")), ("A-9", insert("9"))]);
    rl.run_edit_commands(&[EditCommand::InsertString("one two three".into())]);
    rl.repaint(&prompt()).unwrap();

    type_keys(&mut rl, keys, at_once);

    assert_eq!(rl.current_buffer_contents(), buffer);
    assert_eq!(row(&mut rl), format!("p> {buffer}").trim_end());
}

#[test]
fn an_emacs_count_shows_until_it_is_used() {
    let mut rl = emacs(&[]);
    type_keys(&mut rl, "a A-1", false);
    assert_eq!(row(&mut rl), "p(arg: 1) a");
    type_keys(&mut rl, "2", false);
    assert_eq!(row(&mut rl), "p(arg: 12) a");
    let signal = type_keys(&mut rl, "Enter", false);
    assert!(matches!(signal, Some(Signal::Success(line)) if line == "a"));
    assert_eq!(rl.painter.screen_history_for_test()[0].trim_end(), "p> a");
}

// What leaves the editor without a paint of its own, too.
#[rstest]
#[case::command("a A-3 C-t", "p> a")]
#[case::command_of_a_sequence("a A-3 C-x C-t", "p> a")]
#[case::end_of_input("A-3 C-d", "p>")]
fn no_count_is_left_behind(#[case] keys: &str, #[case] line: &str) {
    let host = || ReedlineEvent::ExecuteHostCommand("host".into());
    let mut rl = emacs(&[("C-t", host()), ("C-x C-t", host())]);
    assert!(type_keys(&mut rl, keys, false).is_some());
    let rows = rl.painter.screen_history_for_test();
    assert_eq!(rows[0].trim_end(), line);
}

#[rstest]
#[case::burst("p q", true, "pqx")]
#[case::short_paste("Enter", false, "\nx")]
fn a_detected_paste_drops_the_count(
    #[case] pasted: &str,
    #[case] active: bool,
    #[case] buffer: &str,
) {
    let burst = |enter_newline, active| {
        Arc::new(super::tests::StubBurst {
            enter_newline,
            active,
        })
    };
    let mut rl = emacs(&[]);
    type_keys(&mut rl, "A-3", false);
    let mut rl = rl.with_paste_burst(burst(true, active));
    type_keys(&mut rl, pasted, true);
    let mut rl = rl.with_paste_burst(burst(false, false));
    type_keys(&mut rl, "x", false);
    assert_eq!(rl.current_buffer_contents(), buffer);
}
