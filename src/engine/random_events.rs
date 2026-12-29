//! Random keys, clicks, resizes and host events against a whole engine: no
//! sequence of them may panic, whatever the buffer, menus and history hold.

use super::*;
use crate::{
    ColumnarMenu, CompletionResult, DescriptionMenu, Direction, FindStop, Granularity, IdeMenu,
    ListMenu, MenuBuilder, MotionTarget, PromptHelixMode, PromptViMode, Span, StyledText,
    Suggestion, TextObject, TextObjectScope, TextObjectType, WordEdge, WordKind,
};
use std::borrow::Cow;

/// Xorshift, so that a seed names a run.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 16) as usize) % bound
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn pick<T: Clone>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())].clone()
    }
}

const TEXTS: &[&str] = &[
    "",
    " ",
    "\n",
    "\r\n",
    "\r",
    "ls -la",
    "git commit\ngit push",
    "a\r\nb\r\n",
    "\n\n",
    "é ü\nß",
    "日本語 テキスト",
    "👨‍👩‍👧 family\r\n🇦🇹",
    "e\u{301}\u{301} x",
    "\u{200b}\u{301}",
    "([{<\"'`",
    "(a [b] {c} \"d\")",
    "!3",
    "echo !$",
    "!-1",
    "!!",
    "!gé",
    "!-99999999999999999999",
    "!9223372036854775807",
    "\t\ttab",
    "\u{1b}[31mred",
    "word word word word word word word word",
    "ab",
];

const CHARS: &[char] = &[
    'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o', 'p', 'q', 'r', 's',
    't', 'u', 'v', 'w', 'x', 'y', 'z', 'A', 'B', 'C', 'D', 'E', 'F', 'G', 'I', 'O', 'P', 'R', 'S',
    'T', 'U', 'V', 'W', 'X', 'Y', '0', '1', '2', '3', '9', '$', '^', '%', '~', '`', '.', ',', ';',
    '"', '\'', '+', '*', '(', ')', '[', ']', '{', '}', '<', '>', '!', '-', '_', '/', ' ', 'é',
    '語', '👍', '\u{301}', '\u{200d}', '\n', '\r', '\t', '\0', '\u{7f}', 'İ', 'ß',
];

fn number(rng: &mut Rng) -> usize {
    match rng.below(6) {
        0 => usize::MAX,
        1 => usize::MAX - rng.below(3),
        _ => rng.below(30),
    }
}

/// A completer that gets its spans wrong in every way.
struct Unreliable(Rng);

impl Completer for Unreliable {
    fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
        let rng = &mut self.0;
        let suggestions: Vec<Suggestion> = (0..rng.below(6))
            .map(|_| {
                let span = match rng.below(4) {
                    0 => Span {
                        start: number(rng),
                        end: number(rng),
                    },
                    1 => Span {
                        start: rng.below(line.len() + 1),
                        end: pos,
                    },
                    _ => Span {
                        start: 0,
                        end: line.len(),
                    },
                };
                Suggestion {
                    value: rng.pick(TEXTS).to_string(),
                    description: rng.one_in(2).then(|| rng.pick(TEXTS).to_string()),
                    extra: rng
                        .one_in(3)
                        .then(|| vec![rng.pick(TEXTS).to_string(), rng.pick(TEXTS).to_string()]),
                    span,
                    append_whitespace: rng.one_in(2),
                    match_indices: rng.one_in(4).then(|| vec![number(rng), number(rng)]),
                    ..Suggestion::default()
                }
            })
            .collect();
        match rng.below(8) {
            0 => CompletionResult::Pending,
            1 => CompletionResult::stale_or_pending(
                suggestions.into(),
                crate::CompletionOrigin::new(line, pos),
            ),
            _ => CompletionResult::fresh(suggestions),
        }
    }

    fn poll_completion(&mut self) -> CompletionStatus {
        CompletionStatus::Ready
    }
}

