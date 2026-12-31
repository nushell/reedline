//! No edit command may panic, whatever the cursor, the text and the arguments.
//! A panic in here takes the shell of the user down with it.

use super::{Cursor, Editor};
use crate::enums::{
    Direction, FindStop, MotionTarget, TextObject, TextObjectBracket, TextObjectQuote,
    TextObjectScope, TextObjectType, UndoBehavior, WordEdge, WordKind,
};
use crate::test_random::Rng;
use crate::{
    EditCommand, EditCommandDiscriminants as Kind, Granularity, PromptEditMode, PromptHelixMode,
    PromptViMode,
};

use std::panic::{catch_unwind, AssertUnwindSafe};
use strum::VariantArray;

/// Pieces that make an offset go wrong: graphemes of several chars, chars that
/// change length with their case, both line endings and a `\r` on its own.
const PIECES: &[&str] = &[
    "a",
    "one",
    " ",
    "  ",
    "\n",
    "\r\n",
    "\r",
    "é",
    "e\u{301}",
    "\u{301}",
    "ß",
    "İ",
    "ŉ",
    "日本",
    "👨\u{200d}👩\u{200d}👧",
    "🇩🇪",
    "\u{200b}",
    "\t",
    "(",
    ")",
    "[",
    "]",
    "{",
    "}",
    "<",
    ">",
    "\"",
    "'",
    "`",
    "$",
    "_",
    ".",
    "-",
];

fn text(rng: &mut Rng) -> String {
    (0..rng.below(9)).map(|_| rng.pick(PIECES)).collect()
}

fn a_char(rng: &mut Rng) -> char {
    rng.pick(&[
        'a', 'e', ' ', '\n', '\r', 'é', '\u{301}', '本', '(', ')', '"', '👩', '\0',
    ])
}

fn direction(rng: &mut Rng) -> Direction {
    rng.pick(&[Direction::Forward, Direction::Backward])
}

fn target(rng: &mut Rng) -> MotionTarget {
    match rng.below(9) {
        0 => MotionTarget::Grapheme(direction(rng)),
        1 => MotionTarget::Word {
            kind: rng.pick(&[WordKind::Word, WordKind::LongWord, WordKind::Unicode]),
            edge: rng.pick(&[WordEdge::Start, WordEdge::End]),
            direction: direction(rng),
        },
        2 => MotionTarget::LineEdge(direction(rng)),
        3 => MotionTarget::LineStartNonBlank,
        4 => MotionTarget::BufferEdge(direction(rng)),
        5 => MotionTarget::Line(direction(rng)),
        6 => MotionTarget::Find {
            ch: a_char(rng),
            direction: direction(rng),
            stop: rng.pick(&[FindStop::On, FindStop::Before]),
        },
        7 => MotionTarget::Position(offset(rng)),
        _ => MotionTarget::MatchingBracket,
    }
}

/// An offset a host may send: often inside the text, on any byte of it.
fn offset(rng: &mut Rng) -> usize {
    match rng.below(12) {
        0 => usize::MAX,
        _ => rng.below(40),
    }
}

fn object_type(rng: &mut Rng) -> TextObjectType {
    match rng.below(7) {
        0 => TextObjectType::Word,
        1 => TextObjectType::BigWord,
        2 => TextObjectType::Brackets(rng.pick(&[
            TextObjectBracket::Parenthesis,
            TextObjectBracket::SquareBracket,
            TextObjectBracket::CurlyBracket,
            TextObjectBracket::AngleBracket,
            TextObjectBracket::All,
        ])),
        3 => TextObjectType::Quotes(rng.pick(&[
            TextObjectQuote::SingleQuote,
            TextObjectQuote::DoubleQuote,
            TextObjectQuote::Tick,
            TextObjectQuote::All,
        ])),
        4 => TextObjectType::AnyPair,
        5 => TextObjectType::Paragraph,
        _ => TextObjectType::Pair {
            left: a_char(rng),
            right: a_char(rng),
        },
    }
}