struct RandomPrompt(&'static str);

impl Prompt for RandomPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        self.0.into()
    }
    fn render_prompt_right(&self) -> Cow<'_, str> {
        self.0.into()
    }
    fn render_prompt_indicator(&self, _: PromptEditMode) -> Cow<'_, str> {
        "> ".into()
    }
    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        "::: ".into()
    }
    fn render_prompt_history_search_indicator(&self, search: PromptHistorySearch) -> Cow<'_, str> {
        search.term.into()
    }
}

struct RandomStatus;

impl StatusLine for RandomStatus {
    fn status(&mut self, line: &str, _pos: usize, _columns: u16, _color: bool) -> String {
        line.to_string()
    }
}

/// Reports a burst for every other batch.
struct Burst(std::sync::atomic::AtomicUsize);

impl crate::PasteBurstHook for Burst {
    fn on_char(&self, _c: char) {}

    fn enter_is_newline(&self) -> bool {
        self.0.load(Ordering::Relaxed).is_multiple_of(3)
    }

    fn is_burst_active(&self) -> bool {
        self.0.fetch_add(1, Ordering::Relaxed).is_multiple_of(2)
    }

    fn poll_timeout(&self) -> Duration {
        Duration::MAX
    }

    fn settle(&self) {}

    fn resolve_burst(&self, coalesced: &str) -> Option<String> {
        coalesced.is_ascii().then(|| coalesced.to_string())
    }
}

/// Offers closers at offsets that may not be there.
struct LooseHighlighter;

impl Highlighter for LooseHighlighter {
    fn highlight(&self, line: &str, _cursor: usize) -> StyledText {
        let mut text = StyledText::new();
        // Now and then text that is not the line's.
        match line.len() % 5 {
            0 => text.push((Style::new(), format!("{line}é"))),
            1 => text.push((Style::new(), String::new())),
            _ => text.push((Style::new(), line.to_string())),
        }
        text
    }

    fn hint_closer_offsets(
        &self,
        _line: &str,
        _cursor: usize,
        candidate: &str,
        closers: &str,
    ) -> Option<Vec<usize>> {
        let at: Vec<usize> = closers.chars().filter_map(|c| candidate.find(c)).collect();
        Some(at)
    }
}

const MENUS: &[&str] = &[
    "columnar",
    "ide",
    "list",
    "description",
    "history",
    "history ide",
    "words",
    "absent",
];