fn text_object(rng: &mut Rng) -> TextObject {
    TextObject {
        scope: rng.pick(&[TextObjectScope::Inner, TextObjectScope::Around]),
        object_type: object_type(rng),
        check_next: rng.one_in(2),
    }
}

fn granularity(rng: &mut Rng) -> Granularity {
    rng.pick(&[Granularity::CharWise, Granularity::LineWise])
}

/// Small enough that nested repeats end.
fn count(rng: &mut Rng) -> usize {
    rng.below(4)
}

/// Matches on every command there is, so a new one has to be added here.
pub(crate) fn command(rng: &mut Rng, depth: usize) -> EditCommand {
    match rng.pick(Kind::VARIANTS) {
        Kind::MoveToStart => EditCommand::MoveToStart {
            select: rng.one_in(2),
        },
        Kind::MoveToLineStart => EditCommand::MoveToLineStart {
            select: rng.one_in(2),
        },
        Kind::MoveToLineNonBlankStart => EditCommand::MoveToLineNonBlankStart {
            select: rng.one_in(2),
        },
        Kind::MoveToEnd => EditCommand::MoveToEnd {
            select: rng.one_in(2),
        },
        Kind::MoveToLineEnd => EditCommand::MoveToLineEnd {
            select: rng.one_in(2),
        },
        Kind::MoveLineUp => EditCommand::MoveLineUp {
            select: rng.one_in(2),
        },
        Kind::MoveLineDown => EditCommand::MoveLineDown {
            select: rng.one_in(2),
        },
        Kind::MoveLeft => EditCommand::MoveLeft {
            select: rng.one_in(2),
        },
        Kind::MoveRight => EditCommand::MoveRight {
            select: rng.one_in(2),
        },
        Kind::MoveWordLeft => EditCommand::MoveWordLeft {
            select: rng.one_in(2),
        },
        Kind::MoveBigWordLeft => EditCommand::MoveBigWordLeft {
            select: rng.one_in(2),
        },
        Kind::MoveWordRight => EditCommand::MoveWordRight {
            select: rng.one_in(2),
        },
        Kind::MoveWordRightStart => EditCommand::MoveWordRightStart {
            select: rng.one_in(2),
        },
        Kind::MoveBigWordRightStart => EditCommand::MoveBigWordRightStart {
            select: rng.one_in(2),
        },
        Kind::MoveBigWordRightEnd => EditCommand::MoveBigWordRightEnd {
            select: rng.one_in(2),
        },
        Kind::MoveToPosition => EditCommand::MoveToPosition {
            position: offset(rng),
            select: rng.one_in(2),
        },
        Kind::Move => EditCommand::Move(target(rng)),
        Kind::Extend => EditCommand::Extend(target(rng)),
        Kind::Cut => EditCommand::Cut {
            target: target(rng),
            granularity: granularity(rng),
        },
        Kind::Copy => EditCommand::Copy {
            target: target(rng),
            granularity: granularity(rng),
        },
        Kind::Select => EditCommand::Select(target(rng)),
        Kind::SelectTextObject => EditCommand::SelectTextObject(text_object(rng)),
        Kind::Change => EditCommand::Change {
            target: target(rng),
            granularity: granularity(rng),
        },
        Kind::Erase => EditCommand::Erase(target(rng)),
        Kind::InsertChar => EditCommand::InsertChar(a_char(rng)),
        Kind::InsertString => EditCommand::InsertString(text(rng)),
        Kind::InsertPair => EditCommand::InsertPair {
            open: a_char(rng),
            close: a_char(rng),
        },
        Kind::InsertNewline => EditCommand::InsertNewline,
        Kind::InsertNewlineAbove => EditCommand::InsertNewlineAbove,
        Kind::InsertNewlineBelow => EditCommand::InsertNewlineBelow,
        Kind::ReplaceChar => EditCommand::ReplaceChar(a_char(rng)),
        Kind::ReplaceChars => EditCommand::ReplaceChars(offset(rng), text(rng)),
        Kind::Backspace => EditCommand::Backspace,
        Kind::BackspacePair => EditCommand::BackspacePair {
            open: a_char(rng),
            close: a_char(rng),
        },
        Kind::Delete => EditCommand::Delete,
        Kind::CutCharLeft => EditCommand::CutCharLeft,
        Kind::CutChar => EditCommand::CutChar,
        Kind::BackspaceWord => EditCommand::BackspaceWord,
        Kind::DeleteWord => EditCommand::DeleteWord,
        Kind::Clear => EditCommand::Clear,
        Kind::ClearToLineEnd => EditCommand::ClearToLineEnd,
        Kind::Complete => EditCommand::Complete,
        Kind::CutCurrentLine => EditCommand::CutCurrentLine,
        Kind::CutFromStart => EditCommand::CutFromStart,
        Kind::CutFromStartLinewise => EditCommand::CutFromStartLinewise {
            leave_blank_line: rng.one_in(2),
        },
        Kind::CutFromLineStart => EditCommand::CutFromLineStart,
        Kind::CutFromLineNonBlankStart => EditCommand::CutFromLineNonBlankStart,
        Kind::CutToEnd => EditCommand::CutToEnd,
        Kind::CutToEndLinewise => EditCommand::CutToEndLinewise {
            leave_blank_line: rng.one_in(2),
        },
        Kind::CutToLineEnd => EditCommand::CutToLineEnd,
        Kind::KillLine => EditCommand::KillLine,
        Kind::CutWordLeft => EditCommand::CutWordLeft,
        Kind::CutBigWordLeft => EditCommand::CutBigWordLeft,
        Kind::CutWordRight => EditCommand::CutWordRight,
        Kind::CutBigWordRight => EditCommand::CutBigWordRight,
        Kind::CutWordRightToNext => EditCommand::CutWordRightToNext,
        Kind::CutBigWordRightToNext => EditCommand::CutBigWordRightToNext,
        Kind::PasteCutBufferBefore => EditCommand::PasteCutBufferBefore,
        Kind::PasteCutBufferAfter => EditCommand::PasteCutBufferAfter,
        Kind::PasteAtSelectionEdge => EditCommand::PasteAtSelectionEdge {
            direction: direction(rng),
            count: count(rng),
            select_pasted: rng.one_in(2),
        },
        Kind::ReplaceSelection => EditCommand::ReplaceSelection { count: count(rng) },
        Kind::UppercaseWord => EditCommand::UppercaseWord,
        Kind::LowercaseWord => EditCommand::LowercaseWord,
        Kind::CapitalizeWord => EditCommand::CapitalizeWord,
        Kind::CapitalizeChar => EditCommand::CapitalizeChar,
        Kind::SwitchcaseChar => EditCommand::SwitchcaseChar,
        Kind::SwapWords => EditCommand::SwapWords,
        Kind::SwapGraphemes => EditCommand::SwapGraphemes,
        Kind::Undo => EditCommand::Undo,
        Kind::Redo => EditCommand::Redo,
        Kind::CutRightUntil => EditCommand::CutRightUntil(a_char(rng)),
        Kind::CutRightBefore => EditCommand::CutRightBefore(a_char(rng)),
        Kind::MoveRightUntil => EditCommand::MoveRightUntil {
            c: a_char(rng),
            select: rng.one_in(2),
        },
        Kind::MoveRightBefore => EditCommand::MoveRightBefore {
            c: a_char(rng),
            select: rng.one_in(2),
        },
        Kind::CutLeftUntil => EditCommand::CutLeftUntil(a_char(rng)),
        Kind::CutLeftBefore => EditCommand::CutLeftBefore(a_char(rng)),
        Kind::MoveLeftUntil => EditCommand::MoveLeftUntil {
            c: a_char(rng),
            select: rng.one_in(2),
        },
        Kind::MoveLeftBefore => EditCommand::MoveLeftBefore {
            c: a_char(rng),
            select: rng.one_in(2),
        },
        Kind::SelectAll => EditCommand::SelectAll,
        Kind::SelectLine => EditCommand::SelectLine,
        Kind::EraseSelection => EditCommand::EraseSelection,
        Kind::CutSelection => EditCommand::CutSelection {
            granularity: granularity(rng),
        },
        Kind::CollapseSelection => EditCommand::CollapseSelection(direction(rng)),
        Kind::CopySelection => EditCommand::CopySelection,
        Kind::LowercaseSelection => EditCommand::LowercaseSelection,
        Kind::UppercaseSelection => EditCommand::UppercaseSelection,
        Kind::SwitchcaseSelection => EditCommand::SwitchcaseSelection,
        Kind::Paste => EditCommand::Paste,
        Kind::CopyFromStart => EditCommand::CopyFromStart,
        Kind::CopyFromStartLinewise => EditCommand::CopyFromStartLinewise,
        Kind::CopyFromLineStart => EditCommand::CopyFromLineStart,
        Kind::CopyFromLineNonBlankStart => EditCommand::CopyFromLineNonBlankStart,
        Kind::CopyToEnd => EditCommand::CopyToEnd,
        Kind::CopyToEndLinewise => EditCommand::CopyToEndLinewise,
        Kind::CopyToLineEnd => EditCommand::CopyToLineEnd,
        Kind::CopyCurrentLine => EditCommand::CopyCurrentLine,
        Kind::CopyWordLeft => EditCommand::CopyWordLeft,
        Kind::CopyBigWordLeft => EditCommand::CopyBigWordLeft,
        Kind::CopyWordRight => EditCommand::CopyWordRight,
        Kind::CopyBigWordRight => EditCommand::CopyBigWordRight,
        Kind::CopyWordRightToNext => EditCommand::CopyWordRightToNext,
        Kind::CopyBigWordRightToNext => EditCommand::CopyBigWordRightToNext,
        Kind::CopyLeft => EditCommand::CopyLeft,
        Kind::CopyRight => EditCommand::CopyRight,
        Kind::CopyRightUntil => EditCommand::CopyRightUntil(a_char(rng)),
        Kind::CopyRightBefore => EditCommand::CopyRightBefore(a_char(rng)),
        Kind::CopyLeftUntil => EditCommand::CopyLeftUntil(a_char(rng)),
        Kind::CopyLeftBefore => EditCommand::CopyLeftBefore(a_char(rng)),
        Kind::SwapCursorAndAnchor => EditCommand::SwapCursorAndAnchor,
        #[cfg(feature = "system_clipboard")]
        Kind::CutSelectionSystem => EditCommand::CutSelectionSystem,
        #[cfg(feature = "system_clipboard")]
        Kind::CopySelectionSystem => EditCommand::CopySelectionSystem,
        #[cfg(feature = "system_clipboard")]
        Kind::PasteSystem => EditCommand::PasteSystem,
        #[cfg(feature = "system_clipboard")]
        Kind::OnSystemClipboard if depth == 0 => EditCommand::Undo,
        #[cfg(feature = "system_clipboard")]
        Kind::OnSystemClipboard => {
            EditCommand::OnSystemClipboard(Box::new(command(rng, depth - 1)))
        }
        Kind::Repeat if depth == 0 => EditCommand::Undo,
        Kind::Repeat => EditCommand::Repeat {
            count: count(rng),
            command: Box::new(command(rng, depth - 1)),
        },
        Kind::CutTextObject => EditCommand::CutTextObject {
            text_object: text_object(rng),
        },
        Kind::ChangeTextObject => EditCommand::ChangeTextObject {
            text_object: text_object(rng),
        },
        Kind::CopyTextObject => EditCommand::CopyTextObject {
            text_object: text_object(rng),
        },
        Kind::AddTextObject => EditCommand::AddTextObject {
            text_object: object_type(rng),
        },
        Kind::RemoveTextObject => EditCommand::RemoveTextObject {
            text_object: object_type(rng),
        },
        Kind::ReplaceTextObject => EditCommand::ReplaceTextObject {
            old: object_type(rng),
            new: object_type(rng),
        },
    }
}