fn engine(rng: &mut Rng, mode: usize) -> Reedline {
    let (width, height) = (rng.pick(&[0, 1, 2, 5, 20, 80]), rng.pick(&[0, 1, 2, 5, 24]));
    let vi = || Box::<crate::Vi>::default();
    let helix = || Box::<crate::Helix>::default();
    let emacs = || Box::<crate::Emacs>::default();
    let rl = Reedline::create()
        .with_ansi_colors(rng.one_in(2))
        .with_mouse_click(MouseClickMode::Enabled)
        .with_quick_completions(rng.one_in(2))
        .with_partial_completions(rng.one_in(2))
        .with_persistent_menus(rng.one_in(3))
        .with_completer(Box::new(Unreliable(Rng::new(rng.below(1 << 30) as u64))))
        .with_highlighter(Box::new(LooseHighlighter));
    let rl = match mode {
        0 => rl
            .with_edit_mode(emacs())
            .with_additional_edit_mode(vi())
            .with_additional_edit_mode(helix()),
        1 => rl.with_edit_mode(vi()).with_additional_edit_mode(emacs()),
        _ => rl.with_edit_mode(helix()).with_additional_edit_mode(vi()),
    };
    let rl = match rng.below(3) {
        0 => rl.with_hinter(Box::<crate::DefaultHinter>::default()),
        1 => rl.with_hinter(Box::<crate::CwdAwareHinter>::default()),
        _ => rl,
    };
    let rl = if rng.one_in(2) {
        rl.with_auto_pairs(AutoPairs::new([('(', ')'), ('"', '"'), ('é', '語')]))
    } else {
        rl
    };
    let rl = if rng.one_in(2) {
        rl.with_validator(Box::new(crate::DefaultValidator))
    } else {
        rl
    };
    let rl = rl.with_abbreviations(HashMap::from([
        ("ab".to_string(), "abbreviation\r\né".to_string()),
        ("é".to_string(), String::new()),
    ]));
    let mut history: Box<dyn History> = match rng.below(4) {
        0 => Box::new(FileBackedHistory::new(0).unwrap()),
        1 => Box::new(FileBackedHistory::new(3).unwrap()),
        #[cfg(feature = "_sqlite")]
        2 => Box::new(crate::SqliteBackedHistory::in_memory().unwrap()),
        _ => Box::<FileBackedHistory>::default(),
    };
    for _ in 0..rng.below(8) {
        let _ = history.save(HistoryItem::from_command_line(rng.pick(TEXTS)));
    }
    let mut rl = rl.with_history(history);
    let input_mode = |rng: &mut Rng| {
        rng.pick(&[
            crate::menu::InputMode::FullBuffer,
            crate::menu::InputMode::CursorPrefix,
            crate::menu::InputMode::Diff,
        ])
    };
    let columnar = ColumnarMenu::default().with_name("columnar");
    let ide = IdeMenu::default().with_name("ide");
    let list = ListMenu::default().with_name("list");
    let description = DescriptionMenu::default().with_name("description");
    let past = ListMenu::default().with_name("history");
    let past_ide = IdeMenu::default().with_name("history ide");
    for menu in [
        ReedlineMenu::EngineCompleter(Box::new(columnar.with_input_mode(input_mode(rng)))),
        ReedlineMenu::EngineCompleter(Box::new(ide.with_input_mode(input_mode(rng)))),
        ReedlineMenu::EngineCompleter(Box::new(list.with_input_mode(input_mode(rng)))),
        ReedlineMenu::EngineCompleter(Box::new(description.with_input_mode(input_mode(rng)))),
        ReedlineMenu::HistoryMenu(Box::new(past.with_input_mode(input_mode(rng)))),
        ReedlineMenu::HistoryMenu(Box::new(past_ide.with_input_mode(input_mode(rng)))),
        ReedlineMenu::WithCompleter {
            menu: Box::new(ColumnarMenu::default().with_name("words")),
            completer: Box::new(crate::DefaultCompleter::new(
                TEXTS.iter().map(|text| text.to_string()).collect(),
            )),
        },
    ] {
        rl = rl.with_menu(menu);
    }
    if rng.one_in(3) {
        rl = rl
            .with_status_line(Box::new(RandomStatus))
            .with_right_prompt_margin(cell(rng))
            .with_transient_prompt(Box::new(RandomPrompt("t\r\n>")))
            .with_visual_selection_cursor_style(Style::new().bold())
            .with_history_exclusion_prefix(Some(" ".into()));
    }
    if rng.one_in(20) {
        rl = rl.with_immediately_accept(true);
    }
    if rng.one_in(4) {
        rl = rl.with_paste_burst(Arc::new(Burst(Default::default())));
    }
    #[cfg(unix)]
    if rng.one_in(10) {
        let mut editor = Command::new("sh");
        let text = rng.pick(&["", "é", "a\r\nb\n\n", "語"]);
        editor.args(["-c", &format!("printf '%s' '{text}' > \"$0\"")]);
        let file = format!("reedline-random-{}-{}", std::process::id(), number(rng));
        rl = rl.with_buffer_editor(editor, std::env::temp_dir().join(file));
    }
    // The emulated screen has no zero size; a sink stands in for one.
    rl.painter = Painter::new(if width == 0 || height == 0 {
        W::sink()
    } else {
        W::screen(width, height)
    });
    rl.painter.handle_resize(width, height);
    let _ = rl
        .painter
        .initialize_prompt_position_with_size((width, height), None);
    if rng.one_in(2) {
        rl.painter.force_prompt_anchored_for_test(0);
    }
    rl
}

fn key(rng: &mut Rng) -> KeyEvent {
    let code = match rng.below(4) {
        0 => rng.pick(&[
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::PageUp,
            KeyCode::PageDown,
            KeyCode::Backspace,
            KeyCode::Delete,
            KeyCode::Tab,
            KeyCode::BackTab,
            KeyCode::Enter,
            KeyCode::Esc,
            KeyCode::Esc,
            KeyCode::Insert,
            KeyCode::F(1),
            KeyCode::Null,
        ]),
        _ => KeyCode::Char(rng.pick(CHARS)),
    };
    let modifiers = match rng.below(8) {
        0 => KeyModifiers::CONTROL,
        1 => KeyModifiers::ALT,
        2 => KeyModifiers::SHIFT,
        3 => KeyModifiers::from_bits_truncate(rng.below(16) as u8),
        _ => KeyModifiers::NONE,
    };
    KeyEvent::new(code, modifiers)
}

fn cell(rng: &mut Rng) -> u16 {
    rng.pick(&[0, 1, 2, 3, 5, 10, 19, 20, 79, 80, u16::MAX - 1, u16::MAX])
}

fn event(rng: &mut Rng) -> Event {
    match rng.below(16) {
        0 => Event::Paste(rng.pick(TEXTS).to_string()),
        1 => Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: cell(rng),
            row: cell(rng),
            modifiers: KeyModifiers::NONE,
        }),
        2 if rng.one_in(3) => Event::Resize(cell(rng).min(200), cell(rng).min(200)),
        _ => Event::Key(key(rng)),
    }
}

fn direction(rng: &mut Rng) -> Direction {
    rng.pick(&[Direction::Forward, Direction::Backward])
}

fn target(rng: &mut Rng) -> MotionTarget {
    let direction = direction(rng);
    match rng.below(9) {
        0 => MotionTarget::Grapheme(direction),
        1 | 2 => MotionTarget::Word {
            kind: rng.pick(&[WordKind::Word, WordKind::LongWord, WordKind::Unicode]),
            edge: rng.pick(&[WordEdge::Start, WordEdge::End]),
            direction,
        },
        3 => MotionTarget::LineEdge(direction),
        4 => MotionTarget::LineStartNonBlank,
        5 => MotionTarget::Line(direction),
        6 => MotionTarget::Find {
            ch: rng.pick(CHARS),
            direction,
            stop: rng.pick(&[FindStop::On, FindStop::Before]),
        },
        7 => MotionTarget::Position(number(rng)),
        _ => MotionTarget::MatchingBracket,
    }
}

fn object_type(rng: &mut Rng) -> TextObjectType {
    match rng.below(4) {
        0 => TextObjectType::AnyPair,
        1 => TextObjectType::Pair {
            left: rng.pick(CHARS),
            right: rng.pick(CHARS),
        },
        _ => TextObjectType::from_char(rng.pick(&['w', 'W', '(', '[', '{', '<', '"', '\'', '`']))
            .unwrap(),
    }
}