fn mode(rng: &mut Rng) -> PromptEditMode {
    rng.pick(&[
        PromptEditMode::Default,
        PromptEditMode::Emacs,
        PromptEditMode::Vi(PromptViMode::Normal),
        PromptEditMode::Vi(PromptViMode::Insert),
        PromptEditMode::Vi(PromptViMode::Visual),
        PromptEditMode::Helix(PromptHelixMode::Normal),
        PromptEditMode::Helix(PromptHelixMode::Insert),
        PromptEditMode::Helix(PromptHelixMode::Select),
    ])
}

/// Leave the clipboard of whoever runs the test as it is.
pub(crate) fn use_local_clipboard(_editor: &mut Editor) {
    #[cfg(feature = "system_clipboard")]
    {
        _editor.system_clipboard = super::get_local_clipboard();
    }
}

/// Runs a few commands on a random editor, writing down what it does.
fn run(seed: u64, log: &mut String) {
    let mut rng = Rng::new(seed);
    let mut editor = Editor::default();
    use_local_clipboard(&mut editor);
    editor.set_buffer(text(&mut rng), UndoBehavior::CreateUndoPoint);
    editor.set_edit_mode(mode(&mut rng));
    // Any cursor at all: `Editor::set_insertion_point` is public.
    let cursor = Cursor::new(offset(&mut rng), offset(&mut rng));
    editor.line_buffer.set_cursor(cursor);
    if rng.one_in(2) {
        editor.commit_cursor();
    }
    for _ in 0..=rng.below(6) {
        let command = command(&mut rng, 2);
        log.push_str(&format!(
            "\n{:?} {:?} {:?} {command:?}",
            editor.edit_mode,
            editor.get_buffer(),
            editor.line_buffer.cursor()
        ));
        editor.run_edit_command(&command);

        // What the engine and the painter slice at between two commands.
        let buffer = editor.get_buffer();
        let cursor = editor.line_buffer.cursor();
        for at in [
            cursor.anchor(),
            cursor.head(),
            editor.insertion_point(),
            editor.completion_point(),
        ] {
            assert!(buffer.is_char_boundary(at), "{at} is outside the text");
        }
        editor.selection_head_cell();
    }
}