fn command(rng: &mut Rng) -> EditCommand {
    use EditCommand as EC;
    let select = rng.one_in(2);
    let granularity = rng.pick(&[Granularity::CharWise, Granularity::LineWise]);
    let text_object = TextObject {
        scope: rng.pick(&[TextObjectScope::Inner, TextObjectScope::Around]),
        object_type: object_type(rng),
        check_next: rng.one_in(2),
    };
    match rng.below(40) {
        0..=2 => EC::InsertString(rng.pick(TEXTS).to_string()),
        3 => EC::MoveToPosition {
            position: number(rng),
            select,
        },
        4 | 5 => EC::Move(target(rng)),
        6 | 7 => EC::Extend(target(rng)),
        8 => EC::Cut {
            target: target(rng),
            granularity,
        },
        9 => EC::Copy {
            target: target(rng),
            granularity,
        },
        10 => EC::Change {
            target: target(rng),
            granularity,
        },
        11 => EC::Erase(target(rng)),
        12 => EC::Select(target(rng)),
        13 => EC::SelectTextObject(text_object),
        14 => EC::CutTextObject { text_object },
        15 => EC::CopyTextObject { text_object },
        16 => EC::AddTextObject {
            text_object: object_type(rng),
        },
        17 => EC::RemoveTextObject {
            text_object: object_type(rng),
        },
        18 => EC::ReplaceTextObject {
            old: object_type(rng),
            new: object_type(rng),
        },
        19 => EC::ReplaceChar(rng.pick(CHARS)),
        20 => EC::ReplaceChars(rng.below(40), rng.pick(TEXTS).to_string()),
        21 => EC::InsertPair {
            open: rng.pick(CHARS),
            close: rng.pick(CHARS),
        },
        22 => EC::BackspacePair {
            open: rng.pick(CHARS),
            close: rng.pick(CHARS),
        },
        23 => EC::PasteAtSelectionEdge {
            direction: direction(rng),
            count: rng.below(3),
            select_pasted: select,
        },
        24 => EC::ReplaceSelection {
            count: rng.below(3),
        },
        25 => EC::CutSelection { granularity },
        26 => EC::CutFromStartLinewise {
            leave_blank_line: select,
        },
        27 => EC::CutToEndLinewise {
            leave_blank_line: select,
        },
        28 => rng.pick(&[EC::SwapWords, EC::SwapGraphemes, EC::SwapCursorAndAnchor]),
        29 => rng.pick(&[
            EC::UppercaseWord,
            EC::LowercaseWord,
            EC::CapitalizeWord,
            EC::CapitalizeChar,
            EC::SwitchcaseChar,
        ]),
        30 => rng.pick(&[
            EC::LowercaseSelection,
            EC::UppercaseSelection,
            EC::SwitchcaseSelection,
            EC::EraseSelection,
            EC::CopySelection,
            EC::SelectAll,
            EC::SelectLine,
        ]),
        31 => EC::Repeat {
            count: rng.below(4),
            command: Box::new(EC::CutChar),
        },
        32 => rng.pick(&[EC::Undo, EC::Redo]),
        33 => rng.pick(&[EC::Paste, EC::PasteCutBufferBefore, EC::PasteCutBufferAfter]),
        34 => rng.pick(&[
            EC::InsertNewline,
            EC::InsertNewlineAbove,
            EC::InsertNewlineBelow,
        ]),
        35 => rng.pick(&[
            EC::CutCurrentLine,
            EC::KillLine,
            EC::CutWordLeft,
            EC::CutBigWordRightToNext,
            EC::CutFromLineNonBlankStart,
            EC::CopyCurrentLine,
            EC::CopyToEndLinewise,
            EC::CopyLeft,
            EC::CopyRight,
        ]),
        36 => EC::CutLeftUntil(rng.pick(CHARS)),
        37 => EC::CutRightBefore(rng.pick(CHARS)),
        38 => EC::CollapseSelection(direction(rng)),
        _ => rng.pick(&[
            EC::MoveLineUp { select },
            EC::MoveLineDown { select },
            EC::MoveToEnd { select },
            EC::MoveToStart { select },
            EC::Complete,
            EC::Clear,
        ]),
    }
}

fn host_event(rng: &mut Rng) -> ReedlineEvent {
    use ReedlineEvent as RE;
    match rng.below(12) {
        0..=2 => RE::Menu(rng.pick(MENUS).to_string()),
        3 | 4 => rng.pick(&[
            RE::MenuAccept,
            RE::MenuCancel,
            RE::MenuNext,
            RE::MenuPrevious,
            RE::MenuUp,
            RE::MenuDown,
            RE::MenuLeft,
            RE::MenuRight,
            RE::MenuPageNext,
            RE::MenuPagePrevious,
        ]),
        5 => rng.pick(&[
            RE::PreviousHistory,
            RE::NextHistory,
            RE::FirstHistory,
            RE::LeaveHistory,
            RE::SearchHistory,
            RE::Up,
            RE::Down,
        ]),
        6 => rng.pick(&[
            RE::HistoryHintComplete,
            RE::HistoryHintWordComplete,
            RE::Left,
            RE::Right,
            RE::ToStart,
            RE::ToEnd,
            RE::Esc,
            RE::Repaint,
            RE::OpenEditor,
        ]),
        7 => rng.pick(&[
            RE::Enter,
            RE::Submit,
            RE::SubmitOrNewline,
            RE::CtrlC,
            RE::CtrlD,
            RE::ExecuteHostCommand("host".into()),
        ]),
        8 => RE::SwitchMode(rng.pick(&[
            PromptEditMode::Emacs,
            PromptEditMode::Default,
            PromptEditMode::Vi(PromptViMode::Normal),
            PromptEditMode::Vi(PromptViMode::Visual),
            PromptEditMode::Helix(PromptHelixMode::Select),
        ])),
        9 => RE::Multiple(vec![host_event(rng), host_event(rng)]),
        10 => RE::UntilFound(vec![host_event(rng), host_event(rng)]),
        _ => RE::Edit((0..=rng.below(3)).map(|_| command(rng)).collect()),
    }
}

/// The steps of a run, printed when one of them panics. Each is noted before
/// it is taken.
struct Steps(Vec<String>);

impl Drop for Steps {
    fn drop(&mut self) {
        if std::thread::panicking() {
            println!("{}", self.0.join("\n"));
        }
    }
}

fn step(rl: &mut Reedline, rng: &mut Rng, keys_only: bool, log: &mut Steps) {
    let prompt = RandomPrompt(rng.pick(&["", "~/é", "a\nb", "日本 "]));
    match if keys_only { 0 } else { rng.below(12) } {
        0..=5 => {
            let events: Vec<Event> = (0..=rng.below(4)).map(|_| event(rng)).collect();
            log.0.push(format!("{events:?}"));
            let _ = rl.process_input_batch(&prompt, events);
        }
        6..=8 => {
            let event = host_event(rng);
            log.0.push(format!("{event:?}"));
            let _ = rl.handle_event(&prompt, event);
        }
        9 => {
            let commands = [command(rng), command(rng)];
            log.0.push(format!("run_edit_commands {commands:?}"));
            rl.run_edit_commands(&commands);
        }
        10 => {
            log.0.push("settle, repaint".into());
            let _ = rl.settle_completions(&prompt);
            let _ = rl.repaint(&prompt);
            let _ = rl.print_history();
            let messages = vec![rng.pick(TEXTS).to_string(), rng.pick(TEXTS).to_string()];
            let _ = rl.painter.print_external_message(messages);
            let _ = rl.repaint(&prompt);
        }
        _ => {
            log.0.push("history".into());
            match rng.below(4) {
                0 => {
                    let _ = rl.history_mut().clear();
                }
                1 => {
                    let _ = rl.update_last_command_context(&|item| item);
                }
                2 => {
                    let _ = rl.toggle_history_session_matching(Some(HistorySessionId::new(1)));
                }
                _ => {
                    let _ = rl.begin_read();
                }
            }
        }
    }
}

#[rstest::rstest]
fn random_events_do_not_panic(
    #[values(0, 1, 2)] mode: usize,
    #[values(true, false)] keys_only: bool,
) {
    for seed in 0..100 {
        let mut steps = Steps(vec![format!("seed {seed}")]);
        let mut rng = Rng::new(seed);
        let mut rl = engine(&mut rng, mode);
        for _ in 0..40 {
            if rng.one_in(8) {
                let text = rng.pick(TEXTS);
                steps.0.push(format!("set_buffer {text:?}"));
                rl.editor
                    .set_buffer(text.to_string(), UndoBehavior::CreateUndoPoint);
            }
            step(&mut rl, &mut rng, keys_only, &mut steps);
            let buffer = rl.current_buffer_contents();
            assert!(buffer.is_char_boundary(rl.current_insertion_point()));
        }
    }
}