#[test]
fn no_edit_command_panics() {
    for seed in 0..40_000 {
        let mut log = String::new();
        let outcome = catch_unwind(AssertUnwindSafe(|| run(seed, &mut log)));
        assert!(outcome.is_ok(), "seed {seed} panicked after:{log}");
    }
}

#[test]
fn pasting_what_was_pasted_does_not_multiply_without_end() {
    let mut editor = Editor::default();
    editor.set_buffer("12345678".into(), UndoBehavior::CreateUndoPoint);
    editor.set_edit_mode(PromptEditMode::Helix(PromptHelixMode::Normal));
    for _ in 0..4 {
        editor.run_edit_command(&EditCommand::SelectAll);
        editor.run_edit_command(&EditCommand::CopySelection);
        editor.run_edit_command(&EditCommand::PasteAtSelectionEdge {
            direction: Direction::Forward,
            count: usize::MAX,
            select_pasted: true,
        });
    }
    assert!(editor.get_buffer().len() < 100 << 20);
}

#[test]
fn a_huge_count_ends() {
    for command in [
        EditCommand::ReplaceChars(usize::MAX, "x".into()),
        EditCommand::Repeat {
            count: usize::MAX,
            command: Box::new(EditCommand::Delete),
        },
    ] {
        let mut editor = Editor::default();
        editor.set_buffer("one".into(), UndoBehavior::CreateUndoPoint);
        editor.set_insertion_point(0);
        editor.run_edit_command(&command);
        assert!(!editor.get_buffer().contains("one"));
    }
}
