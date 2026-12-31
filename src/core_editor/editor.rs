use super::{
    edit_stack::EditStack, CaretGeometry, Clipboard, Cursor, LineBuffer, Movement, SelectionExtent,
};
#[cfg(feature = "system_clipboard")]
use crate::core_editor::get_system_clipboard;
use crate::core_editor::graphemes::{
    ensure_grapheme_boundary_prev, next_grapheme_boundary, prev_grapheme_boundary,
};
use crate::core_editor::resolve::resolve_selection;
use crate::core_editor::{commit, line, operator_span, recohere, resolve_motion, RestPolicy};
use crate::enums::{
    EditType, TextObject, TextObjectBracket, TextObjectQuote, TextObjectScope, TextObjectType,
    UndoBehavior,
};
use crate::prompt::PromptEditMode;
use crate::{core_editor::get_local_clipboard, EditCommand};
use crate::{Direction, Granularity, MotionTarget, WordEdge, WordKind};
use std::cmp::{max, min};
use std::ops::{DerefMut, Range};

/// The most copies one counted paste places, and the most runs of a repeat.
///
/// The edit modes cap a typed count at the same value. A host can build the
/// command with any count though, and `str::repeat` panics once the length
/// overflows.
pub(crate) const MAX_COUNT: usize = u16::MAX as usize;

/// The most bytes the copies of one counted paste may add up to. A paste
/// selects what it placed, so copying and pasting that again multiplies, and
/// the painter takes many times the memory of the text to lay it out.
const MAX_PASTED: usize = 4 << 20;

/// `count` copies of `content`, or as many as the limits leave.
fn copies(content: &str, count: usize) -> String {
    let fitting = (MAX_PASTED / content.len().max(1)).max(1);
    content.repeat(count.min(MAX_COUNT).min(fitting))
}

/// The brackets, then the quotes. `AnyPair` searches all of them.
const ANY_PAIRS: &[(char, char)] = &[
    ('(', ')'),
    ('[', ']'),
    ('{', '}'),
    ('<', '>'),
    ('\'', '\''),
    ('"', '"'),
    ('`', '`'),
];
pub(super) const BRACKET_PAIRS: &[(char, char)] = ANY_PAIRS.split_at(4).0;
const QUOTE_PAIRS: &[(char, char)] = ANY_PAIRS.split_at(4).1;

/// The line being edited: its text, the cursor and any selection
///
/// The [`Editor`] also keeps the undo/redo history and has facilities for
/// cut/copy/yank/paste
pub struct Editor {
    line_buffer: LineBuffer,
    cut_buffer: Box<dyn Clipboard>,
    #[cfg(feature = "system_clipboard")]
    system_clipboard: Box<dyn Clipboard>,
    edit_stack: EditStack<LineBuffer>,
    last_undo_behavior: UndoBehavior,
    edit_mode: PromptEditMode,
    /// Set when [`sync_edit_mode`](Self::sync_edit_mode) adopts a new rest
    /// policy without committing the cursor; cleared at the commit boundary.
    /// Lets the pre-paint sweep settle a command-less mode transition that
    /// would otherwise never re-normalize under the new policy.
    policy_unsettled: bool,
    /// When `true`, a grapheme left/right motion under a block caret (vi normal)
    /// crosses line terminators — `l` at a line's end lands on the next line's
    /// first grapheme, `h` at column 0 on the previous line's last. When `false`
    /// the motion is clamped to the current line (vim's default `h`/`l`). Bar
    /// carets (emacs, vi insert) always cross regardless, since a bar may rest in
    /// the gap around a `\n`. Defaults to `true`.
    cross_line_cursor: bool,
}

/// Whether an [`EditCommand`] could be applied in the current editor state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditCommandStatus {
    Applied,
    Inapplicable,
}

enum OperatorVerb {
    Cut,
    Copy,
    /// Cut, but a `LineWise` span keeps its line terminators so one blank line
    /// remains — vi's change operator (`cc`/`cj`/`cgg`). Identical to `Cut`
    /// for `CharWise` spans.
    Change,
    Erase,
}

/// Build a word [`MotionTarget`] — the shared shape the legacy `*Word*` command
/// sugar lowers to. The emacs-flavored bindings pass [`WordKind::Unicode`]
/// (UAX-29, proven equivalent to the old `*_index` scans); the big-WORD sugar
/// passes [`WordKind::LongWord`].
fn word_target(kind: WordKind, edge: WordEdge, direction: Direction) -> MotionTarget {
    MotionTarget::Word {
        kind,
        edge,
        direction,
    }
}

impl Default for Editor {
    fn default() -> Self {
        Editor {
            line_buffer: LineBuffer::new(),
            cut_buffer: get_local_clipboard(),
            #[cfg(feature = "system_clipboard")]
            system_clipboard: get_system_clipboard(),
            edit_stack: EditStack::new(),
            last_undo_behavior: UndoBehavior::CreateUndoPoint,
            edit_mode: PromptEditMode::Default,
            policy_unsettled: false,
            cross_line_cursor: true,
        }
    }
}

impl Editor {
    /// Get the current [`LineBuffer`]
    pub(crate) const fn line_buffer(&self) -> &LineBuffer {
        &self.line_buffer
    }

    /// Mutable [`LineBuffer`] access, no undo.
    pub(crate) fn line_buffer_mut(&mut self) -> &mut LineBuffer {
        &mut self.line_buffer
    }

    /// Set the [`LineBuffer`] with undo behavior.
    pub(crate) fn set_line_buffer(&mut self, line_buffer: LineBuffer, undo_behavior: UndoBehavior) {
        self.line_buffer = line_buffer;
        self.update_undo_state(undo_behavior);
    }

    pub(crate) fn run_edit_command(&mut self, command: &EditCommand) -> EditCommandStatus {
        // The wrapped command comes back through here and does the selection
        // and undo bookkeeping below itself.
        #[cfg(feature = "system_clipboard")]
        if let EditCommand::OnSystemClipboard(command) = command {
            return self.run_on_system_clipboard(command);
        }
        if let EditCommand::Repeat { count, command } = command {
            return self.repeat(*count, command);
        }
        self.run_counted(command, 1)
    }

    /// Run `command`, once. `count` reaches only the commands that
    /// [take one](EditCommand::takes_count).
    fn run_counted(&mut self, command: &EditCommand, count: usize) -> EditCommandStatus {
        let initial_cursor = self.line_buffer.cursor();
        let mut status = EditCommandStatus::Applied;

        match command {
            EditCommand::MoveToStart { select } => self.move_to_start(*select),
            EditCommand::MoveToLineStart { select } => self.move_to_line_start(*select),
            EditCommand::MoveToLineNonBlankStart { select } => {
                self.move_to_line_non_blank_start(*select)
            }
            EditCommand::MoveToEnd { select } => self.move_to_end(*select),
            EditCommand::MoveToLineEnd { select } => self.move_to_line_end(*select),
            EditCommand::MoveToPosition { position, select } => {
                self.move_head_to(*position, *select)
            }
            EditCommand::MoveLineUp { select } => self.move_line_up(*select),
            EditCommand::MoveLineDown { select } => self.move_line_down(*select),
            EditCommand::MoveLeft { select } => self.move_left(*select),
            EditCommand::MoveRight { select } => self.move_right(*select),
            EditCommand::MoveWordLeft { select } => self.move_word_left(*select),
            EditCommand::MoveBigWordLeft { select } => self.move_big_word_left(*select),
            EditCommand::MoveWordRight { select } => self.move_word_right(*select),
            EditCommand::MoveWordRightStart { select } => self.move_word_right_start(*select),
            EditCommand::MoveBigWordRightStart { select } => {
                self.move_big_word_right_start(*select)
            }
            EditCommand::MoveBigWordRightEnd { select } => self.move_big_word_right_end(*select),
            EditCommand::Move(t) => {
                let head = self.resolve_head(*t);
                self.move_head_to(head, false);
            }
            // A destination-shaped target has no travel direction for `Span`'s
            // `op_end` to bake inclusivity from: whether its landing grapheme is
            // covered turns on which side of the *anchor* it falls, which only
            // `put_cursor` can see. Helix lowers its own (`gs`) through
            // `put_cursor` in select mode too, so take that path either way.
            EditCommand::Extend(t) if t.direction().is_none() => self.apply_move(*t, true),
            EditCommand::Extend(t) => match self.caret_extent() {
                SelectionExtent::CoverLanding => self.apply_move(*t, true),
                // Backward travel departs from the visible caret, which under a
                // block caret already sits one grapheme inside the head.
                // `extend_span` would park the head on `op_end` and the caret is
                // rendered one grapheme back again, so that offset lands twice
                // and one press moves two cells (#1190). Only while the cursor
                // is still forward: once a press reverses it the caret *is* the
                // head and the offset cancels, which is why the doubling shows
                // up on the first press out of a forward selection and not after.
                //
                // `put_cursor` instead places the head so the caret comes to rest
                // exactly on the resolved target. That is `CoverLanding`'s head
                // placement inside a `Span` mode, which the two are otherwise
                // orthogonal to (see `SelectionExtent`): backward travel is the
                // one direction where `Span` has no inclusivity of its own to
                // encode, since `op_end` and the caret disagree about the same
                // grapheme.
                //
                // Forward keeps `extend_span`, since it departs from the head and
                // has no offset to undo.
                SelectionExtent::Span if t.direction() == Some(Direction::Backward) => {
                    self.apply_move(*t, true)
                }
                SelectionExtent::Span => {
                    // Only forward travel reaches here: the arms above take the
                    // directionless and backward targets. Forward departs from
                    // the head rather than the visible caret, since a forward
                    // block selection puts the caret on the near edge of its head
                    // grapheme and the head on the far edge. Departing from the
                    // caret would make an exclusive forward motion a no-op,
                    // landing on the boundary the previous `Extend` parked the
                    // head on.
                    let geom = self.caret_geometry();
                    let origin = self.line_buffer.cursor().head();
                    let op_end = resolve_motion(self.get_buffer(), origin, *t, geom).op_end;
                    let next =
                        self.line_buffer
                            .cursor()
                            .extend_span(self.get_buffer(), op_end, geom);
                    self.place(next);
                }
            },
            EditCommand::Select(t) => match self.caret_extent() {
                SelectionExtent::CoverLanding => {
                    let origin = self.insertion_point();
                    self.place(Cursor::point(origin));
                    let head = self.resolve_head(*t);
                    self.move_head_to(head, true);
                }
                SelectionExtent::Span => {
                    let geom = self.caret_geometry();
                    let origin = self.insertion_point();
                    let buf = self.get_buffer();
                    // A `Position` target can be inside a char.
                    let selection = recohere(buf, resolve_selection(buf, origin, *t, geom));
                    let selection =
                        if self.edit_mode.rest_policy().is_block() || selection.is_empty() {
                            selection
                        } else {
                            if selection.head() >= selection.anchor() {
                                selection.move_head(prev_grapheme_boundary(buf, selection.head()))
                            } else {
                                Cursor::new(
                                    prev_grapheme_boundary(buf, selection.anchor()),
                                    selection.head(),
                                )
                            }
                        };
                    self.place(selection);
                }
            },
            EditCommand::SelectTextObject(t) => {
                self.select_text_object(*t);
            }
            EditCommand::CollapseSelection(direction) => {
                let cursor = self.line_buffer.cursor();
                let pos = match direction {
                    Direction::Backward => cursor.start(),
                    Direction::Forward => cursor.end(),
                };
                self.place(Cursor::point(pos));
            }
            EditCommand::Cut {
                target,
                granularity,
            } => self.operate_to(*target, count, OperatorVerb::Cut, *granularity),
            EditCommand::Copy {
                target,
                granularity,
            } => self.operate_to(*target, count, OperatorVerb::Copy, *granularity),
            EditCommand::Change {
                target,
                granularity,
            } => self.operate_to(*target, count, OperatorVerb::Change, *granularity),
            EditCommand::Erase(t) => {
                self.operate_to(*t, count, OperatorVerb::Erase, Granularity::CharWise)
            }
            EditCommand::InsertChar(c) => self.insert_char(*c),
            EditCommand::Complete => {}
            EditCommand::InsertString(str) => self.insert_str(str),
            EditCommand::InsertPair { open, close } => self.insert_pair(*open, *close),
            EditCommand::InsertNewline => self.insert_newline(),
            EditCommand::InsertNewlineAbove => self.insert_newline_above(),
            EditCommand::InsertNewlineBelow => self.insert_newline_below(),
            EditCommand::ReplaceChar(chr) => self.replace_char(*chr),
            EditCommand::ReplaceChars(n_chars, str) => self.replace_chars(*n_chars, str),
            EditCommand::Backspace => self.backspace(),
            EditCommand::BackspacePair { open, close } => self.backspace_pair(*open, *close),
            EditCommand::Delete => self.delete(),
            EditCommand::CutChar => self.cut_char(count),
            EditCommand::CutCharLeft => self.cut_char_left(count),
            EditCommand::BackspaceWord => self.line_buffer.delete_word_left(),
            EditCommand::DeleteWord => {
                self.clear_selection();
                self.line_buffer.delete_word_right();
            }
            EditCommand::Clear => self.line_buffer.clear(),
            EditCommand::ClearToLineEnd => {
                self.clear_selection();
                self.line_buffer.clear_to_line_end();
            }
            EditCommand::CutCurrentLine => self.cut_current_line(),
            EditCommand::CutFromStart => self.cut_from_start(),
            EditCommand::CutFromStartLinewise { leave_blank_line } => {
                self.cut_from_start_linewise(*leave_blank_line)
            }
            EditCommand::CutFromLineStart => self.cut_from_line_start(),
            EditCommand::CutFromLineNonBlankStart => self.cut_from_line_non_blank_start(),
            EditCommand::CutToEnd => self.cut_from_end(),
            EditCommand::CutToEndLinewise { leave_blank_line } => {
                self.cut_from_end_linewise(*leave_blank_line)
            }
            EditCommand::CutToLineEnd => self.cut_to_line_end(),
            EditCommand::KillLine => self.kill_line(),
            EditCommand::CutWordLeft => self.cut_word_left(),
            EditCommand::CutBigWordLeft => self.cut_big_word_left(),
            EditCommand::CutWordRight => self.cut_word_right(),
            EditCommand::CutBigWordRight => self.cut_big_word_right(),
            EditCommand::CutWordRightToNext => self.cut_word_right_to_next(),
            EditCommand::CutBigWordRightToNext => self.cut_big_word_right_to_next(),
            EditCommand::PasteCutBufferBefore => self.paste_cut_buffer_before(),
            EditCommand::PasteCutBufferAfter => self.paste_cut_buffer_after(),
            EditCommand::PasteAtSelectionEdge {
                direction,
                count,
                select_pasted,
            } => self.paste_at_selection_edge(*direction, *count, *select_pasted),
            EditCommand::ReplaceSelection { count } => self.replace_selection(*count),
            EditCommand::UppercaseWord => self.line_buffer.uppercase_word(),
            EditCommand::LowercaseWord => self.line_buffer.lowercase_word(),
            EditCommand::CapitalizeWord => self.line_buffer.capitalize_word(),
            EditCommand::SwitchcaseChar => self.line_buffer.switchcase_char(),
            EditCommand::CapitalizeChar => self.line_buffer.capitalize_char(),
            EditCommand::SwapWords => self.line_buffer.swap_words(),
            EditCommand::SwapGraphemes => self.line_buffer.swap_graphemes(),
            EditCommand::Undo => self.undo(),
            EditCommand::Redo => self.redo(),
            EditCommand::CutRightUntil(c) => self.cut_right_until_char(*c, false, true),
            EditCommand::CutRightBefore(c) => self.cut_right_until_char(*c, true, true),
            EditCommand::MoveRightUntil { c, select } => {
                self.move_right_until_char(*c, false, true, *select)
            }
            EditCommand::MoveRightBefore { c, select } => {
                self.move_right_until_char(*c, true, true, *select)
            }
            EditCommand::CutLeftUntil(c) => self.cut_left_until_char(*c, false, true),
            EditCommand::CutLeftBefore(c) => self.cut_left_until_char(*c, true, true),
            EditCommand::MoveLeftUntil { c, select } => {
                self.move_left_until_char(*c, false, true, *select)
            }
            EditCommand::MoveLeftBefore { c, select } => {
                self.move_left_until_char(*c, true, true, *select)
            }
            EditCommand::SelectAll => self.select_all(),
            EditCommand::SelectLine => self.select_line(),
            EditCommand::CutSelection { granularity } => {
                self.cut_selection_to_cut_buffer(*granularity)
            }
            EditCommand::EraseSelection => self.erase_selection(),
            EditCommand::CopySelection => {
                status = self.copy_selection_to_cut_buffer();
            }
            EditCommand::LowercaseSelection => self.lowercase_selection(),
            EditCommand::UppercaseSelection => self.uppercase_selection(),
            EditCommand::SwitchcaseSelection => self.switchcase_selection(),
            // Same command as `PasteCutBufferBefore`, both names are public
            EditCommand::Paste => self.paste_cut_buffer_before(),
            EditCommand::CopyFromStart => self.copy_from_start(),
            EditCommand::CopyFromStartLinewise => self.copy_from_start_linewise(),
            EditCommand::CopyFromLineStart => self.copy_from_line_start(),
            EditCommand::CopyFromLineNonBlankStart => self.copy_from_line_non_blank_start(),
            EditCommand::CopyToEnd => self.copy_from_end(),
            EditCommand::CopyToEndLinewise => self.copy_from_end_linewise(),
            EditCommand::CopyToLineEnd => self.copy_to_line_end(),
            EditCommand::CopyWordLeft => self.copy_word_left(),
            EditCommand::CopyBigWordLeft => self.copy_big_word_left(),
            EditCommand::CopyWordRight => self.copy_word_right(),
            EditCommand::CopyBigWordRight => self.copy_big_word_right(),
            EditCommand::CopyWordRightToNext => self.copy_word_right_to_next(),
            EditCommand::CopyBigWordRightToNext => self.copy_big_word_right_to_next(),
            EditCommand::CopyRightUntil(c) => self.copy_right_until_char(*c, false, true),
            EditCommand::CopyRightBefore(c) => self.copy_right_until_char(*c, true, true),
            EditCommand::CopyLeftUntil(c) => self.copy_left_until_char(*c, false, true),
            EditCommand::CopyLeftBefore(c) => self.copy_left_until_char(*c, true, true),
            EditCommand::CopyCurrentLine => {
                let range = self.line_buffer.current_line_range();
                let copy_slice = &self.line_buffer.get_buffer()[range];
                if !copy_slice.is_empty() {
                    self.cut_buffer.set(copy_slice, Granularity::LineWise);
                }
            }
            EditCommand::CopyLeft => {
                let insertion_offset = self.line_buffer.insertion_point();
                if insertion_offset > 0 {
                    let left_index = self.line_buffer.grapheme_left_index();
                    let copy_range = left_index..insertion_offset;
                    self.cut_buffer.set(
                        &self.line_buffer.get_buffer()[copy_range],
                        Granularity::CharWise,
                    );
                }
            }
            EditCommand::CopyRight => {
                let insertion_offset = self.line_buffer.insertion_point();
                let right_index = self.line_buffer.grapheme_right_index();
                if right_index > insertion_offset {
                    let copy_range = insertion_offset..right_index;
                    self.cut_buffer.set(
                        &self.line_buffer.get_buffer()[copy_range],
                        Granularity::CharWise,
                    );
                }
            }
            EditCommand::SwapCursorAndAnchor => self
                .line_buffer
                .set_cursor(self.line_buffer.cursor().flip()),
            #[cfg(feature = "system_clipboard")]
            EditCommand::CutSelectionSystem => self.cut_selection_to_system(),
            #[cfg(feature = "system_clipboard")]
            EditCommand::CopySelectionSystem => {
                status = self.copy_selection_to_system();
            }
            #[cfg(feature = "system_clipboard")]
            EditCommand::PasteSystem => self.paste_from_system(),
            // Handled before the match, see the top of this function.
            #[cfg(feature = "system_clipboard")]
            EditCommand::OnSystemClipboard(_) => (),
            EditCommand::Repeat { .. } => (),
            EditCommand::CutTextObject { text_object } => {
                self.operate_on_text_object(*text_object, OperatorVerb::Cut, count)
            }
            EditCommand::ChangeTextObject { text_object } => {
                self.operate_on_text_object(*text_object, OperatorVerb::Change, count)
            }
            EditCommand::CopyTextObject { text_object } => {
                self.operate_on_text_object(*text_object, OperatorVerb::Copy, count)
            }
            EditCommand::AddTextObject { text_object } => self.add_text_object(*text_object),
            EditCommand::RemoveTextObject { text_object } => self.remove_text_object(*text_object),
            EditCommand::ReplaceTextObject { old, new } => self.replace_text_object(*old, *new),
        }
        // The system clipboard twin of `CopySelection` below. It sits apart
        // because a `cfg` cannot gate one alternative of a pattern.
        #[cfg(feature = "system_clipboard")]
        let system_copy = matches!(command, EditCommand::CopySelectionSystem);
        #[cfg(not(feature = "system_clipboard"))]
        let system_copy = false;
        let leaves_selection = matches!(command.edit_type(), EditType::MoveCursor { select: true })
            || matches!(
                command,
                EditCommand::PasteAtSelectionEdge { .. } | EditCommand::ReplaceSelection { .. }
            )
            || ((system_copy
                || matches!(
                    command,
                    EditCommand::CopySelection
                        | EditCommand::LowercaseSelection
                        | EditCommand::UppercaseSelection
                        | EditCommand::SwitchcaseSelection
                ))
                && self.edit_mode.retains_selection_after_edit())
            || matches!(
                command,
                EditCommand::ReplaceTextObject { .. }
                    | EditCommand::AddTextObject { .. }
                    | EditCommand::RemoveTextObject { .. }
                    | EditCommand::CutTextObject { .. }
                    | EditCommand::ChangeTextObject { .. }
                    | EditCommand::CopyTextObject { .. }
            );
        if !leaves_selection {
            self.clear_selection();
        }

        self.commit_cursor();

        if matches!(command.edit_type(), EditType::MoveCursor { .. })
            && self.line_buffer.cursor() == initial_cursor
        {
            return EditCommandStatus::Inapplicable;
        }

        let new_undo_behavior = match (command, command.edit_type()) {
            (_, EditType::MoveCursor { .. }) => UndoBehavior::MoveCursor,
            (EditCommand::InsertChar(c), EditType::EditText) => UndoBehavior::InsertCharacter(*c),
            (EditCommand::Delete, EditType::EditText) => {
                let deleted_char = self.edit_stack.current().grapheme_right().chars().next();
                UndoBehavior::Delete(deleted_char)
            }
            (EditCommand::Backspace, EditType::EditText) => {
                let deleted_char = self.edit_stack.current().grapheme_left().chars().next();
                UndoBehavior::Backspace(deleted_char)
            }
            (_, EditType::UndoRedo | EditType::NoOp) => UndoBehavior::NoOp,
            (_, _) => UndoBehavior::CreateUndoPoint,
        };

        self.update_undo_state(new_undo_behavior);
        status
    }

    pub(crate) fn clear_selection(&mut self) {
        // Collapse to the caret (the visible position), not merely drop the
        // anchor: under `Block` the stored head sits on the far edge, so dropping
        // the anchor alone would strand the cursor one grapheme past where it
        // shows. Collapsing to `point(caret)` keeps it put; the commit boundary
        // re-widens it under the active policy. The caret is the editor's
        // policy-aware one: `LineBuffer::collapse_to_caret` always reads block
        // geometry, which under a bar steps a forward head back a grapheme.
        let caret = self.insertion_point();
        self.line_buffer.set_cursor(Cursor::point(caret));
    }

    fn operate(&mut self, selection: Cursor, verb: OperatorVerb, granularity: Granularity) {
        // `register` is the span the cut buffer keeps; `delete` is the span that
        // leaves the buffer. They coincide except for a linewise Cut/Copy of the
        // *last* line: the deletion eats the preceding terminator so no blank line
        // is stranded, but the register must hold only the line's content —
        // otherwise a later linewise paste re-introduces that newline as a
        // spurious leading blank line.
        let (register, delete) = match granularity {
            Granularity::CharWise => {
                let r = selection.start()..selection.end();
                (r.clone(), r)
            }
            Granularity::LineWise => {
                let buf = self.get_buffer();
                let s = line::start_of_line(buf, selection.start());
                match verb {
                    // Change keeps the line terminators: only the lines'
                    // content is consumed, so one blank line remains for the
                    // re-entered insert mode. Register and deletion coincide.
                    OperatorVerb::Change => {
                        let r = s..line::end_of_line(buf, selection.end());
                        (r.clone(), r)
                    }
                    // Cut/Copy/Erase consume whole lines including the trailing
                    // `\n`. On the last line (no trailing `\n`) the *deletion*
                    // eats the whole preceding terminator instead so no stray
                    // blank line is left — 2 bytes for a `\r\n`, so the `\r` is
                    // not orphaned (e.g. a CRLF history entry "ab\r\ncd" + `dd`
                    // → "ab"; the buffer can carry CR, see `LineBuffer`'s
                    // line-ending contract). The *register* keeps just `s..e` so
                    // a later linewise paste does not gain a leading blank line.
                    _ => {
                        let e = line::start_of_next_line(buf, selection.end()).unwrap_or(buf.len());
                        let delete_start = if e == buf.len() && s > 0 {
                            if buf[..s].ends_with("\r\n") {
                                s - 2
                            } else {
                                s - 1
                            }
                        } else {
                            s
                        };
                        (s..e, delete_start..e)
                    }
                }
            }
        };

        match verb {
            OperatorVerb::Cut => {
                self.copy_range_with(register, granularity);
                self.line_buffer.clear_range_safe(delete.clone());
                self.line_buffer.set_insertion_point(delete.start);
            }
            // Change's register and deletion coincide, so one range suffices.
            OperatorVerb::Change => self.cut_range_with(delete, granularity),
            OperatorVerb::Copy => self.copy_range_with(register, granularity),
            OperatorVerb::Erase => {
                self.line_buffer.clear_range_safe(delete.clone());
                self.line_buffer.set_insertion_point(delete.start);
            }
        }
    }

    /// Plant or clear a selection anchor explicitly — retained only for test
    /// setup. Production selections open through [`move_head_to`](Self::move_head_to)
    /// (`put_cursor`) or the `Block` min-width-1 commit, neither of which needs
    /// this.
    #[cfg(test)]
    fn update_selection_anchor(&mut self, select: bool) {
        if select {
            if self.line_buffer.selection_anchor().is_none() {
                let head = self.line_buffer.cursor().head();
                self.line_buffer
                    .set_cursor(Cursor::new(self.insertion_point(), head));
            }
        } else {
            self.clear_selection();
        }
    }

    /// Set the current edit mode
    pub fn set_edit_mode(&mut self, mode: PromptEditMode) {
        // Called on every repaint, so skip the work when nothing relevant moved.
        // `commit_cursor` depends only on the rest policy, and the cursor is
        // already committed under the old one; re-normalize only when the policy
        // actually changes (e.g. Vi insert → normal tightens to `OnGrapheme`).
        let policy_changed = mode.rest_policy() != self.edit_mode.rest_policy();
        self.edit_mode = mode;
        // `sync_edit_mode` may have already adopted this policy without
        // committing (a command-less transition), so `policy_changed` can read
        // false here even though the cursor still owes a settle.
        if policy_changed || self.policy_unsettled {
            self.commit_cursor();
        }
    }

    /// Whether a rest-policy change is awaiting a commit (see
    /// [`policy_unsettled`](Self::policy_unsettled) field).
    pub(crate) fn policy_unsettled(&self) -> bool {
        self.policy_unsettled
    }

    /// Set whether a block-caret left/right motion crosses line terminators (see
    /// the [`cross_line_cursor`](Self::cross_line_cursor) field).
    pub(crate) fn set_cross_line_cursor(&mut self, cross: bool) {
        self.cross_line_cursor = cross;
    }

    /// Adopt `mode`'s rest policy *without* committing the cursor.
    ///
    /// Called at the parse seam, before the events a mode transition emitted
    /// are run, so those commands resolve under the new `RestPolicy` (e.g.
    /// the Esc→normal grapheme step-back reads `OnGrapheme`). The cursor is
    /// deliberately left where insert mode put it: the emitted commands move
    /// and commit it under the new policy, and any no-command transition is
    /// settled by the pre-paint `set_edit_mode`. Committing here would pull a
    /// caret at the line end back a grapheme, double-stepping the Esc move.
    pub fn sync_edit_mode(&mut self, mode: PromptEditMode) {
        if mode.rest_policy() != self.edit_mode.rest_policy() {
            self.policy_unsettled = true;
        }
        self.edit_mode = mode;
    }

    /// Normalize the cursor at the single commit boundary: clamp + grapheme-snap
    /// (universal), then apply the active mode's [`RestPolicy`]. Total and
    /// idempotent, so it is safe to call after any state change — including ones
    /// that move the cursor outside the command path (e.g. history navigation),
    /// which must still settle a vi-normal caret off the line end.
    pub(crate) fn commit_cursor(&mut self) {
        let committed = commit(
            self.line_buffer.get_buffer(),
            self.line_buffer.cursor(),
            self.edit_mode.rest_policy(),
        );
        self.line_buffer.set_cursor(committed);
        self.policy_unsettled = false;
    }

    /// Plain head move with no `put_cursor` geometry — retained only for test
    /// setup. Production motions route through [`move_head_to`](Self::move_head_to)
    /// so selections get the inclusive anchor-flip.
    #[cfg(test)]
    fn move_to_position(&mut self, position: usize, select: bool) {
        // Extending from a point plants the anchor at the old head, which is
        // what opens the selection.
        let cursor = if select {
            self.line_buffer.cursor().move_head(position)
        } else {
            Cursor::point(position)
        };
        self.line_buffer.set_cursor(cursor);
    }

    /// Resolve a motion target to the byte the caret should land on.
    ///
    /// The origin is always the visible caret (Helix `move_horizontally` does the
    /// same: `range.cursor()` is the origin for both Move and Extend). The
    /// returned target is fed to [`Cursor::put_cursor`], which places the head and
    /// flips the anchor as needed — so there is no head-vs-caret origin split.
    fn resolve_head(&self, target: MotionTarget) -> usize {
        let buf = self.line_buffer.get_buffer();
        // Origin is the visible cursor position — `insertion_point()` already
        // resolves that per policy (head for Between, caret for Block).
        let origin = self.insertion_point();
        let head = resolve_motion(buf, origin, target, self.caret_geometry()).head;
        // Only a block-caret grapheme step needs a line policy at the edges; every
        // other target's line-crossing is already fixed by `resolve_motion`, and a
        // bar caret (`Between`) moves freely across the terminator either way.
        // `BlockOverNewline` opts out: the terminator is a cell it may rest on, so
        // the raw step is already the landing and clamping or skipping would put
        // the newline out of reach.
        if let MotionTarget::Grapheme(direction) = target {
            if self.caret_geometry() == CaretGeometry::Block
                && !self.edit_mode.rest_policy().covers_terminator()
            {
                return self.grapheme_line_policy(buf, origin, head, direction);
            }
        }
        head
    }

    /// The block-caret line policy for one grapheme step (`h`/`l` in vi
    /// normal/visual): per [`cross_line_cursor`](Self::cross_line_cursor), either
    /// clamp the landing to the current line, or cross the terminator onto a real
    /// cell on the adjacent line. `origin` is the step's start, `head` its raw
    /// one-grapheme landing.
    ///
    /// This is a *movement-landing* transform only. Operator spans (`d`/`c`/`y`)
    /// deliberately bypass it — they resolve straight through `resolve_motion` and
    /// delete the literal grapheme range, which must not skip the `\n` (e.g. `dl`
    /// deletes the char under the caret, never the line break). So the flag steers
    /// where the caret *rests*, not how far an operator reaches.
    fn grapheme_line_policy(
        &self,
        buf: &str,
        origin: usize,
        head: usize,
        direction: Direction,
    ) -> usize {
        if !self.cross_line_cursor {
            // vim-strict: the caret may not leave the current line.
            return match direction {
                Direction::Backward => head.max(line::start_of_line(buf, origin)),
                Direction::Forward => head.min(line::end_of_line(buf, origin)),
            };
        }
        // Cross the terminator so the caret lands on a real cell, not the `\n`.
        // Forward: skip onto the next line's first grapheme. Backward: step once
        // more onto the previous line's last grapheme — unless that line is *also*
        // a terminator (an empty line), where column 0 is the only cell.
        let is_terminator = |pos: usize| buf[pos..].starts_with(['\r', '\n']);
        if !is_terminator(head) {
            return head;
        }
        match direction {
            Direction::Forward => next_grapheme_boundary(buf, head),
            Direction::Backward => {
                let back = prev_grapheme_boundary(buf, head);
                if is_terminator(back) {
                    head // previous line is empty — rest on its column 0
                } else {
                    back
                }
            }
        }
    }

    /// Caret geometry of the active mode: [`CaretGeometry::Block`] for vi normal
    /// / visual (an inclusive motion lands *on* a grapheme and the operator eats
    /// it), [`CaretGeometry::Bar`] for emacs / vi insert (`Between`, resting on
    /// the trailing boundary). Drives the forward word-end landing and operator
    /// inclusivity in [`resolve_motion`] and the selection extension in
    /// [`Cursor::put_cursor`].
    fn caret_geometry(&self) -> CaretGeometry {
        if self.edit_mode.rest_policy() == RestPolicy::Between {
            CaretGeometry::Bar
        } else {
            CaretGeometry::Block
        }
    }

    /// Place the caret on the grapheme at `target` via [`Cursor::put_cursor`]
    /// (Helix's central op), collapsing the selection unless `select` keeps the
    /// anchor, then normalize at the commit boundary (RestPolicy snap and
    /// selection bookkeeping). The per-mode geometry (inclusive block vs
    /// exclusive bar) rides on [`caret_geometry`](Self::caret_geometry), so
    /// inclusivity is carried by the range itself — there is no
    /// `selection_inclusive` side-channel to maintain.
    ///
    /// The sink for [`CoverLanding`](SelectionExtent::CoverLanding) placement:
    /// every `Move`, and every `Extend` under that extent, funnels here after
    /// its target is resolved via [`resolve_motion`]. [`SelectionExtent::Span`]
    /// extension goes around it through [`Cursor::extend_span`].
    ///
    /// `MoveToPosition` brings any offset a host sends, so a `target` past the
    /// text or inside a char is moved back to the next valid one.
    fn move_head_to(&mut self, target: usize, select: bool) {
        let target = self.line_buffer.get_buffer().floor_char_boundary(target);
        let next = self.line_buffer.cursor().put_cursor(
            self.line_buffer.get_buffer(),
            target,
            Movement::select(select),
            self.caret_geometry(),
        );
        self.place(next);
    }

    /// Install an already-placed [`Cursor`] and normalize it at the commit
    /// boundary — the shared tail of every placement strategy ([`put_cursor`]'s
    /// `CoverLanding` via [`move_head_to`](Self::move_head_to), [`extend_span`]'s
    /// `Span`). The strategy decides *where* the caret goes; `place` is *how* it
    /// lands: `set_cursor` then [`commit_cursor`](Self::commit_cursor).
    ///
    /// [`put_cursor`]: Cursor::put_cursor
    /// [`extend_span`]: Cursor::extend_span
    fn place(&mut self, next: Cursor) {
        self.line_buffer.set_cursor(next);
        self.commit_cursor();
    }

    /// The active mode's selection model: how `Extend` places the head (vi-visual
    /// `CoverLanding` vs bar/helix `Span`). Orthogonal to [`caret_geometry`](Self::caret_geometry).
    fn caret_extent(&self) -> SelectionExtent {
        self.edit_mode.selection_extent()
    }

    /// Lower a [`MotionTarget`] onto the cursor (the `Move`/`Extend` path):
    /// resolve the head per the active policy, then place it — collapsing the
    /// selection unless `select` keeps the anchor. The shared sink the legacy
    /// `MoveWord*` sugar funnels through, so they behave identically to an
    /// equivalent `Move`/`Extend` command.
    fn apply_move(&mut self, target: MotionTarget, select: bool) {
        let head = self.resolve_head(target);
        self.move_head_to(head, select);
    }

    /// Lower an operator over a [`MotionTarget`] onto the buffer (the
    /// `Cut`/`Copy` path) at char-wise granularity. The shared sink the legacy
    /// `CutWord*`/`CopyWord*` sugar funnels through: `operator_span`'s `op_end`
    /// already encodes inclusivity, so the consumed range matches the old
    /// hand-built `insertion_point..*_index` ranges.
    fn apply_operator(&mut self, target: MotionTarget, verb: OperatorVerb) {
        self.operate_to(target, 1, verb, Granularity::CharWise);
    }

    /// Run an operator once, over all `count` steps of `target`.
    fn operate_to(
        &mut self,
        target: MotionTarget,
        count: usize,
        verb: OperatorVerb,
        granularity: Granularity,
    ) {
        let sel = operator_span(
            self.get_buffer(),
            self.insertion_point(),
            target,
            count,
            self.caret_geometry(),
        );
        self.operate(sel, verb, granularity);
    }

    pub(crate) fn move_line_up(&mut self, select: bool) {
        if let Some(target) = self.line_buffer.line_up_target() {
            self.move_head_to(target, select);
        }
    }

    pub(crate) fn move_line_down(&mut self, select: bool) {
        if let Some(target) = self.line_buffer.line_down_target() {
            self.move_head_to(target, select);
        }
    }

    /// Get the text of the buffer
    pub fn get_buffer(&self) -> &str {
        self.line_buffer.get_buffer()
    }

    /// Edit the [`LineBuffer`] in an undo-safe manner.
    pub(crate) fn edit_buffer<F>(&mut self, func: F, undo_behavior: UndoBehavior)
    where
        F: FnOnce(&mut LineBuffer),
    {
        self.update_undo_state(undo_behavior);
        func(&mut self.line_buffer);
    }

    /// Replace the text of the buffer and put the cursor at its end, with the
    /// given [`UndoBehavior`].
    pub fn set_buffer(&mut self, buffer: String, undo_behavior: UndoBehavior) {
        self.line_buffer.set_buffer(buffer);
        // History navigation replaces the buffer outside the command path, so
        // normalize the cursor here too (e.g. Vi normal must not sit past the end).
        self.commit_cursor();
        self.update_undo_state(undo_behavior);
    }

    /// Move the cursor to the byte offset `offset`, dropping any selection.
    ///
    /// An offset past the end of the buffer or inside a grapheme moves back to
    /// the nearest grapheme boundary, and the edit mode may adjust it further:
    /// a block cursor never rests past the last grapheme of a line.
    pub fn set_insertion_point(&mut self, offset: usize) {
        let offset = ensure_grapheme_boundary_prev(self.line_buffer.get_buffer(), offset);
        self.place(Cursor::point(offset));
    }

    /// The byte offset of the cursor in the buffer: where an insertion lands.
    pub fn insertion_point(&self) -> usize {
        // The visible / edit position is policy-dependent: a `Between` (bar)
        // cursor sits at the head; a `Block` cursor sits at the caret (its left
        // edge). This is the one place that distinction lives — motions, edits
        // and callers all read it from here.
        let cursor = self.line_buffer.cursor();
        if self.edit_mode.rest_policy() == RestPolicy::Between {
            cursor.head()
        } else {
            cursor.caret(self.line_buffer.get_buffer())
        }
    }

    /// Where completion treats the cursor: the *end* of the word under it.
    ///
    /// A caret cursor rests *on* a grapheme and [`Self::insertion_point`]
    /// reports that grapheme's start, so completing there strands it
    /// (`foo` -> `foobaro`). Complete at its far edge instead — where insert
    /// mode sits, since leaving insert steps one grapheme back.
    pub(crate) fn completion_point(&self) -> usize {
        let pos = self.insertion_point();
        if self.edit_mode.rest_policy() == RestPolicy::Between {
            return pos;
        }
        let buf = self.line_buffer.get_buffer();
        // Grapheme-aware: `pos + 1` would split a multi-byte grapheme.
        // Yields `buf.len()` at the end, so no separate guard.
        let next = next_grapheme_boundary(buf, pos);
        // No current policy rests the caret *on* a line terminator (`Block`
        // widens backward off it), but a Helix-faithful policy that does would
        // otherwise pull the newline into the completed span and join the two
        // lines. The word ends at the caret there.
        if buf[pos..next].starts_with(['\n', '\r']) {
            pos
        } else {
            next
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.line_buffer.is_empty()
    }

    pub(crate) fn is_cursor_at_first_line(&self) -> bool {
        self.line_buffer.is_cursor_at_first_line()
    }

    pub(crate) fn is_cursor_at_last_line(&self) -> bool {
        self.line_buffer.is_cursor_at_last_line()
    }

    /// Whether the cursor holds a selection rather than resting as a caret.
    ///
    /// Under a bar caret the resting cursor is an empty point, so any
    /// non-empty cursor is a selection and shape settles it. A block caret
    /// rests as a min-width-1 range, so shape alone cannot tell a resting
    /// caret from a `v`-started one-grapheme selection; only the mode can.
    /// Asking the mode under a bar caret too would miss the shift-selections
    /// emacs and vi insert can hold.
    pub(crate) fn cursor_is_a_selection(&self) -> bool {
        let cursor = self.line_buffer.cursor();
        if self.caret_geometry() == CaretGeometry::Block {
            next_grapheme_boundary(self.get_buffer(), cursor.start()) < cursor.end()
                || (!cursor.is_empty() && self.edit_mode.is_selection_mode())
        } else {
            !cursor.is_empty()
        }
    }

    pub(crate) fn is_cursor_at_buffer_end(&self) -> bool {
        let buf = self.get_buffer();
        // A selection is never a clean end-of-buffer point: accepting a hint
        // here would run through `prepare_append_at_buffer_end` and silently
        // drop it.
        if self.cursor_is_a_selection() {
            return false;
        }
        // Measure from the visible caret: `insertion_point` already resolves
        // the covered grapheme for Block and the trailing gap for Bar, whether
        // the cursor is a point or a min-width-1 block.
        let caret = self.insertion_point();
        if self.caret_geometry() == CaretGeometry::Block {
            next_grapheme_boundary(buf, caret) == buf.len()
        } else {
            caret == buf.len()
        }
    }

    pub(crate) fn reset_undo_stack(&mut self) {
        self.edit_stack.reset();
    }

    pub(crate) fn move_to_start(&mut self, select: bool) {
        self.move_head_to(0, select);
    }

    pub(crate) fn move_to_end(&mut self, select: bool) {
        self.move_head_to(self.line_buffer.len(), select);
    }

    /// Place the edit point *past the last grapheme* (at `len`) so the next
    /// insert appends rather than splitting. A block caret rests one grapheme
    /// inward from the end, so a plain insert there lands *before* the final
    /// character — accepting a trailing history hint must append instead. Does
    /// not commit, so the following `InsertString` reads this position.
    pub(crate) fn prepare_append_at_buffer_end(&mut self) {
        // Collapse to a bare point, don't just move the head: a resting block
        // caret is anchored (a helix "cursor" is a 1-wide selection), and
        // `set_insertion_point` would keep that anchor. The append then runs
        // through `insert_str`'s `delete_selection` and eats the covered
        // grapheme -- accepting the hint "-add" on "ssh" gave "ss-add".
        self.line_buffer
            .set_cursor(Cursor::point(self.line_buffer.len()));
    }

    pub(crate) fn move_to_line_start(&mut self, select: bool) {
        self.move_head_to(self.line_buffer.line_start_index(), select);
    }

    pub(crate) fn move_to_line_non_blank_start(&mut self, select: bool) {
        self.move_head_to(self.line_buffer.line_non_blank_start_index(), select);
    }

    pub(crate) fn move_to_line_end(&mut self, select: bool) {
        self.move_head_to(self.line_buffer.find_current_line_end(), select);
    }

    fn undo(&mut self) {
        let val = self.edit_stack.undo();
        self.line_buffer = val.clone();
    }

    fn redo(&mut self) {
        let val = self.edit_stack.redo();
        self.line_buffer = val.clone();
    }

    pub(crate) fn update_undo_state(&mut self, undo_behavior: UndoBehavior) {
        if matches!(undo_behavior, UndoBehavior::NoOp) {
            self.last_undo_behavior = UndoBehavior::NoOp;
            return;
        }
        if !undo_behavior.create_undo_point_after(&self.last_undo_behavior) {
            self.edit_stack.undo();
        }
        self.edit_stack.insert(self.line_buffer.clone());
        self.last_undo_behavior = undo_behavior;
    }

    // The dedicated `*Linewise` cut/copy methods below back the legacy public
    // `EditCommand` variants only — every builtin binding now lowers through
    // `operate` + `Granularity::LineWise` (with the `Change` verb covering the
    // `leave_blank_line` flavor). Linewise span fixes belong in `operate` /
    // `core_editor::line`, not here.

    fn cut_current_line(&mut self) {
        let deletion_range = self.line_buffer.current_line_range();

        let cut_slice = &self.line_buffer.get_buffer()[deletion_range.clone()];
        if !cut_slice.is_empty() {
            self.cut_buffer.set(cut_slice, Granularity::LineWise);
            self.line_buffer.set_insertion_point(deletion_range.start);
            self.line_buffer.clear_range(deletion_range);
        }
    }

    fn cut_from_start(&mut self) {
        let insertion_offset = self.line_buffer.insertion_point();
        if insertion_offset > 0 {
            self.cut_buffer.set(
                &self.line_buffer.get_buffer()[..insertion_offset],
                Granularity::CharWise,
            );
            self.line_buffer.clear_to_insertion_point();
        }
    }

    fn cut_from_start_linewise(&mut self, leave_blank_line: bool) {
        let insertion_offset = self.line_buffer.insertion_point();
        let end_offset = self.line_buffer.get_buffer()[insertion_offset..]
            .find('\n')
            .map_or(self.line_buffer.len(), |offset| {
                // When leave_blank_line is true, we do **not** add 1 to the offset
                // So there will remain an empty line after the operation
                if leave_blank_line {
                    insertion_offset + offset
                } else {
                    insertion_offset + offset + 1
                }
            });
        if end_offset > 0 {
            self.cut_buffer.set(
                &self.line_buffer.get_buffer()[..end_offset],
                Granularity::LineWise,
            );
            self.line_buffer.clear_range(0..end_offset);
            self.line_buffer.move_to_start();
        }
    }

    fn cut_from_line_start(&mut self) {
        self.clear_selection();
        let previous_offset = self.line_buffer.insertion_point();
        self.line_buffer.move_to_line_start();
        let deletion_range = self.line_buffer.insertion_point()..previous_offset;
        let cut_slice = &self.line_buffer.get_buffer()[deletion_range.clone()];
        if !cut_slice.is_empty() {
            self.cut_buffer.set(cut_slice, Granularity::CharWise);
            self.line_buffer.clear_range(deletion_range);
        }
    }

    fn cut_from_line_non_blank_start(&mut self) {
        let cursor_pos = self.line_buffer.insertion_point();
        self.line_buffer.move_to_line_non_blank_start();
        let other_pos = self.line_buffer.insertion_point();
        let deletion_range = min(cursor_pos, other_pos)..max(cursor_pos, other_pos);
        self.cut_range(deletion_range);
    }

    /// Collapses a selection to the caret first, as the other cuts from the
    /// caret do: one that reaches past the caret would point past the end of
    /// the text once that is gone.
    fn cut_from_end(&mut self) {
        self.clear_selection();
        let cut_slice = &self.line_buffer.get_buffer()[self.line_buffer.insertion_point()..];
        if !cut_slice.is_empty() {
            self.cut_buffer.set(cut_slice, Granularity::CharWise);
            self.line_buffer.clear_to_end();
        }
    }

    fn cut_from_end_linewise(&mut self, leave_blank_line: bool) {
        self.clear_selection();
        let buf = self.line_buffer.get_buffer();
        let len = buf.len();
        let nl = buf[..self.line_buffer.insertion_point()].rfind('\n');
        // The register keeps content from the line start only (no leading
        // terminator) so a later linewise paste gains no blank line. The
        // deletion eats the preceding terminator when not leaving a blank line —
        // the whole `\r\n` for CRLF (see `LineBuffer`'s line-ending contract).
        // Same register/delete split as `operate`.
        let register_start = nl.map_or(0, |offset| offset + 1);
        let delete_start = nl.map_or(0, |offset| {
            if leave_blank_line {
                offset + 1
            } else if buf[..offset].ends_with('\r') {
                offset - 1
            } else {
                offset
            }
        });

        if delete_start < len {
            let register_slice = &self.line_buffer.get_buffer()[register_start..];
            if !register_slice.is_empty() {
                self.cut_buffer.set(register_slice, Granularity::LineWise);
            }
            self.line_buffer.set_insertion_point(delete_start);
            self.line_buffer.clear_to_end();
        }
    }

    fn cut_to_line_end(&mut self) {
        self.clear_selection();
        let cut_slice = &self.line_buffer.get_buffer()
            [self.line_buffer.insertion_point()..self.line_buffer.find_current_line_end()];
        if !cut_slice.is_empty() {
            self.cut_buffer.set(cut_slice, Granularity::CharWise);
            self.line_buffer.clear_to_line_end();
        }
    }

    fn kill_line(&mut self) {
        self.clear_selection();
        if self.line_buffer.insertion_point() == self.line_buffer.find_current_line_end() {
            self.cut_char(1)
        } else {
            self.cut_to_line_end()
        }
    }

    fn cut_word_left(&mut self) {
        self.apply_operator(
            word_target(WordKind::Unicode, WordEdge::Start, Direction::Backward),
            OperatorVerb::Cut,
        );
    }

    fn cut_big_word_left(&mut self) {
        self.apply_operator(
            word_target(WordKind::LongWord, WordEdge::Start, Direction::Backward),
            OperatorVerb::Cut,
        );
    }

    fn cut_word_right(&mut self) {
        // emacs `M-d`: consume to the current word's trailing boundary (no skip).
        // Under a bar caret the operator span runs `origin..trailing`, matching
        // the old `insertion_point..word_right_index`.
        self.apply_operator(
            word_target(WordKind::Unicode, WordEdge::End, Direction::Forward),
            OperatorVerb::Cut,
        );
    }

    fn cut_big_word_right(&mut self) {
        self.apply_operator(
            word_target(WordKind::LongWord, WordEdge::End, Direction::Forward),
            OperatorVerb::Cut,
        );
    }

    fn cut_word_right_to_next(&mut self) {
        self.apply_operator(
            word_target(WordKind::Unicode, WordEdge::Start, Direction::Forward),
            OperatorVerb::Cut,
        );
    }

    fn cut_big_word_right_to_next(&mut self) {
        self.apply_operator(
            word_target(WordKind::LongWord, WordEdge::Start, Direction::Forward),
            OperatorVerb::Cut,
        );
    }

    fn cut_char(&mut self, count: usize) {
        if self.line_buffer.selection_anchor().is_some() {
            self.cut_selection_to_cut_buffer(Granularity::CharWise);
        } else {
            self.operate_to(
                MotionTarget::Grapheme(Direction::Forward),
                count,
                OperatorVerb::Cut,
                Granularity::CharWise,
            );
        }
    }

    /// Helix `p`/`P`: insert `count` copies of the cut buffer at the selection
    /// edge in `direction` and select them.
    ///
    /// Helix has no linewise register and reads it off the text instead:
    /// content that ends in a line ending is pasted as whole lines, above the
    /// selection's first line or below its last. On an unterminated last line
    /// "below" is the buffer end, with no newline put in between, as upstream
    /// does. A `LineWise` cut buffer, which only vi fills, gets the terminator
    /// it stands for and takes the same path.
    ///
    /// Without `select_pasted` the selection stays on the text it covered, the
    /// way upstream's `Range::map` carries one through an insertion: text put
    /// in at or before its start pushes it along, text at or after its end
    /// leaves it alone. Every edge this pastes at is one or the other.
    fn paste_at_selection_edge(&mut self, direction: Direction, count: usize, select_pasted: bool) {
        let (content, granularity) = self.cut_buffer.get();
        if content.is_empty() {
            return;
        }
        let mut content = line::normalize_line_endings(&content);
        if granularity == Granularity::LineWise && !content.ends_with('\n') {
            content.push('\n');
        }

        let buf = self.line_buffer.get_buffer();
        let cursor = self.line_buffer.cursor();
        let (start, end) = (cursor.start(), cursor.end().min(buf.len()));
        let at = match (direction, content.ends_with('\n')) {
            (Direction::Forward, false) => end,
            (Direction::Backward, false) => start,
            (Direction::Backward, true) => line::start_of_line(buf, start),
            (Direction::Forward, true) => {
                // The last byte covered, since `end` is exclusive and may
                // already be the next line's first byte.
                let last = if end > start {
                    prev_grapheme_boundary(buf, end)
                } else {
                    start
                };
                line::start_of_next_line(buf, last).unwrap_or(buf.len())
            }
        };

        let to_paste = copies(&content, count);
        self.line_buffer.set_cursor(Cursor::point(at));
        self.line_buffer.insert_str(&to_paste);
        let pasted = to_paste.len();
        self.line_buffer.set_cursor(if select_pasted {
            Cursor::new(at, at + pasted)
        } else if at <= start {
            Cursor::new(cursor.anchor() + pasted, cursor.head() + pasted)
        } else {
            cursor
        });
    }

    /// Helix `R`: swap the selection for `count` copies of the cut buffer and
    /// select them.
    ///
    /// Both guards run before the buffer is touched. Helix skips an empty
    /// range, and an empty cut buffer must not turn the command into a delete.
    fn replace_selection(&mut self, count: usize) {
        let Some((start, end)) = self.get_selection() else {
            return;
        };
        let (content, _) = self.cut_buffer.get();
        if content.is_empty() {
            return;
        }
        let replacement = copies(&line::normalize_line_endings(&content), count);
        self.line_buffer.replace_range(start..end, &replacement);
        self.line_buffer
            .set_cursor(Cursor::new(start, start + replacement.len()));
    }

    /// Run `command` for [`EditCommand::OnSystemClipboard`], whose docs carry
    /// the rules.
    ///
    /// A paste reads a scratch buffer that holds the clipboard text with its
    /// line endings normalised: another program may have put `\r\n` there,
    /// which the cut buffer never needs since it only holds text cut from the
    /// line. Any other command runs on an empty scratch buffer, and what it
    /// leaves there goes to both. A command that cuts nothing leaves the
    /// scratch buffer empty, thus both untouched.
    #[cfg(feature = "system_clipboard")]
    fn run_on_system_clipboard(&mut self, command: &EditCommand) -> EditCommandStatus {
        // A doubled wrapper has nothing to add to a single one.
        if let EditCommand::OnSystemClipboard(command) = command {
            return self.run_on_system_clipboard(command);
        }
        if command.reads_cut_buffer() {
            let (content, granularity) = self.system_clipboard.get();
            let content = line::normalize_line_endings(&content);
            // Text another program put there has no type. Vim reads one off
            // it: text that ends in a line ending is lines.
            let granularity = if content.ends_with('\n') {
                Granularity::LineWise
            } else {
                granularity
            };
            let mut scratch = get_local_clipboard();
            scratch.set(&content, granularity);
            let cut_buffer = std::mem::replace(&mut self.cut_buffer, scratch);
            let status = self.run_edit_command(command);
            self.cut_buffer = cut_buffer;
            return status;
        }

        let cut_buffer = std::mem::replace(&mut self.cut_buffer, get_local_clipboard());
        let status = self.run_edit_command(command);
        let (content, granularity) = self.cut_buffer.get();
        self.cut_buffer = cut_buffer;
        if !content.is_empty() {
            self.cut_buffer.set(&content, granularity);
            self.system_clipboard.set(&content, granularity);
        }
        status
    }

    /// Run `command` `count` times for [`EditCommand::Repeat`], whose docs
    /// carry the rules.
    ///
    /// Every run starts on an empty scratch buffer, so the piece it cut can
    /// be told from what an earlier run left. A run that fills the scratch
    /// buffer without shortening the line copied: its repeats would copy the
    /// same text again, thus the last one stands alone. A linewise piece gets
    /// the terminator it stands for, since the last line of the buffer is cut
    /// without one.
    fn repeat(&mut self, count: usize, command: &EditCommand) -> EditCommandStatus {
        let count = count.min(MAX_COUNT);
        if count > 0 && command.takes_count() {
            return self.run_counted(command, count);
        }

        let mut status = EditCommandStatus::Inapplicable;
        let mut run = |editor: &mut Self| {
            if editor.run_edit_command(command) == EditCommandStatus::Applied {
                status = EditCommandStatus::Applied;
            }
        };
        if command.reads_cut_buffer() {
            (0..count).for_each(|_| run(self));
            return status;
        }

        let cut_buffer = std::mem::replace(&mut self.cut_buffer, get_local_clipboard());
        let mut gathered = (String::new(), Granularity::CharWise);
        for _ in 0..count {
            self.cut_buffer.set("", Granularity::CharWise);
            let len = self.line_buffer.len();
            run(self);
            let (mut piece, granularity) = self.cut_buffer.get();
            if piece.is_empty() {
                continue;
            }
            if self.line_buffer.len() == len {
                gathered.0.clear();
            } else if granularity == Granularity::LineWise && !piece.ends_with('\n') {
                piece.push('\n');
            }
            if command.cuts_backward() {
                gathered.0.insert_str(0, &piece);
            } else {
                gathered.0.push_str(&piece);
            }
            gathered.1 = granularity;
        }
        self.cut_buffer = cut_buffer;
        if !gathered.0.is_empty() {
            self.cut_buffer.set(&gathered.0, gathered.1);
        }
        status
    }

    fn move_right_until_char(
        &mut self,
        c: char,
        before_char: bool,
        current_line: bool,
        select: bool,
    ) {
        // Route through `move_head_to` so a selecting search opens the selection
        // via `put_cursor`; the old `update_selection_anchor` + raw `set_head`
        // path dropped the anchor when starting a selection from a point.
        let Some(found) = self.line_buffer.find_char_right(c, current_line) else {
            // Miss: no movement; only settle the selection per `select`.
            if !select {
                self.clear_selection();
            }
            return;
        };
        let target = if before_char {
            self.line_buffer.grapheme_left_index_from_pos(found)
        } else {
            found
        };
        self.move_head_to(target, select);
    }

    fn move_left_until_char(
        &mut self,
        c: char,
        before_char: bool,
        current_line: bool,
        select: bool,
    ) {
        // See `move_right_until_char`.
        let Some(found) = self.line_buffer.find_char_left(c, current_line) else {
            if !select {
                self.clear_selection();
            }
            return;
        };
        let target = if before_char {
            found + c.len_utf8()
        } else {
            found
        };
        self.move_head_to(target, select);
    }

    fn cut_right_until_char(&mut self, c: char, before_char: bool, current_line: bool) {
        if let Some(index) = self.line_buffer.find_char_right(c, current_line) {
            // Saving the section of the string that will be deleted to be
            // stored into the buffer
            let extra = if before_char { 0 } else { c.len_utf8() };
            let cut_slice =
                &self.line_buffer.get_buffer()[self.line_buffer.insertion_point()..index + extra];

            if !cut_slice.is_empty() {
                self.cut_buffer.set(cut_slice, Granularity::CharWise);

                if before_char {
                    self.line_buffer.delete_right_before_char(c, current_line);
                } else {
                    self.line_buffer.delete_right_until_char(c, current_line);
                }
            }
        }
    }

    fn cut_left_until_char(&mut self, c: char, before_char: bool, current_line: bool) {
        if let Some(index) = self.line_buffer.find_char_left(c, current_line) {
            // Saving the section of the string that will be deleted to be
            // stored into the buffer
            let extra = if before_char { c.len_utf8() } else { 0 };
            let cut_slice =
                &self.line_buffer.get_buffer()[index + extra..self.line_buffer.insertion_point()];

            if !cut_slice.is_empty() {
                self.cut_buffer.set(cut_slice, Granularity::CharWise);

                if before_char {
                    self.line_buffer.delete_left_before_char(c, current_line);
                } else {
                    self.line_buffer.delete_left_until_char(c, current_line);
                }
            }
        }
    }

    fn replace_char(&mut self, character: char) {
        // Visual `r`: replace every grapheme in the selection with `character`,
        // preserving line terminators — vim's `r` over a selection.
        if let Some((start, end)) = self.get_selection() {
            use unicode_segmentation::UnicodeSegmentation;
            let replacement: String = self.line_buffer.get_buffer()[start..end]
                .graphemes(true)
                .map(|g| {
                    if g == "\n" || g == "\r\n" || g == "\r" {
                        g.to_string()
                    } else {
                        character.to_string()
                    }
                })
                .collect();
            self.line_buffer.replace_range(start..end, &replacement);
            self.line_buffer.set_cursor(Cursor::point(start));
            return;
        }
        // Anchor the in-place replace on the caret: under a Block/visual cursor
        // head is one grapheme past the caret, so deleting+inserting without
        // collapsing first would clear two graphemes and corrupt the buffer.
        self.line_buffer.collapse_to_caret();
        let insertion_point = self.line_buffer.insertion_point();
        self.line_buffer.delete_right_grapheme();

        self.line_buffer.insert_char(character);
        self.line_buffer.set_insertion_point(insertion_point);
    }

    fn replace_chars(&mut self, n_chars: usize, string: &str) {
        // See `replace_char`: collapse the selection so the deletes start at the
        // caret rather than overshooting from the head.
        self.line_buffer.collapse_to_caret();
        // No text holds more graphemes than bytes, and a host may ask for any number.
        for _ in 0..n_chars.min(self.line_buffer.len()) {
            self.line_buffer.delete_right_grapheme();
        }

        self.line_buffer.insert_str(string);
    }

    fn move_left(&mut self, select: bool) {
        let head = self.resolve_head(MotionTarget::Grapheme(Direction::Backward));
        self.move_head_to(head, select);
    }

    fn move_right(&mut self, select: bool) {
        let head = self.resolve_head(MotionTarget::Grapheme(Direction::Forward));
        self.move_head_to(head, select);
    }

    fn select_all(&mut self) {
        let end = self.line_buffer.len();
        self.line_buffer.set_cursor(Cursor::new(0, end));
    }

    /// Helix `x`: snap out to whole lines, or take one more when already there.
    ///
    /// The "already there" test is what no composition of existing commands can
    /// express: [`Select`](EditCommand::Select) re-anchors at the origin and
    /// [`Extend`](EditCommand::Extend) keeps its anchor, so neither can move
    /// both edges to line boundaries *and* notice they were there already.
    fn select_line(&mut self) {
        let buf = self.line_buffer.get_buffer();
        let cursor = self.line_buffer.cursor();
        let (start, end) = (cursor.start(), cursor.end());
        let first = line::start_of_line(buf, start);
        // The last byte covered, which for a point is the position itself. Taken
        // off `end` since that is the exclusive edge and may already be the next
        // line's first byte.
        let last = if end > start {
            prev_grapheme_boundary(buf, end)
        } else {
            start
        };
        // `None` at an unterminated last line, where the buffer end is the edge.
        let after = line::start_of_next_line(buf, last).unwrap_or(buf.len());
        let head = if start == first && end == after {
            line::start_of_next_line(buf, after).unwrap_or(buf.len())
        } else {
            after
        };
        self.place(Cursor::new(first, head));
    }

    #[cfg(feature = "system_clipboard")]
    fn cut_selection_to_system(&mut self) {
        if let Some((start, end)) = self.get_selection() {
            let cut_slice = &self.line_buffer.get_buffer()[start..end];
            self.system_clipboard.set(cut_slice, Granularity::CharWise);
            self.cut_range(start..end);
            self.clear_selection();
        }
    }

    fn cut_selection_to_cut_buffer(&mut self, granularity: Granularity) {
        if let Some((start, end)) = self.get_selection() {
            // The end is exclusive, so past a selected line break it is on the
            // next line already. The last selected character says which line
            // is the last one to take.
            let end = match granularity {
                Granularity::CharWise => end,
                Granularity::LineWise => prev_grapheme_boundary(self.get_buffer(), end),
            };
            let sel = Cursor::new(start, end);
            self.operate(sel, OperatorVerb::Cut, granularity);
            self.clear_selection();
        }
    }

    /// Helix `Alt-d`: drop the selection without touching the cut buffer.
    ///
    /// `OperatorVerb::Erase` is the register-free deletion the motion-shaped
    /// `Erase` already uses; only the span differs.
    fn erase_selection(&mut self) {
        if let Some((start, end)) = self.get_selection() {
            let sel = Cursor::new(start, end);
            self.operate(sel, OperatorVerb::Erase, Granularity::CharWise);
            self.clear_selection();
        }
    }

    #[cfg(feature = "system_clipboard")]
    fn copy_selection_to_system(&mut self) -> EditCommandStatus {
        let Some((start, end)) = self.get_selection() else {
            return EditCommandStatus::Inapplicable;
        };

        let cut_slice = &self.line_buffer.get_buffer()[start..end];
        self.system_clipboard.set(cut_slice, Granularity::CharWise);
        EditCommandStatus::Applied
    }

    fn copy_selection_to_cut_buffer(&mut self) -> EditCommandStatus {
        let Some((start, end)) = self.get_selection() else {
            return EditCommandStatus::Inapplicable;
        };

        let cut_slice = &self.line_buffer.get_buffer()[start..end];
        self.cut_buffer.set(cut_slice, Granularity::CharWise);
        EditCommandStatus::Applied
    }

    fn lowercase_selection(&mut self) {
        if let Some((start, end)) = self.get_selection() {
            let lowercase_slice = self.line_buffer.get_buffer()[start..end].to_ascii_lowercase();
            self.line_buffer.replace_range(start..end, &lowercase_slice);
        }
    }

    fn uppercase_selection(&mut self) {
        if let Some((start, end)) = self.get_selection() {
            let uppercase_slice = self.line_buffer.get_buffer()[start..end].to_ascii_uppercase();
            self.line_buffer.replace_range(start..end, &uppercase_slice);
        }
    }

    fn switchcase_selection(&mut self) {
        if let Some((start, end)) = self.get_selection() {
            let switchcase_slice = self.line_buffer.get_buffer()[start..end]
                .chars()
                .map(|ch| {
                    if ch.is_ascii_lowercase() {
                        ch.to_ascii_uppercase()
                    } else {
                        ch.to_ascii_lowercase()
                    }
                })
                .collect::<String>();
            self.line_buffer
                .replace_range(start..end, &switchcase_slice);
        }
    }

    /// If a selection is active returns the selected range, otherwise None.
    /// The range is guaranteed to be ascending.
    pub fn get_selection(&self) -> Option<(usize, usize)> {
        self.line_buffer.get_selection()
    }

    /// The one-grapheme cell the caret rests on inside the active selection,
    /// or `None` when there is no selection, the cell falls outside the
    /// selected range, or the caret geometry is a bar (emacs / vi insert rest
    /// *between* graphemes, so no cell belongs to the cursor).
    ///
    /// This is the cell a distinct cursor style may claim: helix renders its
    /// primary cursor with an own style *inside* the selection, and a flat
    /// selection style (e.g. reverse video) painted over the whole range can
    /// otherwise swallow the terminal cursor entirely.
    pub(crate) fn selection_head_cell(&self) -> Option<(usize, usize)> {
        let (from, to) = self.get_selection()?;
        if self.caret_geometry() != CaretGeometry::Block {
            return None;
        }
        let cell_start = self.insertion_point();
        let cell_end = next_grapheme_boundary(self.get_buffer(), cell_start);
        (cell_start < to && cell_end > from).then_some((cell_start, cell_end))
    }

    fn backspace(&mut self) {
        if self.line_buffer.selection_anchor().is_some() {
            self.line_buffer.delete_selection();
        } else {
            self.line_buffer.delete_left_grapheme();
        }
    }

    /// Cut the grapheme left of the caret into the cut buffer (vi `X`).
    ///
    /// Intended for vi normal mode only, where there is no selection, since
    /// visual `X` is dispatched as a linewise `CutSelection`. Bound directly
    /// elsewhere, a selection could exist, so clear it first: `X` always means
    /// "delete the grapheme before the caret," and clearing avoids leaving a
    /// stale anchor pointing into the mutated buffer. The cut is clamped to
    /// the current line so `X` never crosses a terminator (unconditional,
    /// unlike the `cross_line_cursor`-gated clamp in `resolve_head`).
    fn cut_char_left(&mut self, count: usize) {
        self.clear_selection();
        if self.line_buffer.insertion_point() > self.line_buffer.current_line_range().start {
            self.operate_to(
                MotionTarget::Grapheme(Direction::Backward),
                count,
                OperatorVerb::Cut,
                Granularity::CharWise,
            );
        }
    }

    fn delete(&mut self) {
        if self.line_buffer.selection_anchor().is_some() {
            self.line_buffer.delete_selection();
        } else {
            self.line_buffer.delete_right_grapheme();
        }
    }

    fn move_word_left(&mut self, select: bool) {
        self.apply_move(
            word_target(WordKind::Unicode, WordEdge::Start, Direction::Backward),
            select,
        );
    }

    fn move_big_word_left(&mut self, select: bool) {
        self.apply_move(
            word_target(WordKind::LongWord, WordEdge::Start, Direction::Backward),
            select,
        );
    }

    fn move_word_right(&mut self, select: bool) {
        // emacs M-f: end of current word, no skip.
        self.apply_move(
            word_target(WordKind::Unicode, WordEdge::End, Direction::Forward),
            select,
        );
    }

    fn move_word_right_start(&mut self, select: bool) {
        self.apply_move(
            word_target(WordKind::Unicode, WordEdge::Start, Direction::Forward),
            select,
        );
    }

    fn move_big_word_right_start(&mut self, select: bool) {
        self.apply_move(
            word_target(WordKind::LongWord, WordEdge::Start, Direction::Forward),
            select,
        );
    }

    fn move_big_word_right_end(&mut self, select: bool) {
        self.apply_move(
            word_target(WordKind::LongWord, WordEdge::End, Direction::Forward),
            select,
        );
    }

    fn insert_pair(&mut self, open: char, close: char) {
        if let Some((start, end)) = self.get_selection() {
            let selected = self.line_buffer.get_buffer()[start..end].to_string();
            let replacement = format!("{open}{selected}{close}");
            self.line_buffer.replace_range(start..end, &replacement);
            self.line_buffer.set_cursor(Cursor::point(
                start + open.len_utf8() + selected.len() + close.len_utf8(),
            ));
        } else {
            self.line_buffer.insert_char(open);
            let inner = self.line_buffer.insertion_point();
            self.line_buffer.insert_char(close);
            self.line_buffer.set_cursor(Cursor::point(inner));
        }
    }

    /// Replace the text from the caret to the end of its line with
    /// `before_caret` followed by `after_caret`, leaving the caret between
    /// them, as one undo step.
    pub(crate) fn replace_to_line_end(&mut self, before_caret: &str, after_caret: &str) {
        let start = self.insertion_point();
        let end = self.line_buffer.find_current_line_end();
        self.line_buffer
            .replace_range(start..end, &format!("{before_caret}{after_caret}"));
        self.line_buffer
            .set_cursor(Cursor::point(start + before_caret.len()));
        self.commit_cursor();
        self.update_undo_state(UndoBehavior::CreateUndoPoint);
    }

    pub(crate) fn is_auto_pair_closer_at_cursor(&self, close: char) -> bool {
        self.line_buffer.selection_anchor().is_none()
            && self.line_buffer.grapheme_right().starts_with(close)
    }

    pub(crate) fn is_empty_auto_pair_at_cursor(&self, open: char, close: char) -> bool {
        self.line_buffer.selection_anchor().is_none()
            && self.line_buffer.grapheme_left().starts_with(open)
            && self.line_buffer.grapheme_right().starts_with(close)
    }

    fn backspace_pair(&mut self, open: char, close: char) {
        if !self.is_empty_auto_pair_at_cursor(open, close) {
            return;
        }

        self.line_buffer.delete_right_grapheme();
        self.line_buffer.delete_left_grapheme();
    }

    fn insert_char(&mut self, c: char) {
        self.line_buffer.delete_selection();
        self.line_buffer.insert_char(c);
    }

    fn insert_str(&mut self, str: &str) {
        self.line_buffer.delete_selection();
        self.line_buffer.insert_str(str);
    }

    fn insert_newline(&mut self) {
        self.line_buffer.delete_selection();
        self.line_buffer.insert_newline();
    }

    /// Collapse first: `set_insertion_point` is `set_head`, so on an anchored
    /// cursor (every helix one) the stale anchor dragged the caret back onto
    /// the old line.
    fn insert_newline_above(&mut self) {
        self.clear_selection();
        let index = self.line_buffer.find_char_left('\n', false).unwrap_or(0);
        self.line_buffer.set_insertion_point(index);
        self.line_buffer.insert_newline();
    }

    fn insert_newline_below(&mut self) {
        self.clear_selection();
        let index = self
            .line_buffer
            .find_char_right('\n', false)
            .unwrap_or(self.line_buffer.len());
        self.line_buffer.set_insertion_point(index);
        self.line_buffer.insert_newline();
    }

    /// Paste the system clipboard at the caret, replacing a selection.
    ///
    /// Always as characters: this is the paste of the insert modes, where
    /// text lands where the caret is. A line yanked with vi's `"+yy` leaves
    /// the clipboard marked linewise, which is for `"+p` to read. Line
    /// endings are normalised as on every paste from the clipboard, since
    /// another program may have put `\r\n` there.
    ///
    /// An empty clipboard pastes nothing and keeps the selection, see
    /// [`insert_clipboard_content_before`].
    #[cfg(feature = "system_clipboard")]
    fn paste_from_system(&mut self) {
        let (content, _) = self.system_clipboard.get();
        if content.is_empty() {
            return;
        }
        self.line_buffer.delete_selection();
        self.line_buffer
            .insert_str(&line::normalize_line_endings(&content));
    }

    fn paste_cut_buffer_before(&mut self) {
        insert_clipboard_content_before(&mut self.line_buffer, self.cut_buffer.deref_mut());
    }

    fn paste_cut_buffer_after(&mut self) {
        insert_clipboard_content_after(&mut self.line_buffer, self.cut_buffer.deref_mut());
    }

    fn cut_range(&mut self, range: Range<usize>) {
        self.cut_range_with(range, Granularity::CharWise);
    }

    fn cut_range_with(&mut self, range: Range<usize>, granularity: Granularity) {
        if range.start <= range.end {
            self.copy_range_with(range.clone(), granularity);
            self.line_buffer.clear_range_safe(range.clone());
            self.line_buffer.set_insertion_point(range.start);
        }
    }

    fn copy_range(&mut self, range: Range<usize>) {
        self.copy_range_with(range, Granularity::CharWise);
    }

    fn copy_range_with(&mut self, range: Range<usize>, granularity: Granularity) {
        if range.start < range.end {
            let slice = &self.line_buffer.get_buffer()[range];
            self.cut_buffer.set(slice, granularity);
        }
    }

    /// Return the range of the word under the cursor.
    /// A word consists of a sequence of letters, digits and underscores,
    /// separated with white space.
    /// A block of whitespace under the cursor is also treated as a word.
    ///
    /// `text_object_scope` Inner includes only the word itself
    /// while Around also includes trailing whitespace,
    /// or preceding whitespace if there is no trailing whitespace.
    fn word_text_object_range(&self, text_object_scope: TextObjectScope) -> Range<usize> {
        self.line_buffer
            .current_whitespace_range()
            .unwrap_or_else(|| {
                let word_range = self.line_buffer.current_word_range();
                match text_object_scope {
                    TextObjectScope::Inner => word_range,
                    TextObjectScope::Around => {
                        self.line_buffer.expand_range_with_whitespace(word_range)
                    }
                }
            })
    }

    /// Return the range of the WORD under the cursor.
    /// A WORD consists of a sequence of non-blank characters, separated with white space.
    /// A block of whitespace under the cursor is also treated as a word.
    ///
    /// `text_object_scope` Inner includes only the word itself
    /// while Around also includes trailing whitespace,
    /// or preceding whitespace if there is no trailing whitespace.
    fn big_word_text_object_range(&self, text_object_scope: TextObjectScope) -> Range<usize> {
        self.line_buffer
            .current_whitespace_range()
            .unwrap_or_else(|| {
                let big_word_range = self.line_buffer.current_big_word_range();
                match text_object_scope {
                    TextObjectScope::Inner => big_word_range,
                    TextObjectScope::Around => self
                        .line_buffer
                        .expand_range_with_whitespace(big_word_range),
                }
            })
    }

    /// Returns `Some(Range<usize>)` for range inside the character pair in `pair_group`
    /// at or surrounding the cursor, the next pair if no pairs in `pair_group`
    /// surround the cursor, or `None` if there are no pairs from `pair_group` found.
    ///
    /// `text_object_scope` [`TextObjectScope::Inner`] includes only the range inside the pair
    /// whereas [`TextObjectScope::Around`] also includes the surrounding pair characters
    ///
    /// If multiple pair types exist, returns the innermost pair that surrounds
    /// the cursor. Handles empty pair as zero-length ranges inside pair.
    /// For asymmetric pairs like `(` `)` the search is multi-line, however,
    /// for symmetric pairs like `"` `"` the search is restricted to the current line.
    fn matching_pair_group_text_object_range(
        &self,
        text_object_scope: TextObjectScope,
        matching_pair_group: &[(char, char)],
        check_next: bool,
    ) -> Option<Range<usize>> {
        let scoped = |pair_range: Range<usize>| match text_object_scope {
            TextObjectScope::Inner => Some(pair_range),
            TextObjectScope::Around => self.expand_range_to_include_pair(pair_range),
        };
        if let Some(selection) = self.selection_wider_than_the_caret() {
            return self.pair_around_selection(selection, matching_pair_group, scoped);
        }
        self.line_buffer
            .range_inside_current_pair_in_group(matching_pair_group)
            .or_else(|| {
                if check_next {
                    self.line_buffer
                        .range_inside_next_pair_in_group(matching_pair_group)
                } else {
                    None
                }
            })
            .and_then(scoped)
    }

    /// The selection, when it covers more than the grapheme under a block
    /// caret.
    fn selection_wider_than_the_caret(&self) -> Option<Range<usize>> {
        let cursor = self.line_buffer.cursor();
        let caret = self.line_buffer.insertion_point();
        let caret_block = caret..self.line_buffer.grapheme_right_index_from_pos(caret);
        (!cursor.is_empty() && cursor.to_range() != caret_block).then(|| cursor.to_range())
    }

    /// The innermost pair, as `scoped` makes it, that holds more than
    /// `selection`. A pair the selection already covers is stepped out of,
    /// so that selecting a pair again grows the selection to the next one
    /// around it, as helix and vim visual mode do.
    fn pair_around_selection(
        &self,
        selection: Range<usize>,
        matching_pair_group: &[(char, char)],
        scoped: impl Fn(Range<usize>) -> Option<Range<usize>>,
    ) -> Option<Range<usize>> {
        let mut from = self.line_buffer.insertion_point();
        while let Some(inside) = self
            .line_buffer
            .range_inside_pair_in_group_at(from, matching_pair_group)
        {
            let range = scoped(inside.clone())?;
            if range.start <= selection.start && selection.end <= range.end && range != selection {
                return Some(range);
            }
            // Past this pair's closing delimiter, inside the one around it.
            let past = self.line_buffer.grapheme_right_index_from_pos(inside.end);
            if past <= from {
                return None;
            }
            from = past;
        }
        None
    }

    /// Returns `Some(Range<usize>)` for range inside brackets (`()`, `[]`, `{}`)
    /// at or surrounding the cursor, the next pair of brackets if no brackets
    /// surround the cursor, or `None` if there are no brackets found.
    ///
    /// `text_object_scope` [`TextObjectScope::Inner`] includes only the range inside the pair
    /// whereas [`TextObjectScope::Around`] also includes the surrounding pair characters
    ///
    /// If multiple bracket types exist, returns the innermost pair that surrounds
    /// the cursor. Handles empty brackets as zero-length ranges inside brackets.
    /// Includes brackets that span multiple lines.
    fn bracket_text_object_range(
        &self,
        text_object_scope: TextObjectScope,
        brackets_type: TextObjectBracket,
        check_next: bool,
    ) -> Option<Range<usize>> {
        let pairs = match brackets_type {
            TextObjectBracket::Parenthesis => &BRACKET_PAIRS[0..1],
            TextObjectBracket::SquareBracket => &BRACKET_PAIRS[1..2],
            TextObjectBracket::CurlyBracket => &BRACKET_PAIRS[2..3],
            TextObjectBracket::AngleBracket => &BRACKET_PAIRS[3..4],
            TextObjectBracket::All => BRACKET_PAIRS,
        };
        self.matching_pair_group_text_object_range(text_object_scope, pairs, check_next)
    }

    /// Returns `Some(Range<usize>)` for the range inside quotes (`""`, `''` or `\`\`\`)
    /// at the cursor, the next pair of quotes if the cursor is not within quotes,
    /// or `None` if there are no quotes found.
    ///
    /// Quotes are restricted to the current line.
    ///
    /// `text_object_scope` [`TextObjectScope::Inner`] includes only the range inside the pair
    /// whereas [`TextObjectScope::Around`] also includes the surrounding pair characters
    ///
    /// If multiple quote types exist, returns the innermost pair that surrounds
    /// the cursor. Handles empty quotes as zero-length ranges inside quote.
    fn quote_text_object_range(
        &self,
        text_object_scope: TextObjectScope,
        quote_type: TextObjectQuote,
        check_next: bool,
    ) -> Option<Range<usize>> {
        let pairs = match quote_type {
            TextObjectQuote::SingleQuote => &QUOTE_PAIRS[0..1],
            TextObjectQuote::DoubleQuote => &QUOTE_PAIRS[1..2],
            TextObjectQuote::Tick => &QUOTE_PAIRS[2..3],
            TextObjectQuote::All => QUOTE_PAIRS,
        };
        self.matching_pair_group_text_object_range(text_object_scope, pairs, check_next)
    }

    /// The lines of the paragraph under the cursor, from the start of the first
    /// one to a position on the last one, or `None` if there are fewer than `count`.
    ///
    /// A run of blank lines counts as an object of its own, as in vim. Around
    /// takes a paragraph with the blank lines after it, or the ones before it if
    /// there are none after it. From a blank line it takes the blank lines and
    /// the paragraph after them. `count` takes that many objects in a row.
    fn paragraph_lines(&self, scope: TextObjectScope, count: usize) -> Option<Range<usize>> {
        let buf = self.get_buffer();
        let is_blank = |pos| line::first_non_blank(buf, pos).is_none();
        let run_start = |pos| {
            let mut start = line::start_of_line(buf, pos);
            let blank = is_blank(start);
            while start > 0 && is_blank(start - 1) == blank {
                start = line::start_of_line(buf, start - 1);
            }
            start
        };

        let mut start = run_start(self.insertion_point());
        let on_blank = is_blank(start);
        let runs = match scope {
            TextObjectScope::Inner => count,
            TextObjectScope::Around => count.saturating_mul(2),
        };

        let mut taken = 0;
        let mut last = start;
        let mut next = Some(start);
        while let Some(run) = next.filter(|_| taken < runs) {
            let blank = is_blank(run);
            while let Some(pos) = next.filter(|pos| is_blank(*pos) == blank) {
                last = pos;
                next = line::start_of_next_line(buf, pos);
            }
            taken += 1;
        }

        if taken < runs {
            // Around a paragraph at the end of the buffer only the blank lines
            // after it are missing.
            if scope == TextObjectScope::Inner || on_blank || taken + 1 < runs {
                return None;
            }
            if start > 0 {
                start = run_start(start - 1);
            }
        }
        Some(start..last)
    }

    /// Get the bounds for a text object operation
    fn text_object_range(&self, text_object: TextObject) -> Option<Range<usize>> {
        match text_object.object_type {
            TextObjectType::Word => Some(self.word_text_object_range(text_object.scope)),
            TextObjectType::BigWord => Some(self.big_word_text_object_range(text_object.scope)),
            TextObjectType::Paragraph => {
                let lines = self.paragraph_lines(text_object.scope, 1)?;
                let buf = self.get_buffer();
                Some(lines.start..line::start_of_next_line(buf, lines.end).unwrap_or(buf.len()))
            }
            TextObjectType::Brackets(brackets_type) => self.bracket_text_object_range(
                text_object.scope,
                brackets_type,
                text_object.check_next,
            ),
            TextObjectType::Quotes(quote_type) => {
                self.quote_text_object_range(text_object.scope, quote_type, text_object.check_next)
            }
            TextObjectType::Pair { left, right } => self.matching_pair_group_text_object_range(
                text_object.scope,
                &[(left, right)],
                text_object.check_next,
            ),
            TextObjectType::AnyPair => self.matching_pair_group_text_object_range(
                text_object.scope,
                ANY_PAIRS,
                text_object.check_next,
            ),
        }
    }

    /// The range inside the pair around the cursor and the byte lengths of its
    /// two delimiters, or `None` for a word or paragraph. The lengths come from
    /// the buffer, since `AnyPair` and the `All` groups only know which pair they
    /// matched once it is found.
    fn surrounding_pair(
        &self,
        text_object: TextObjectType,
    ) -> Option<(Range<usize>, usize, usize)> {
        if !text_object.is_pair() {
            return None;
        }
        let inner = self.text_object_range(TextObject {
            scope: TextObjectScope::Inner,
            object_type: text_object,
            check_next: false,
        })?;
        let outer = self.expand_range_to_include_pair(inner.clone())?;
        let (left_len, right_len) = (inner.start - outer.start, outer.end - inner.end);
        Some((inner, left_len, right_len))
    }

    /// Run `verb` on a text object: on whole lines for a paragraph, which is
    /// also the only one to use `count`, and on the exact range for the others.
    fn operate_on_text_object(
        &mut self,
        text_object: TextObject,
        verb: OperatorVerb,
        count: usize,
    ) {
        let (range, granularity) = match text_object.object_type {
            TextObjectType::Paragraph => (
                self.paragraph_lines(text_object.scope, count),
                Granularity::LineWise,
            ),
            _ => (self.text_object_range(text_object), Granularity::CharWise),
        };
        if let Some(range) = range {
            self.operate(Cursor::new(range.start, range.end), verb, granularity);
        }
    }

    fn add_text_object(&mut self, text_object: TextObjectType) {
        let Some(pair) = text_object.to_chars() else {
            return;
        };
        let cursor = self.line_buffer.cursor();
        let cursor_forward = cursor.with_direction(super::cursor::Direction::Forward);
        self.line_buffer.set_cursor(cursor_forward);
        self.line_buffer.insert_char(pair.1);
        self.line_buffer.set_cursor(cursor_forward.flip());
        self.line_buffer.insert_char(pair.0);
        self.place(Cursor::new(
            cursor.anchor() + pair.0.len_utf8(),
            cursor.head() + pair.0.len_utf8(),
        ));
    }

    fn remove_text_object(&mut self, text_object: TextObjectType) {
        let cursor = self.line_buffer.cursor();
        // Searched from the caret, as selecting the pair is: the head of a
        // block caret is past the grapheme it covers.
        self.line_buffer
            .set_cursor(Cursor::point(self.line_buffer.insertion_point()));
        let Some((range, left_len, right_len)) = self.surrounding_pair(text_object) else {
            self.line_buffer.set_cursor(cursor);
            return;
        };
        self.remove_pair_at(cursor, range, left_len, right_len);
    }

    /// Deletes the delimiters around `range`, the inside of a pair, and keeps
    /// `cursor` on the same text.
    fn remove_pair_at(
        &mut self,
        cursor: Cursor,
        range: Range<usize>,
        left_len: usize,
        right_len: usize,
    ) {
        let range = range.start - left_len..range.end;
        self.line_buffer
            .clear_range(range.end..range.end + right_len);
        self.line_buffer
            .clear_range(range.start..range.start + left_len);
        let is_range_empty = (range.end - range.start) == left_len;
        let mut anchor = cursor.anchor();
        if cursor.anchor() > range.start || cursor.anchor() == range.start && is_range_empty {
            anchor = anchor.saturating_sub(left_len);
        }
        if cursor.anchor() > range.end {
            anchor = anchor.saturating_sub(right_len);
        }
        let mut head = cursor.head();
        if cursor.head() > range.start || is_range_empty {
            head = head.saturating_sub(left_len);
        }
        if cursor.head() > range.end || cursor.head() == range.end && is_range_empty {
            head = head.saturating_sub(right_len);
        }
        let new_cursor = Cursor::new(anchor, head);
        self.place(new_cursor);
    }
    fn replace_text_object(&mut self, old: TextObjectType, new: TextObjectType) {
        let Some((new_left_len, new_right_len)) =
            new.to_chars().map(|(l, r)| (l.len_utf8(), r.len_utf8()))
        else {
            return;
        };
        let cursor = self.line_buffer.cursor();
        self.line_buffer
            .set_cursor(Cursor::point(self.line_buffer.insertion_point()));
        let Some((range, old_left_len, old_right_len)) = self.surrounding_pair(old) else {
            self.line_buffer.set_cursor(cursor);
            return;
        };
        self.remove_pair_at(
            Cursor::point(cursor.head()),
            range.clone(),
            old_left_len,
            old_right_len,
        );
        self.line_buffer.set_cursor(Cursor::new(
            range.start - old_left_len,
            range.end - old_left_len,
        ));
        self.add_text_object(new);

        let (left_diff, right_diff) = (
            old_left_len as isize - new_left_len as isize,
            old_right_len as isize - new_right_len as isize,
        );
        if left_diff == 0 && right_diff == 0 {
            self.place(cursor);
            return;
        }
        let mut anchor = cursor.anchor();
        if cursor.anchor() >= range.start {
            anchor = anchor.saturating_sub_signed(left_diff);
        }
        if cursor.anchor() > range.end {
            anchor = anchor.saturating_sub_signed(right_diff);
        }
        let mut head = cursor.head();
        if cursor.head() >= range.start {
            head = head.saturating_sub_signed(left_diff);
        }
        if cursor.head() > range.end {
            head = head.saturating_sub_signed(right_diff);
        }
        let new_cursor = Cursor::new(anchor, head);
        self.place(new_cursor);
    }

    fn select_text_object(&mut self, text_object: TextObject) {
        if let Some(range) = self.text_object_range(text_object) {
            self.place(Cursor::new(range.start, range.end));
        }
    }

    pub(crate) fn copy_from_start(&mut self) {
        let insertion_offset = self.line_buffer.insertion_point();
        if insertion_offset > 0 {
            self.cut_buffer.set(
                &self.line_buffer.get_buffer()[..insertion_offset],
                Granularity::CharWise,
            );
        }
    }

    pub(crate) fn copy_from_start_linewise(&mut self) {
        let insertion_point = self.line_buffer.insertion_point();
        let end_offset = self.line_buffer.get_buffer()[insertion_point..]
            .find('\n')
            .map_or(self.line_buffer.len(), |offset| insertion_point + offset);
        if end_offset > 0 {
            self.cut_buffer.set(
                &self.line_buffer.get_buffer()[..end_offset],
                Granularity::LineWise,
            );
        }
        self.line_buffer.move_to_start();
    }

    pub(crate) fn copy_from_line_start(&mut self) {
        let previous_offset = self.line_buffer.insertion_point();
        let start_offset = {
            let temp_pos = self.line_buffer.insertion_point();
            self.line_buffer.move_to_line_start();
            let start = self.line_buffer.insertion_point();
            self.line_buffer.set_insertion_point(temp_pos);
            start
        };
        let copy_range = start_offset..previous_offset;
        self.copy_range(copy_range);
    }

    pub(crate) fn copy_from_line_non_blank_start(&mut self) {
        let cursor_pos = self.line_buffer.insertion_point();
        self.line_buffer.move_to_line_non_blank_start();
        let other_pos = self.line_buffer.insertion_point();
        self.line_buffer.set_insertion_point(cursor_pos);
        let copy_range = min(cursor_pos, other_pos)..max(cursor_pos, other_pos);
        self.copy_range(copy_range);
    }

    pub(crate) fn copy_from_end(&mut self) {
        let copy_range = self.line_buffer.insertion_point()..self.line_buffer.len();
        self.copy_range(copy_range);
    }

    pub(crate) fn copy_from_end_linewise(&mut self) {
        self.line_buffer.move_to_line_start();
        let copy_range = self.line_buffer.insertion_point()..self.line_buffer.len();
        if copy_range.start < copy_range.end {
            let slice = &self.line_buffer.get_buffer()[copy_range];
            self.cut_buffer.set(slice, Granularity::LineWise);
        }
    }

    pub(crate) fn copy_to_line_end(&mut self) {
        let copy_range =
            self.line_buffer.insertion_point()..self.line_buffer.find_current_line_end();
        self.copy_range(copy_range);
    }

    pub(crate) fn copy_word_left(&mut self) {
        self.apply_operator(
            word_target(WordKind::Unicode, WordEdge::Start, Direction::Backward),
            OperatorVerb::Copy,
        );
    }

    pub(crate) fn copy_big_word_left(&mut self) {
        self.apply_operator(
            word_target(WordKind::LongWord, WordEdge::Start, Direction::Backward),
            OperatorVerb::Copy,
        );
    }

    pub(crate) fn copy_word_right(&mut self) {
        // emacs forward-word end (no skip) — mirrors `cut_word_right`.
        self.apply_operator(
            word_target(WordKind::Unicode, WordEdge::End, Direction::Forward),
            OperatorVerb::Copy,
        );
    }

    pub(crate) fn copy_big_word_right(&mut self) {
        self.apply_operator(
            word_target(WordKind::LongWord, WordEdge::End, Direction::Forward),
            OperatorVerb::Copy,
        );
    }

    pub(crate) fn copy_word_right_to_next(&mut self) {
        self.apply_operator(
            word_target(WordKind::Unicode, WordEdge::Start, Direction::Forward),
            OperatorVerb::Copy,
        );
    }

    pub(crate) fn copy_big_word_right_to_next(&mut self) {
        self.apply_operator(
            word_target(WordKind::LongWord, WordEdge::Start, Direction::Forward),
            OperatorVerb::Copy,
        );
    }

    pub(crate) fn copy_right_until_char(&mut self, c: char, before_char: bool, current_line: bool) {
        if let Some(index) = self.line_buffer.find_char_right(c, current_line) {
            let extra = if before_char { 0 } else { c.len_utf8() };
            let copy_range = self.line_buffer.insertion_point()..index + extra;
            self.copy_range(copy_range);
        }
    }

    pub(crate) fn copy_left_until_char(&mut self, c: char, before_char: bool, current_line: bool) {
        if let Some(index) = self.line_buffer.find_char_left(c, current_line) {
            let extra = if before_char { c.len_utf8() } else { 0 };
            let copy_range = index + extra..self.line_buffer.insertion_point();
            self.copy_range(copy_range);
        }
    }

    /// Expand the range to include `open_char` and `close_char`
    fn expand_range_to_include_pair(&self, range: Range<usize>) -> Option<Range<usize>> {
        let start = self.line_buffer.grapheme_left_index_from_pos(range.start);
        let end = self.line_buffer.grapheme_right_index_from_pos(range.end);

        Some(start..end)
    }
}

/// Replaces the selection, if any, then inserts the clipboard content before
/// the caret. Linewise content lands above the current line (vi `P`).
///
/// An empty clipboard pastes nothing and must not turn the command into a
/// delete of the selection. That is also how a system clipboard reads when it
/// cannot be reached or holds no text.
fn insert_clipboard_content_before(line_buffer: &mut LineBuffer, clipboard: &mut dyn Clipboard) {
    let content = clipboard.get();
    if content.0.is_empty() {
        return;
    }
    line_buffer.delete_selection();
    match content {
        (content, Granularity::CharWise) => {
            line_buffer.insert_str(&content);
        }
        (mut content, Granularity::LineWise) => {
            line_buffer.move_to_line_start();
            if !content.ends_with('\n') {
                content.push('\n');
            }
            line_buffer.insert_str(&content);
        }
    }
}

/// Replaces the selection, if any, then inserts the clipboard content after
/// the caret. Linewise content lands below the current line (vi `p`).
///
/// An empty clipboard is a no-op, as in [`insert_clipboard_content_before`].
fn insert_clipboard_content_after(line_buffer: &mut LineBuffer, clipboard: &mut dyn Clipboard) {
    let content = clipboard.get();
    if content.0.is_empty() {
        return;
    }
    // After replacing a selection the cursor already sits at the deletion
    // point, so it must NOT skip a grapheme; only the plain no-selection `p`
    // steps past the grapheme under the cursor before inserting.
    let had_selection = line_buffer.selection_anchor().is_some();
    line_buffer.delete_selection();
    match content {
        (content, Granularity::CharWise) => {
            if !had_selection {
                line_buffer.move_right();
            }
            line_buffer.insert_str(&content);
        }
        (mut content, Granularity::LineWise) => {
            if !content.ends_with('\n') {
                content.push('\n');
            }
            let ip = line_buffer.insertion_point();
            match line::start_of_next_line(line_buffer.get_buffer(), ip) {
                // A line exists below: insert at its start so the pasted lines
                // land between current and next — i.e. below the current line.
                Some(next) => {
                    line_buffer.set_insertion_point(next);
                    line_buffer.insert_str(&content);
                }
                // Last line: no line below, so append after the current line's
                // terminator. Drop the trailing `\n` so no blank line is added,
                // otherwise the paste would land *above* (like `P`).
                None => {
                    let trimmed = content.strip_suffix('\n').unwrap_or(&content);
                    if line_buffer.is_empty() {
                        // No current line to append below — insert as-is so an
                        // empty buffer (e.g. after `dd` on the only line) does
                        // not gain a leading blank line.
                        line_buffer.insert_str(trimmed);
                    } else {
                        line_buffer.set_insertion_point(line_buffer.len());
                        line_buffer.insert_str(&format!("\n{trimmed}"));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod fuzz_tests;

#[cfg(test)]
mod test {
    use super::*;
    use crate::prompt::PromptViMode;
    use crate::{Direction, FindStop, WordEdge, WordKind};
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    impl Editor {
        fn cut_text_object(&mut self, text_object: TextObject) {
            self.operate_on_text_object(text_object, OperatorVerb::Cut, 1);
        }

        fn copy_text_object(&mut self, text_object: TextObject) {
            self.operate_on_text_object(text_object, OperatorVerb::Copy, 1);
        }
    }

    fn editor_with(buffer: &str) -> Editor {
        let mut editor = Editor::default();
        editor.set_buffer(buffer.to_string(), UndoBehavior::CreateUndoPoint);
        editor
    }

    fn vi_editor(buffer: &str, vi_mode: PromptViMode) -> Editor {
        let mut editor = editor_with(buffer);
        editor.set_edit_mode(PromptEditMode::Vi(vi_mode));
        editor
    }

    /// A cut to the end takes the text a selection reaches over, so the
    /// selection may not outlive it.
    #[rstest]
    fn cutting_to_the_end_of_a_selection_leaves_a_cursor_in_the_buffer(
        #[values(
            EditCommand::CutToLineEnd,
            EditCommand::ClearToLineEnd,
            EditCommand::KillLine,
            EditCommand::CutToEnd,
            EditCommand::DeleteWord
        )]
        command: EditCommand,
        #[values(
            PromptEditMode::Vi(PromptViMode::Visual),
            PromptEditMode::Helix(crate::PromptHelixMode::Normal),
            PromptEditMode::Emacs
        )]
        mode: PromptEditMode,
        #[values((4, 7), (7, 4), (5, 7))] (anchor, head): (usize, usize),
    ) {
        let mut editor = editor_with("one two");
        editor.set_edit_mode(mode);
        editor.line_buffer.set_cursor(Cursor::new(anchor, head));
        // Where the cursor shows, which under a block is on the last grapheme.
        let caret = editor.insertion_point();

        editor.run_edit_command(&command);

        assert_eq!(editor.get_buffer(), &"one two"[..caret]);
        assert!(editor.line_buffer.cursor().end() <= editor.get_buffer().len());
    }

    /// The end of a selection is exclusive: one that takes a line break along
    /// ends where the next line starts, without selecting any of that line.
    #[rstest]
    #[case::line_break("ab\ncd\nef", (0, 3), "cd\nef", "ab\n")]
    #[case::crlf("ab\r\ncd", (0, 4), "cd", "ab\r\n")]
    #[case::empty_line("a\n\nb\nc", (0, 3), "b\nc", "a\n\n")]
    #[case::into_the_next_line("ab\ncd\nef", (0, 4), "ef", "ab\ncd\n")]
    fn a_linewise_cut_leaves_the_line_after_the_selection(
        #[case] buffer: &str,
        #[case] (anchor, head): (usize, usize),
        #[case] left_over: &str,
        #[case] register: &str,
    ) {
        let mut editor = vi_editor(buffer, PromptViMode::Visual);
        editor.line_buffer.set_cursor(Cursor::new(anchor, head));

        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::LineWise,
        });

        assert_eq!(editor.get_buffer(), left_over);
        assert_eq!(editor.cut_buffer.get().0, register);
    }

    /// The two cuts the test above leaves out, since they take more or other
    /// text than what follows the caret.
    #[rstest]
    #[case::linewise("ab\ncd", (3, 5), EditCommand::CutToEndLinewise { leave_blank_line: false }, "ab")]
    #[case::from_the_line_start("é b\nün", (0, 8), EditCommand::CutFromLineStart, "é b\nn")]
    fn cutting_lines_under_a_selection_leaves_a_cursor_in_the_buffer(
        #[case] buffer: &str,
        #[case] (anchor, head): (usize, usize),
        #[case] command: EditCommand,
        #[case] left_over: &str,
    ) {
        let mut editor = vi_editor(buffer, PromptViMode::Visual);
        editor.line_buffer.set_cursor(Cursor::new(anchor, head));

        editor.run_edit_command(&command);

        assert_eq!(editor.get_buffer(), left_over);
        assert!(editor.line_buffer.cursor().end() <= left_over.len());
    }

    /// Put a local clipboard holding `content` where the OS one sits, so a
    /// test neither needs a display server nor clobbers the clipboard of
    /// whoever runs it.
    #[cfg(feature = "system_clipboard")]
    fn with_local_system_clipboard(mut editor: Editor, content: &str) -> Editor {
        editor.system_clipboard = get_local_clipboard();
        editor.system_clipboard.set(content, Granularity::CharWise);
        editor
    }

    /// Run `command` the way vi's `"+` and helix's `Space` lower it.
    #[cfg(feature = "system_clipboard")]
    fn run_on_system(editor: &mut Editor, command: EditCommand) {
        editor.run_edit_command(&EditCommand::OnSystemClipboard(Box::new(command)));
    }

    // The Vi-normal cursor invariant ("cursor never rests past the last
    // grapheme") is enforced by the `RestPolicy` commit boundary in
    // `run_edit_command`, not by a per-command clamp. These cover the
    // behavioural scenarios from nushell/reedline#1069 by driving real
    // `EditCommand`s through that boundary.

    #[test]
    fn vi_normal_clamps_cursor_off_the_end() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToEnd { select: false });
        // rests on the last grapheme 'o' (byte 4), not past it (byte 5)
        assert_eq!(editor.insertion_point(), 4);
    }

    #[test]
    fn vi_normal_clamps_to_line_end() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToLineEnd { select: false });
        assert_eq!(editor.insertion_point(), 4);
    }

    #[test]
    fn vi_insert_does_not_clamp_off_the_end() {
        let mut editor = vi_editor("hello", PromptViMode::Insert);
        editor.run_edit_command(&EditCommand::MoveToEnd { select: false });
        // insert mode's caret may sit past the last grapheme
        assert_eq!(editor.insertion_point(), 5);
    }

    #[test]
    fn vi_normal_empty_buffer_stays_at_zero() {
        let mut editor = vi_editor("", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToEnd { select: false });
        assert_eq!(editor.insertion_point(), 0);
    }

    #[test]
    fn vi_normal_within_bounds_is_unchanged() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 2,
            select: false,
        });
        assert_eq!(editor.insertion_point(), 2);
    }

    #[test]
    fn vi_normal_clamps_onto_multibyte_grapheme() {
        let mut editor = vi_editor("café", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToEnd { select: false });
        // 'é' is 2 bytes, so the last grapheme starts at byte 3, not 4
        assert_eq!(editor.insertion_point(), "caf".len());
    }

    // ======================================================================
    // FLIP SAFETY NET — gates the cursor-as-truth flip (storage follows Helix)
    //
    // INVARIANT masters (`net_*`): pin `insertion_point()` / `get_selection()`
    // values the storage swap must preserve byte-for-byte. These MUST stay
    // green through the flip — they are the proof the swap was faithful.
    // (#694/#893 and the inclusive-cut cases are already pinned by the tests
    // above; these cover the gaps: Between-mode resting, no-anchor/backward
    // selection, and the bare-block-vs-deliberate-selection distinction.)
    // ======================================================================

    #[rstest]
    #[case(PromptViMode::Insert, "hello", 5)] // Between: caret may rest at len
    #[case(PromptViMode::Normal, "hello", 4)] // OnGrapheme: onto the last grapheme
    #[case(PromptViMode::Insert, "café", 5)] // multibyte, insert rests at len
    #[case(PromptViMode::Normal, "café", 3)] // multibyte, normal on last grapheme
    #[case(PromptViMode::Insert, "", 0)]
    #[case(PromptViMode::Normal, "", 0)]
    fn net_insertion_point_at_end(
        #[case] mode: PromptViMode,
        #[case] buf: &str,
        #[case] expect: usize,
    ) {
        let mut editor = vi_editor(buf, mode);
        editor.run_edit_command(&EditCommand::MoveToEnd { select: false });
        assert_eq!(editor.insertion_point(), expect);
    }

    #[test]
    fn net_insertion_point_emacs_rests_at_len() {
        // Default/Emacs is `Between`: the caret may sit past the last grapheme.
        let mut editor = editor_with("hello");
        editor.run_edit_command(&EditCommand::MoveToEnd { select: false });
        assert_eq!(editor.insertion_point(), 5);
    }

    #[test]
    fn net_get_selection_none_without_anchor() {
        // A bare cursor (no anchor planted) is not a selection.
        let editor = vi_editor("hello", PromptViMode::Normal);
        assert_eq!(editor.get_selection(), None);
    }

    #[test]
    fn net_get_selection_backward_is_ordered() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.move_to_position(3, false);
        editor.run_edit_command(&EditCommand::MoveLeft { select: true });
        editor.run_edit_command(&EditCommand::MoveLeft { select: true });
        // head left of anchor; get_selection returns an ordered (start, end).
        assert_eq!(editor.get_selection(), Some((1, 4)));
    }

    // --- selection_head_cell: the cell a cursor style may claim -------------

    #[test]
    fn head_cell_is_the_last_grapheme_of_a_forward_selection() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.move_to_position(1, false);
        editor.run_edit_command(&EditCommand::MoveRight { select: true });
        assert_eq!(editor.get_selection(), Some((1, 3)), "setup");
        assert_eq!(editor.selection_head_cell(), Some((2, 3)));
    }

    #[test]
    fn head_cell_is_the_first_grapheme_of_a_backward_selection() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.move_to_position(2, false);
        editor.run_edit_command(&EditCommand::MoveLeft { select: true });
        assert_eq!(editor.get_selection(), Some((1, 3)), "setup");
        assert_eq!(editor.selection_head_cell(), Some((1, 2)));
    }

    // --- set_insertion_point: the cursor setter a host gets ------------------

    #[test]
    fn set_insertion_point_moves_the_cursor() {
        let mut editor = editor_with("hello world");
        editor.set_insertion_point(5);
        assert_eq!(editor.insertion_point(), 5);
    }

    #[test]
    fn set_insertion_point_stops_at_the_end_of_the_buffer() {
        let mut editor = editor_with("hello");
        editor.set_insertion_point(42);
        assert_eq!(editor.insertion_point(), 5);
    }

    #[test]
    fn set_insertion_point_moves_back_out_of_a_grapheme() {
        // The thumbs-up is four bytes, from 1 to 5.
        let mut editor = editor_with("a\u{1f44d}b");
        editor.set_insertion_point(3);
        assert_eq!(editor.insertion_point(), 1);
        assert!(editor.line_buffer.is_valid());
    }

    #[test]
    fn set_insertion_point_drops_a_selection() {
        let mut editor = editor_with("hello world");
        editor.run_edit_command(&EditCommand::MoveLeft { select: true });
        assert!(editor.get_selection().is_some(), "setup");
        editor.set_insertion_point(2);
        assert_eq!(editor.get_selection(), None);
        assert_eq!(editor.insertion_point(), 2);
    }

    #[test]
    fn set_insertion_point_keeps_a_block_cursor_on_the_last_grapheme() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.set_insertion_point(5);
        assert_eq!(editor.insertion_point(), 4);
    }

    #[test]
    fn head_cell_is_grapheme_wide() {
        let mut editor = vi_editor("a\u{1f44d}b", PromptViMode::Normal);
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::MoveRight { select: true });
        assert_eq!(editor.get_selection(), Some((0, 5)), "setup");
        assert_eq!(editor.selection_head_cell(), Some((1, 5)));
    }

    #[test]
    fn no_head_cell_without_a_selection() {
        let editor = vi_editor("hello", PromptViMode::Normal);
        assert_eq!(editor.selection_head_cell(), None);
    }

    #[test]
    fn no_head_cell_under_a_bar_caret() {
        // Vi insert rests *between* graphemes: a backward selection has the
        // caret boundary touching the range, but no cell belongs to the
        // cursor, so the whole range keeps the selection style.
        let mut editor = vi_editor("hello", PromptViMode::Insert);
        editor.move_to_position(2, false);
        editor.run_edit_command(&EditCommand::MoveLeft { select: true });
        assert!(editor.get_selection().is_some(), "setup");
        assert_eq!(editor.selection_head_cell(), None);
    }

    // BEHAVIOR(E): we follow helix — a bare cursor and a 1-grapheme selection
    // render the SAME (the 1-wide block IS the cursor), so we deliberately do
    // NOT distinguish them. The editor-level invariant kept here is only that a
    // deliberate selection reports a range. "A bare cursor is not highlighted"
    // is a *painter* invariant (helix rule: highlight = range minus the 1-wide
    // cursor cell), pinned when we touch the render side of the flip.
    //
    // NOTE: the exact range value is BEHAVIOR the flip may shift — the inclusive
    // `+1` goes away with `selection_inclusive`. The stable selection invariants
    // are the cut-result tests above (buffer + cut content), not raw ranges.
    #[test]
    fn net_deliberate_selection_reports_a_range() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.move_to_position(1, false);
        editor.run_edit_command(&EditCommand::MoveRight { select: true });
        assert_eq!(editor.get_selection(), Some((1, 3)));
    }

    // Esc-from-insert is lowered (in the Vi machine) to a backward grapheme
    // step, and the engine relays the new rest policy via `sync_edit_mode`
    // *before* that step runs. These replicate that seam sequence — insert
    // caret, `sync_edit_mode` (no commit), then the step — to pin the timing:
    // the step must read `OnGrapheme`, must not double-step a caret sitting at
    // the line end, and must not cross the line under the cell-caret policy.

    /// Helper: caret in insert at `at`, then the Esc seam (policy relayed
    /// without committing) followed by the backward grapheme step.
    ///
    /// Pins the line-clamped path (`cross_line_cursor = false`): these tests
    /// observe the seam timing through the at-line-edge behavior, which is only
    /// stable when the cell caret can't cross the newline. Cross-line wrapping
    /// (now the default) is covered by its own tests.
    fn esc_back_from_insert(buffer: &str, at: usize) -> Editor {
        let mut editor = vi_editor(buffer, PromptViMode::Insert);
        editor.set_cross_line_cursor(false);
        editor.line_buffer.set_insertion_point(at);
        editor.sync_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.run_edit_command(&EditCommand::Move(MotionTarget::Grapheme(
            Direction::Backward,
        )));
        editor
    }

    #[test]
    fn esc_back_steps_one_within_line() {
        // caret on the last 'c' (as after `i`): steps back onto the first 'c'
        let editor = esc_back_from_insert("aa bb cc", 7);
        assert_eq!(editor.insertion_point(), 6);
    }

    #[test]
    fn esc_back_at_line_end_does_not_double_step() {
        // caret appended past the end (as after `A`): the relay must NOT commit
        // and pull it back, or the step would land on 6 instead of the last 'c'
        let editor = esc_back_from_insert("aa bb cc", 8);
        assert_eq!(editor.insertion_point(), 7);
    }

    #[test]
    fn esc_back_at_line_start_stays_in_line() {
        // caret at column 0 of the second line: the cell-caret can't cross the
        // newline, so it stays put rather than jumping onto the line above
        let editor = esc_back_from_insert("ab\ncd", 3);
        assert_eq!(editor.insertion_point(), 3);
    }

    #[test]
    fn esc_back_on_trailing_empty_line_stays() {
        // the `cc`/`S`-then-Esc shape: caret on a blank last line stays there
        let editor = esc_back_from_insert("a\n\n", 3);
        assert_eq!(editor.insertion_point(), 3);
    }

    // The commit boundary also fires on the two state changes that bypass
    // `run_edit_command`: buffer replacement (history navigation) and edit-mode
    // transitions (e.g. Esc into Vi normal). Both were clamped by #1069 too.

    #[test]
    fn vi_normal_set_buffer_clamps_cursor() {
        // history navigation replaces the buffer (cursor lands at the end)
        let mut editor = vi_editor("", PromptViMode::Normal);
        editor.set_buffer("hello".to_string(), UndoBehavior::CreateUndoPoint);
        assert_eq!(editor.insertion_point(), 4);
    }

    #[test]
    fn vi_normal_set_buffer_clamps_multibyte() {
        let mut editor = vi_editor("", PromptViMode::Normal);
        editor.set_buffer("café".to_string(), UndoBehavior::CreateUndoPoint);
        assert_eq!(editor.insertion_point(), "caf".len());
    }

    #[test]
    fn entering_vi_normal_clamps_cursor() {
        // simulates Esc: the cursor sits past the end in insert mode, then the
        // mode flips to normal and the commit-on-mode-change pulls it back
        let mut editor = vi_editor("hello", PromptViMode::Insert);
        editor.run_edit_command(&EditCommand::MoveToEnd { select: false });
        assert_eq!(editor.insertion_point(), 5);
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        assert_eq!(editor.insertion_point(), 4);
    }

    #[test]
    fn entering_vi_insert_does_not_move_cursor() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 4,
            select: false,
        });
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Insert));
        assert_eq!(editor.insertion_point(), 4);
    }

    // Selections built by selecting motions still cut the right bytes after the
    // commit boundary runs on every move — including across a multibyte grapheme.

    #[test]
    fn vi_normal_selection_cut_is_inclusive() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 0,
            select: false,
        });
        for _ in 0..2 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        // head on 'l' (byte 2); Vi-normal selection is inclusive → covers [0,3)
        assert_eq!(editor.get_selection(), Some((0, 3)));
        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "lo");
        assert_eq!(editor.cut_buffer.get().0, "hel");
    }

    #[test]
    fn vi_normal_selection_cut_spans_multibyte_grapheme() {
        let mut editor = vi_editor("caféx", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 0,
            select: false,
        });
        for _ in 0..3 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        // head on 'é' (byte 3); inclusive end extends over both bytes of é → 5
        assert_eq!(editor.get_selection(), Some((0, 5)));
        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "x");
        assert_eq!(editor.cut_buffer.get().0, "café");
    }

    // Regression for #893: a single selecting move must extend the selection by
    // exactly one grapheme, not two. The default (exclusive) policy means the
    // selection end is the head — the cursor-as-range model has no place for the
    // off-by-one that produced the two-char grab.
    #[test]
    fn shift_select_grabs_one_grapheme_per_step() {
        let mut editor = editor_with("hello");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::MoveRight { select: true });
        assert_eq!(editor.get_selection(), Some((0, 1)));
        editor.run_edit_command(&EditCommand::MoveRight { select: true });
        assert_eq!(editor.get_selection(), Some((0, 2)));
    }

    #[test]
    fn shift_select_one_grapheme_over_multibyte() {
        let mut editor = editor_with("café"); // 'é' is 2 bytes at [3,5)
        editor.move_to_position(3, false);
        editor.run_edit_command(&EditCommand::MoveRight { select: true });
        assert_eq!(editor.get_selection(), Some((3, 5))); // one grapheme, not two
    }

    #[test]
    fn select_all_captures_inclusivity_at_plant_time() {
        // `select_all` plants its anchor outside the motion path; it must still
        // capture inclusivity, so a later mode switch (vi normal → insert here)
        // can't shrink the selection by the final grapheme.
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::SelectAll);
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Insert));
        assert_eq!(editor.get_selection(), Some((0, 5)));
    }

    // --- granularity gate -------------------------------------------------
    //
    // dd/dgg/dG/yy (and the cgg/cG blank-line variant) currently lower to
    // dedicated linewise commands. The granularity axis will re-lower them
    // through the operator verbs; these golden masters pin the exact buffer,
    // cursor, cut content, and — crucially — the `Granularity::LineWise` register
    // tag (what makes paste linewise) so the re-lowering stays behavior-preserving.
    // Buffer "aaa\nbbb\nccc": a@0..3, \n@3, b@4..7, \n@7, c@8..11; cursor in "bbb".

    fn linewise_editor() -> Editor {
        let mut editor = editor_with("aaa\nbbb\nccc");
        editor.move_to_position(5, false);
        editor
    }

    #[test]
    fn cut_current_line_is_linewise() {
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::CutCurrentLine);
        assert_eq!(editor.get_buffer(), "aaa\nccc");
        assert_eq!(editor.insertion_point(), 4);
        let (content, mode) = editor.cut_buffer.get();
        assert_eq!(content, "bbb\n");
        assert!(matches!(mode, Granularity::LineWise));
    }

    // --- explicit-granularity target (Phase 2 step 3 makes these pass) ----
    //
    // The new vocab: `dd` = `Cut(LineEdge, LineWise)`, `dgg` = `Cut(BufferEdge(Bwd),
    // LineWise)`, `dG` = `Cut(BufferEdge(Fwd), LineWise)`. `operate` must snap a
    // LineWise span out to whole lines (incl. the `dG` leading-\n fixup) and tag
    // the register `LineWise`. These mirror the dedicated-command golden masters
    // above. (`operate` ignores granularity until step 3, so they start red.)

    #[test]
    fn cut_lineedge_linewise_matches_current_line() {
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::LineEdge(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "aaa\nccc");
        assert_eq!(editor.insertion_point(), 4);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "bbb\n");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn cut_bufferedge_back_linewise_cuts_through_current_line() {
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::BufferEdge(Direction::Backward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "ccc");
        assert_eq!(editor.insertion_point(), 0);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "aaa\nbbb\n");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn cut_bufferedge_fwd_linewise_eats_leading_newline() {
        // the `dG` fixup: reaching buffer end consumes the *preceding* \n so no
        // stray blank line is left.
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::BufferEdge(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "aaa");
        assert_eq!(editor.insertion_point(), 3);
        let (content, gran) = editor.cut_buffer.get();
        // The buffer-end fixup eats the *preceding* `\n` from the deletion only;
        // the register keeps content (no leading `\n`) so paste stays blank-safe.
        assert_eq!(content, "bbb\nccc");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn copy_lineedge_linewise_tags_register_nondestructively() {
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Copy {
            target: MotionTarget::LineEdge(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "aaa\nbbb\nccc"); // unchanged
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "bbb\n");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn cut_lineedge_charwise_stays_charwise() {
        // CharWise must NOT snap: `d$` from mid-line cuts to the line end only.
        let mut editor = linewise_editor(); // cursor 5, inside "bbb"
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::LineEdge(Direction::Forward),
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "aaa\nb\nccc"); // removed "bb"
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "bb");
        assert_eq!(gran, Granularity::CharWise);
    }

    #[test]
    fn cut_line_down_linewise_deletes_current_and_next() {
        // `dj` from "bbb" deletes bbb + ccc, linewise.
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Line(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "aaa");
        let (content, gran) = editor.cut_buffer.get();
        // Register keeps the line content only — no leading `\n` — so a linewise
        // paste does not gain a spurious blank line.
        assert_eq!(content, "bbb\nccc");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn cut_line_up_linewise_deletes_current_and_prev() {
        // `dk` from "bbb" deletes aaa + bbb, linewise.
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Line(Direction::Backward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "ccc");
        assert_eq!(editor.insertion_point(), 0);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "aaa\nbbb\n");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn cut_line_down_on_last_line_cuts_only_that_line() {
        // `dj` on the last line: the motion stays put (no line below), so the
        // linewise snap consumes just the current line — including its
        // *leading* `\n` (the buffer-end fixup), leaving no stray blank line.
        let mut editor = editor_with("aaa\nbbb\nccc");
        editor.move_to_position(9, false); // inside "ccc"
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Line(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "aaa\nbbb");
        let (content, gran) = editor.cut_buffer.get();
        // Register keeps content only; the leading `\n` is eaten from the
        // deletion alone, keeping a later linewise paste blank-safe.
        assert_eq!(content, "ccc");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn dd_on_last_line_then_paste_leaves_no_blank_line() {
        // Regression: a linewise cut of the last line stored the deletion span
        // (with its eaten leading `\n`) in the register, so a later linewise
        // paste re-introduced that newline as a spurious blank line.
        let mut editor = vi_editor("ab\ncd", PromptViMode::Normal);
        editor.line_buffer.set_insertion_point(3); // on "cd"
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::LineEdge(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "ab");
        assert_eq!(editor.cut_buffer.get().0, "cd"); // content only
        editor.run_edit_command(&EditCommand::PasteCutBufferBefore);
        assert_eq!(editor.get_buffer(), "cd\nab"); // no leading blank line
    }

    #[test]
    fn word_operator_never_splits_a_combining_grapheme() {
        // Regression: NFD "aé" = 'a' + 'e' + U+0301 (combining acute). The
        // combining mark classifies differently, so the word-start boundary lands
        // mid-grapheme; `dw` must floor to a grapheme boundary rather than cut
        // mid-cluster and strand the combining mark at the buffer start.
        let mut editor = vi_editor("ae\u{0301}", PromptViMode::Normal);
        editor.line_buffer.set_insertion_point(0);
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Word {
                kind: WordKind::Word,
                edge: WordEdge::Start,
                direction: Direction::Forward,
            },
            granularity: Granularity::CharWise,
        });
        let buf = editor.get_buffer();
        assert!(
            !buf.starts_with('\u{0301}'),
            "word operator orphaned a combining mark: {buf:?}"
        );
    }

    #[test]
    fn paste_after_over_selection_does_not_skip_a_grapheme() {
        // Regression: paste-after replaced the selection then `move_right`,
        // skipping the first remaining grapheme, so the register landed one
        // grapheme too late ("hello" + select "hel" + register "xyz" → "lxyzo").
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.cut_buffer.set("xyz", Granularity::CharWise);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 0,
            select: false,
        });
        for _ in 0..2 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        assert_eq!(editor.get_selection(), Some((0, 3))); // "hel"
        editor.run_edit_command(&EditCommand::PasteCutBufferAfter);
        assert_eq!(editor.get_buffer(), "xyzlo");
    }

    #[test]
    fn paste_before_over_selection_replaces_it() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.cut_buffer.set("xyz", Granularity::CharWise);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 0,
            select: false,
        });
        for _ in 0..2 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        assert_eq!(editor.get_selection(), Some((0, 3))); // "hel"
        editor.run_edit_command(&EditCommand::PasteCutBufferBefore);
        assert_eq!(editor.get_buffer(), "xyzlo");
        assert_eq!(editor.get_selection(), None);
    }

    /// Vim refuses to paste an empty register (E353) instead of deleting the
    /// selection the paste would have replaced.
    #[rstest]
    #[case::after(EditCommand::PasteCutBufferAfter)]
    #[case::before(EditCommand::PasteCutBufferBefore)]
    #[case::emacs_yank(EditCommand::Paste)]
    fn paste_of_an_empty_cut_buffer_keeps_the_selected_text(#[case] paste: EditCommand) {
        let mut editor = vi_editor("foo bar", PromptViMode::Normal);
        editor.line_buffer.set_cursor(Cursor::new(4, 7));

        editor.run_edit_command(&paste);

        assert_eq!(editor.get_buffer(), "foo bar");
    }

    #[test]
    fn paste_after_of_an_empty_cut_buffer_leaves_the_cursor_alone() {
        let mut editor = vi_editor("abc", PromptViMode::Normal);
        editor.move_to_position(0, false);
        editor.commit_cursor();

        editor.run_edit_command(&EditCommand::PasteCutBufferAfter);

        assert_eq!(editor.get_buffer(), "abc");
        assert_eq!(editor.insertion_point(), 0);
    }

    #[test]
    fn paste_after_linewise_on_last_line_lands_below() {
        // Regression: `p` on the last line fell back to the line start (no line
        // below), pasting *above* like `P`.
        let mut editor = editor_with("ab");
        editor.cut_buffer.set("cd", Granularity::LineWise);
        editor.line_buffer.set_insertion_point(0);
        editor.run_edit_command(&EditCommand::PasteCutBufferAfter);
        assert_eq!(editor.get_buffer(), "ab\ncd"); // below, not "cd\nab"
    }

    #[test]
    fn paste_after_linewise_into_empty_buffer_has_no_blank_line() {
        // Regression (introduced by the last-line paste fix): `dd` on the only
        // line empties the buffer, and `p` must not prepend a blank line.
        let mut editor = editor_with("");
        editor.cut_buffer.set("ab", Granularity::LineWise);
        editor.run_edit_command(&EditCommand::PasteCutBufferAfter);
        assert_eq!(editor.get_buffer(), "ab");
    }

    #[test]
    fn paste_after_linewise_middle_line_lands_below() {
        let mut editor = editor_with("a\nb");
        editor.cut_buffer.set("X", Granularity::LineWise);
        editor.line_buffer.set_insertion_point(0); // on line "a"
        editor.run_edit_command(&EditCommand::PasteCutBufferAfter);
        assert_eq!(editor.get_buffer(), "a\nX\nb");
    }

    #[test]
    fn paste_before_linewise_on_first_line_lands_above() {
        let mut editor = editor_with("a\nb\nc");
        editor.cut_buffer.set("x\n", Granularity::LineWise);
        editor.line_buffer.set_insertion_point(0); // on line "a"
        editor.run_edit_command(&EditCommand::PasteCutBufferBefore);
        assert_eq!(editor.get_buffer(), "x\na\nb\nc");
    }

    #[test]
    fn paste_before_linewise_middle_line_lands_above() {
        let mut editor = editor_with("a\nb\nc");
        editor.cut_buffer.set("x\n", Granularity::LineWise);
        editor.line_buffer.set_insertion_point(2); // on line "b"
        editor.run_edit_command(&EditCommand::PasteCutBufferBefore);
        assert_eq!(editor.get_buffer(), "a\nx\nb\nc");
    }

    #[test]
    fn visual_replace_char_replaces_whole_selection() {
        let mut editor = vi_editor("hello", PromptViMode::Normal);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 0,
            select: false,
        });
        for _ in 0..2 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        assert_eq!(editor.get_selection(), Some((0, 3))); // "hel"
        editor.run_edit_command(&EditCommand::ReplaceChar('x'));
        assert_eq!(editor.get_buffer(), "xxxlo");
    }

    #[test]
    fn cut_line_up_on_first_line_cuts_only_that_line() {
        // `dk` on the first line: no line above, so only the current line goes.
        let mut editor = editor_with("aaa\nbbb\nccc");
        editor.move_to_position(1, false);
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Line(Direction::Backward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "bbb\nccc");
        assert_eq!(editor.insertion_point(), 0);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "aaa\n");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn cut_line_down_on_single_line_buffer_empties_it() {
        let mut editor = editor_with("aaa");
        editor.move_to_position(1, false);
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Line(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "");
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "aaa");
        assert_eq!(gran, Granularity::LineWise);
    }

    // --- the Change verb (vi linewise change: `cc`/`cj`/`cgg`/`cG`) ---------
    //
    // Change is Cut with the LineWise snap keeping the line terminators: the
    // spanned lines' *content* is consumed and one blank line remains for the
    // re-entered insert mode. The register is tagged LineWise like vim's.

    #[test]
    fn change_lineedge_linewise_blanks_current_line() {
        // `cc` from "bbb": content gone, blank line kept, cursor at its start.
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Change {
            target: MotionTarget::LineEdge(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "aaa\n\nccc");
        assert_eq!(editor.insertion_point(), 4);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "bbb");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn change_line_down_blanks_current_and_next() {
        // `cj` from "bbb": bbb + ccc collapse into one blank line.
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Change {
            target: MotionTarget::Line(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "aaa\n");
        assert_eq!(editor.insertion_point(), 4);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "bbb\nccc");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn change_line_up_blanks_current_and_prev() {
        // `ck` from "bbb": aaa + bbb collapse into one blank line.
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Change {
            target: MotionTarget::Line(Direction::Backward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "\nccc");
        assert_eq!(editor.insertion_point(), 0);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "aaa\nbbb");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn change_bufferedge_back_matches_legacy_leave_blank_command() {
        // `cgg` — must reproduce `CutFromStartLinewise { leave_blank_line: true }`
        // (the golden master above) exactly.
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Change {
            target: MotionTarget::BufferEdge(Direction::Backward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "\nccc");
        assert_eq!(editor.insertion_point(), 0);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "aaa\nbbb");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn change_bufferedge_fwd_matches_legacy_leave_blank_command() {
        // `cG` — must reproduce `CutToEndLinewise { leave_blank_line: true }`:
        // no buffer-end fixup; the preceding `\n` stays so a blank line remains.
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::Change {
            target: MotionTarget::BufferEdge(Direction::Forward),
            granularity: Granularity::LineWise,
        });
        assert_eq!(editor.get_buffer(), "aaa\n");
        assert_eq!(editor.insertion_point(), 4);
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "bbb\nccc");
        assert_eq!(gran, Granularity::LineWise);
    }

    #[test]
    fn change_charwise_behaves_like_cut() {
        // For CharWise spans Change and Cut are the same operator.
        let mut editor = linewise_editor(); // cursor 5, inside "bbb"
        editor.run_edit_command(&EditCommand::Change {
            target: MotionTarget::LineEdge(Direction::Forward),
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "aaa\nb\nccc"); // removed "bb"
        let (content, gran) = editor.cut_buffer.get();
        assert_eq!(content, "bb");
        assert_eq!(gran, Granularity::CharWise);
    }

    #[test]
    fn cut_from_start_linewise_cuts_through_current_line() {
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::CutFromStartLinewise {
            leave_blank_line: false,
        });
        assert_eq!(editor.get_buffer(), "ccc");
        assert_eq!(editor.insertion_point(), 0);
        let (content, mode) = editor.cut_buffer.get();
        assert_eq!(content, "aaa\nbbb\n");
        assert!(matches!(mode, Granularity::LineWise));
    }

    #[test]
    fn cut_from_start_linewise_leave_blank_keeps_empty_line() {
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::CutFromStartLinewise {
            leave_blank_line: true,
        });
        assert_eq!(editor.get_buffer(), "\nccc");
        assert_eq!(editor.insertion_point(), 0);
        let (content, mode) = editor.cut_buffer.get();
        assert_eq!(content, "aaa\nbbb");
        assert!(matches!(mode, Granularity::LineWise));
    }

    #[test]
    fn cut_to_end_linewise_cuts_from_current_line() {
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::CutToEndLinewise {
            leave_blank_line: false,
        });
        assert_eq!(editor.get_buffer(), "aaa");
        assert_eq!(editor.insertion_point(), 3);
        let (content, mode) = editor.cut_buffer.get();
        // Register holds content only (no leading `\n`); the deletion alone eats
        // the preceding terminator, so a later linewise paste stays blank-safe.
        assert_eq!(content, "bbb\nccc");
        assert!(matches!(mode, Granularity::LineWise));
    }

    #[test]
    fn copy_current_line_is_linewise_and_nondestructive() {
        let mut editor = linewise_editor();
        editor.run_edit_command(&EditCommand::CopyCurrentLine);
        assert_eq!(editor.get_buffer(), "aaa\nbbb\nccc"); // unchanged
        let (content, mode) = editor.cut_buffer.get();
        assert_eq!(content, "bbb\n");
        assert!(matches!(mode, Granularity::LineWise));
    }

    #[rstest]
    #[case("abc def ghi", 11, "abc def ")]
    #[case("abc def-ghi", 11, "abc def-")]
    #[case("abc def.ghi", 11, "abc ")]
    fn test_cut_word_left(#[case] input: &str, #[case] position: usize, #[case] expected: &str) {
        let mut editor = editor_with(input);
        editor.line_buffer.set_insertion_point(position);

        editor.cut_word_left();

        assert_eq!(editor.get_buffer(), expected);
    }

    #[rstest]
    #[case("abc def ghi", 11, "abc def ")]
    #[case("abc def-ghi", 11, "abc ")]
    #[case("abc def.ghi", 11, "abc ")]
    #[case("abc def gh ", 11, "abc def ")]
    fn test_cut_big_word_left(
        #[case] input: &str,
        #[case] position: usize,
        #[case] expected: &str,
    ) {
        let mut editor = editor_with(input);
        editor.line_buffer.set_insertion_point(position);

        editor.cut_big_word_left();

        assert_eq!(editor.get_buffer(), expected);
    }

    #[rstest]
    #[case("hello world", 0, 'l', 1, false, "lo world")]
    #[case("hello world", 0, 'l', 1, true, "llo world")]
    #[ignore = "Deleting two consecutive chars is not implemented correctly and needs the multiplier explicitly."]
    #[case("hello world", 0, 'l', 2, false, "o world")]
    #[case("hello world", 0, 'h', 1, false, "hello world")]
    #[case("hello world", 0, 'l', 3, true, "ld")]
    #[case("hello world", 4, 'o', 1, true, "hellorld")]
    #[case("hello world", 4, 'w', 1, false, "hellorld")]
    #[case("hello world", 4, 'o', 1, false, "hellrld")]
    fn test_cut_right_until_char(
        #[case] input: &str,
        #[case] position: usize,
        #[case] search_char: char,
        #[case] repeat: usize,
        #[case] before_char: bool,
        #[case] expected: &str,
    ) {
        let mut editor = editor_with(input);
        editor.line_buffer.set_insertion_point(position);
        for _ in 0..repeat {
            editor.cut_right_until_char(search_char, before_char, true);
        }
        assert_eq!(editor.get_buffer(), expected);
    }

    #[rstest]
    #[case("abc", 1, 'X', "aXc")]
    #[case("abc", 1, '🔄', "a🔄c")]
    #[case("a🔄c", 1, 'X', "aXc")]
    #[case("a🔄c", 1, '🔀', "a🔀c")]
    fn test_replace_char(
        #[case] input: &str,
        #[case] position: usize,
        #[case] replacement: char,
        #[case] expected: &str,
    ) {
        let mut editor = editor_with(input);
        editor.line_buffer.set_insertion_point(position);

        editor.replace_char(replacement);

        assert_eq!(editor.get_buffer(), expected);
    }

    #[test]
    fn visual_replace_char_replaces_only_the_caret_grapheme() {
        // Regression: under a Block/visual cursor head sits one grapheme past
        // the caret. `replace_char` paired the caret-based insertion point with
        // a head-based delete, clearing two graphemes ("hello" -> "lxlo").
        // Collapsing to the caret first keeps it a single-grapheme replace.
        let mut editor = vi_editor("hello", PromptViMode::Visual);
        editor.run_edit_command(&EditCommand::MoveToStart { select: false });
        editor.update_selection_anchor(true); // Block covers 'h': caret 0, head 1
        editor.replace_char('x');
        assert_eq!(editor.get_buffer(), "xello");
    }

    #[test]
    fn visual_move_line_does_not_panic_across_line_boundary() {
        // Regression: `move_line_*` measured the grapheme column from the caret
        // while `current_line_range` used the head; a selection straddling a
        // line boundary made `range.start > caret` and panicked on the slice.
        let mut editor = vi_editor("a\nbc", PromptViMode::Visual);
        editor.run_edit_command(&EditCommand::MoveToStart { select: false });
        editor.update_selection_anchor(true);
        // Drive vertical moves with the selection active — must not panic.
        editor.run_edit_command(&EditCommand::MoveLineDown { select: true });
        editor.run_edit_command(&EditCommand::MoveLineDown { select: true });
        editor.run_edit_command(&EditCommand::MoveLineUp { select: true });
    }

    #[test]
    fn linewise_cut_last_line_eats_whole_crlf_terminator() {
        // Regression (#10): cutting the last line must consume the whole
        // *preceding* terminator. On a CRLF buffer — reachable via a recalled
        // Windows history entry or `EditCommand::InsertString` — stepping back a
        // single byte left an orphan `\r` ("ab\r\ncd" + linewise cut → "ab\r").
        let mut editor = editor_with("ab\r\ncd");
        editor.operate(
            Cursor::point(5), // on 'd', the last line
            OperatorVerb::Cut,
            Granularity::LineWise,
        );
        assert_eq!(editor.get_buffer(), "ab");

        // The lone-LF case is unchanged.
        let mut editor = editor_with("ab\ncd");
        editor.operate(Cursor::point(4), OperatorVerb::Cut, Granularity::LineWise);
        assert_eq!(editor.get_buffer(), "ab");
    }

    #[test]
    fn cut_to_end_linewise_eats_whole_crlf_terminator() {
        // Sibling of #10 on the CutToEndLinewise path (a public EditCommand):
        // stepping back to the `\n` would orphan the `\r` of a CRLF terminator.
        let mut editor = editor_with("x\r\ncd");
        editor.line_buffer.set_insertion_point(3); // on 'c', the second line
        editor.cut_from_end_linewise(false);
        assert_eq!(editor.get_buffer(), "x");
        assert!(!editor.get_buffer().contains('\r'));
    }

    fn selected_text(editor: &Editor) -> String {
        let c = editor.line_buffer().cursor();
        editor.get_buffer()[c.start()..c.end()].to_string()
    }

    /// #766: a word-end move follows the caret, landing behind the word under
    /// a bar and on its last grapheme under a block.
    #[rstest]
    #[case::insert_word(PromptViMode::Insert, false, 12)]
    #[case::insert_big_word(PromptViMode::Insert, true, 16)]
    #[case::normal_word(PromptViMode::Normal, false, 11)]
    #[case::normal_big_word(PromptViMode::Normal, true, 15)]
    fn word_right_end_follows_the_caret(
        #[case] mode: PromptViMode,
        #[case] big: bool,
        #[case] expected: usize,
    ) {
        let command = if big {
            EditCommand::MoveBigWordRightEnd { select: false }
        } else {
            EditCommand::MoveWordRight { select: false }
        };
        let mut editor = vi_editor("this is some/cmd", mode);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 8, // on 's' of "some"
            select: false,
        });
        editor.run_edit_command(&command);
        assert_eq!(editor.insertion_point(), expected);
    }

    #[test]
    fn visual_move_word_right_select_covers_last_grapheme() {
        // #9: a selecting word-end motion must cover the word's last grapheme
        // (inclusive block geometry), not stop one grapheme short.
        let mut editor = vi_editor("foo bar", PromptViMode::Visual);
        editor.run_edit_command(&EditCommand::MoveToStart { select: false });
        editor.run_edit_command(&EditCommand::MoveWordRight { select: true });
        assert_eq!(selected_text(&editor), "foo");
    }

    #[test]
    fn visual_move_to_line_start_after_end_keeps_anchor_grapheme() {
        // #12: extend from 'd' to the line end, then back to the line start. The
        // grapheme the selection started on ('d') must stay covered on reversal
        // (vim keeps "abc d"), which needs the put_cursor anchor-flip.
        let mut editor = vi_editor("abc def", PromptViMode::Visual);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 4, // on 'd'
            select: false,
        });
        editor.run_edit_command(&EditCommand::MoveToLineEnd { select: true });
        editor.run_edit_command(&EditCommand::MoveToLineStart { select: true });
        assert_eq!(selected_text(&editor), "abc d");
    }

    #[test]
    fn visual_line_jk_keeps_anchor_grapheme_covered() {
        // #13: vertical visual motion must keep the grapheme the selection
        // started on covered, even across a direction reversal. "x\ny\nz",
        // select 'y' (byte 2), then j/k/k. The old raw `set_head` path dropped
        // the anchor; routing through put_cursor keeps it.
        let mut editor = vi_editor("x\ny\nz", PromptViMode::Visual);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 2, // 'y'
            select: false,
        });
        editor.update_selection_anchor(true);
        editor.run_edit_command(&EditCommand::MoveLineDown { select: true });
        editor.run_edit_command(&EditCommand::MoveLineUp { select: true });
        editor.run_edit_command(&EditCommand::MoveLineUp { select: true });

        let c = editor.line_buffer().cursor();
        assert!(
            c.start() <= 2 && 2 < c.end(),
            "byte 2 ('y', the anchor) must stay covered; selection was {:?}",
            c.start()..c.end()
        );
    }

    #[test]
    fn visual_line_jk_preserves_caret_column() {
        // Starting visual at a word end (caret one grapheme before the trailing
        // space), j then k must return the caret to its column — the column is
        // the caret's, not the head's, which under a Block cursor sits one
        // grapheme further on (onto the space) and drifts the selection by a
        // grapheme on every vertical move. "ab cd\nef gh": 'b' is byte 1.
        let mut editor = vi_editor("ab cd\nef gh", PromptViMode::Visual);
        editor.run_edit_command(&EditCommand::MoveToPosition {
            position: 1, // 'b', the end of "ab"
            select: false,
        });
        editor.update_selection_anchor(true);
        for _ in 0..2 {
            editor.run_edit_command(&EditCommand::MoveLineDown { select: true });
            editor.run_edit_command(&EditCommand::MoveLineUp { select: true });
            assert_eq!(
                editor.insertion_point(),
                1,
                "caret drifted off 'b' after a j/k round-trip"
            );
        }
    }

    #[test]
    fn select_until_char_in_bar_mode_opens_selection() {
        // Regression: `MoveRightUntil { select: true }` from a point in a
        // bar-caret mode (emacs / vi-insert) must open a selection. The old
        // `update_selection_anchor` + raw `set_head` path anchored on a point
        // (empty cursor) and the move then collapsed it, dropping the anchor.
        let mut editor = editor_with("This is a test!"); // default = Between (bar)
        editor.line_buffer.set_insertion_point(0);
        editor.run_edit_command(&EditCommand::MoveRightUntil {
            c: 's',
            select: true,
        });
        // 's' is byte 3; a bar selection is exclusive, covering bytes [0, 3).
        assert_eq!(editor.get_selection(), Some((0, 3)));

        // The backward form likewise opens a selection.
        let mut editor = editor_with("This is a test!");
        editor
            .line_buffer
            .set_insertion_point(editor.line_buffer.len());
        editor.run_edit_command(&EditCommand::MoveLeftUntil {
            c: 'T',
            select: true,
        });
        assert!(editor.get_selection().is_some());
    }

    fn str_to_edit_commands(s: &str) -> Vec<EditCommand> {
        s.chars().map(EditCommand::InsertChar).collect()
    }

    #[test]
    fn test_undo_insert_works_on_work_boundaries() {
        let mut editor = editor_with("This is  a");
        for cmd in str_to_edit_commands(" test") {
            editor.run_edit_command(&cmd);
        }
        assert_eq!(editor.get_buffer(), "This is  a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is  a");
        editor.run_edit_command(&EditCommand::Redo);
        assert_eq!(editor.get_buffer(), "This is  a test");
    }

    #[test]
    fn test_undo_backspace_works_on_word_boundaries() {
        let mut editor = editor_with("This is  a test");
        for _ in 0..6 {
            editor.run_edit_command(&EditCommand::Backspace);
        }
        assert_eq!(editor.get_buffer(), "This is  ");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is  a");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is  a test");
    }

    #[test]
    fn test_undo_delete_works_on_word_boundaries() {
        let mut editor = editor_with("This  is a test");
        editor.line_buffer.set_insertion_point(0);
        for _ in 0..7 {
            editor.run_edit_command(&EditCommand::Delete);
        }
        assert_eq!(editor.get_buffer(), "s a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "is a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This  is a test");
    }

    #[test]
    fn test_undo_insert_with_newline() {
        let mut editor = editor_with("This is a");
        for cmd in str_to_edit_commands(" \n test") {
            editor.run_edit_command(&cmd);
        }
        assert_eq!(editor.get_buffer(), "This is a \n test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is a \n");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is a");
    }

    #[test]
    fn test_undo_backspace_with_newline() {
        let mut editor = editor_with("This is a \n test");
        for _ in 0..8 {
            editor.run_edit_command(&EditCommand::Backspace);
        }
        assert_eq!(editor.get_buffer(), "This is ");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is a");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is a \n");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is a \n test");
    }

    #[test]
    fn test_undo_backspace_with_crlf() {
        let mut editor = editor_with("This is a \r\n test");
        for _ in 0..8 {
            editor.run_edit_command(&EditCommand::Backspace);
        }
        assert_eq!(editor.get_buffer(), "This is ");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is a");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is a \r\n");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This is a \r\n test");
    }

    #[test]
    fn test_cut_char_left_cuts_char_and_puts_in_buffer() {
        let mut editor = editor_with("hello");
        editor.line_buffer.set_insertion_point(3);
        editor.run_edit_command(&EditCommand::CutCharLeft);
        assert_eq!(editor.get_buffer(), "helo");
        assert_eq!(editor.cut_buffer.get().0, "l");
    }

    #[test]
    fn test_cut_char_left_at_beginning_of_line() {
        let starting_line = "This is a single line test";
        let mut editor = editor_with(starting_line);
        editor.line_buffer.set_insertion_point(0);
        editor.run_edit_command(&EditCommand::CutCharLeft);
        assert_eq!(editor.get_buffer(), starting_line);
    }

    #[test]
    fn test_cut_char_left_at_beginning_of_2nd_line() {
        let starting_line = "This is a \r\nmulti-line test";
        let mut editor = editor_with(starting_line);
        editor.line_buffer.set_insertion_point(12);
        editor.run_edit_command(&EditCommand::CutCharLeft);
        assert_eq!(editor.get_buffer(), starting_line);
    }

    #[test]
    fn test_cut_char_left_clears_stale_selection() {
        let mut editor = editor_with("hello");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.line_buffer.set_insertion_point(2);
        editor.update_selection_anchor(true);
        editor.run_edit_command(&EditCommand::MoveRight { select: true });
        // stale selection present
        editor.run_edit_command(&EditCommand::CutCharLeft);
        assert_eq!(editor.get_buffer(), "helo");
        assert_eq!(editor.cut_buffer.get().0, "l");
        assert!(editor.get_selection().is_none());
    }

    #[test]
    fn test_cut_selection_linewise_single_line() {
        let mut editor = editor_with("hello world");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.line_buffer.set_insertion_point(2);
        editor.update_selection_anchor(true);
        // Select "llo" (positions 2..5 inclusive in normal mode)
        for _ in 0..2 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::LineWise,
        });
        // X in visual mode should cut the entire line
        assert_eq!(editor.get_buffer(), "");
    }

    #[test]
    fn test_cut_selection_linewise_multi_line() {
        let mut editor = editor_with("first\nsecond\nthird");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        // Place cursor in "second", select a portion
        editor.line_buffer.set_insertion_point(8); // 's' of "second"
        editor.update_selection_anchor(true);
        for _ in 0..2 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::LineWise,
        });
        // X in visual mode should cut the entire line(s) covered by the selection
        assert_eq!(editor.get_buffer(), "first\nthird");
    }

    #[test]
    fn test_cut_selection_linewise_spanning_two_lines() {
        let mut editor = editor_with("first\nsecond\nthird");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        // Select from end of "first" to beginning of "second"
        editor.line_buffer.set_insertion_point(3); // in "first"
        editor.update_selection_anchor(true);
        for _ in 0..6 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::LineWise,
        });
        // Should cut both "first\n" and "second\n"
        assert_eq!(editor.get_buffer(), "third");
    }

    #[test]
    fn test_undo_delete_with_newline() {
        let mut editor = editor_with("This \n is a test");
        editor.line_buffer.set_insertion_point(0);
        for _ in 0..8 {
            editor.run_edit_command(&EditCommand::Delete);
        }
        assert_eq!(editor.get_buffer(), "s a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "is a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "\n is a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This \n is a test");
    }

    #[test]
    fn test_undo_delete_with_crlf() {
        // CLRF delete is a special case, since the first character of the
        // grapheme is \r rather than \n
        let mut editor = editor_with("This \r\n is a test");
        editor.line_buffer.set_insertion_point(0);
        for _ in 0..8 {
            editor.run_edit_command(&EditCommand::Delete);
        }
        assert_eq!(editor.get_buffer(), "s a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "is a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "\r\n is a test");
        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(editor.get_buffer(), "This \r\n is a test");
    }

    #[test]
    fn test_swap_cursor_and_anchor() {
        let mut editor = editor_with("This is some test content");
        editor.line_buffer.set_insertion_point(0);
        editor.update_selection_anchor(true);

        for _ in 0..3 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        assert_eq!(editor.line_buffer().selection_anchor(), Some(0));
        assert_eq!(editor.insertion_point(), 3);
        assert_eq!(editor.get_selection(), Some((0, 3)));

        editor.run_edit_command(&EditCommand::SwapCursorAndAnchor);
        assert_eq!(editor.line_buffer().selection_anchor(), Some(3));
        assert_eq!(editor.insertion_point(), 0);
        assert_eq!(editor.get_selection(), Some((0, 3)));

        editor.run_edit_command(&EditCommand::SwapCursorAndAnchor);
        assert_eq!(editor.line_buffer().selection_anchor(), Some(0));
        assert_eq!(editor.insertion_point(), 3);
        assert_eq!(editor.get_selection(), Some((0, 3)));
    }

    /// Drive a single block-caret grapheme motion from `start` in vi normal mode
    /// and return the resulting insertion point.
    #[cfg(test)]
    fn normal_mode_step(buf: &str, start: usize, cross: bool, cmd: &EditCommand) -> usize {
        let mut e = editor_with(buf);
        e.set_cross_line_cursor(cross);
        e.line_buffer.set_insertion_point(start);
        e.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        e.run_edit_command(cmd);
        e.insertion_point()
    }

    #[test]
    fn cross_line_cursor_on_crosses_newline() {
        let r = &EditCommand::MoveRight { select: false };
        let l = &EditCommand::MoveLeft { select: false };
        // "ab\ncd": l at end of line 1 ('b'=1) lands on line 2's first char ('c'=3);
        // h at line 2's start ('c'=3) lands on line 1's last char ('b'=1).
        assert_eq!(normal_mode_step("ab\ncd", 1, true, r), 3);
        assert_eq!(normal_mode_step("ab\ncd", 3, true, l), 1);
        // `\r\n` is one grapheme: crossing skips the whole terminator.
        // "ab\r\ncd": 'b'=1, 'c'=4.
        assert_eq!(normal_mode_step("ab\r\ncd", 1, true, r), 4);
        assert_eq!(normal_mode_step("ab\r\ncd", 4, true, l), 1);
    }

    #[test]
    fn cross_line_cursor_off_clamps_to_line() {
        let r = &EditCommand::MoveRight { select: false };
        let l = &EditCommand::MoveLeft { select: false };
        // Opt-out (vim default): the motion stops at the line edge instead of
        // crossing — `l` from 'b' does not reach line 2's 'c' (3), `h` from 'c'
        // does not reach line 1's 'b' (1).
        assert_ne!(normal_mode_step("ab\ncd", 1, false, r), 3);
        assert_ne!(normal_mode_step("ab\ncd", 3, false, l), 1);
    }

    #[test]
    fn append_at_buffer_end_appends_past_block_caret() {
        // Regression: accepting a history hint in vi normal mode must append
        // *after* the last char. The block caret rests on the last grapheme, so
        // a plain insert would split it ("abc" + "def" -> "abdefc").
        let mut editor = editor_with("abc");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.run_edit_command(&EditCommand::MoveToLineEnd { select: false });
        editor.prepare_append_at_buffer_end();
        editor.run_edit_command(&EditCommand::InsertString("def".into()));
        assert_eq!(editor.get_buffer(), "abcdef");
        // Multibyte last grapheme must not be split either.
        let mut editor = editor_with("caf\u{e9}");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.run_edit_command(&EditCommand::MoveToLineEnd { select: false });
        editor.prepare_append_at_buffer_end();
        editor.run_edit_command(&EditCommand::InsertString("X".into()));
        assert_eq!(editor.get_buffer(), "caf\u{e9}X");
    }

    #[test]
    fn cursor_at_buffer_end_holds_on_last_grapheme_in_normal_mode() {
        // Regression: in vi normal mode the resting cursor sits *on* the last
        // grapheme (OnGrapheme pulls the head back), so `caret()` is one inward
        // from `len`. "At buffer end" must still hold there, or a history hint
        // never completes in normal mode (it did before the cursor refactor).
        let mut editor = editor_with("abc");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.run_edit_command(&EditCommand::MoveToLineEnd { select: false });
        assert!(editor.is_cursor_at_buffer_end());
        // Multibyte: resting on `é` (a 2-byte grapheme) must report end too.
        let mut editor = editor_with("caf\u{e9}");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.run_edit_command(&EditCommand::MoveToLineEnd { select: false });
        assert!(editor.is_cursor_at_buffer_end());
        // Not at the end: resting on the first char of a multi-char buffer.
        let mut editor = editor_with("abc");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.run_edit_command(&EditCommand::MoveToLineStart { select: false });
        assert!(!editor.is_cursor_at_buffer_end());
        // An active selection reaching the end is NOT a clean end point: a hint
        // completing here would delete the selection. (vi visual extending to len.)
        let mut editor = editor_with("abc");
        editor.line_buffer.set_insertion_point(0);
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.update_selection_anchor(true);
        for _ in 0..3 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        assert!(!editor.is_cursor_at_buffer_end());
    }

    #[test]
    fn cursor_at_buffer_end_fails_on_a_bar_caret_selection() {
        // A bar caret rests as an empty point, so any non-empty cursor is a
        // real selection however narrow: a one-grapheme shift-selection covering
        // the last grapheme is not `multi_grapheme` and emacs is not a selection
        // mode, so shape and mode each miss it on their own. Completing a hint
        // here would collapse the cursor and drop the selection.
        for mode in [
            PromptEditMode::Emacs,
            PromptEditMode::Default,
            PromptEditMode::Vi(PromptViMode::Insert),
        ] {
            let mut editor = editor_with("abc");
            editor.set_edit_mode(mode.clone());
            editor.run_edit_command(&EditCommand::MoveToLineEnd { select: false });
            editor.run_edit_command(&EditCommand::MoveLeft { select: false });
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
            assert_eq!(editor.get_selection(), Some((2, 3)), "{mode:?}");
            assert!(!editor.is_cursor_at_buffer_end(), "{mode:?}");
        }
    }

    #[test]
    fn test_vi_normal_mode_inclusive_selection() {
        let mut editor = editor_with("This is some test content");
        editor.line_buffer.set_insertion_point(0);
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.update_selection_anchor(true);

        for _ in 0..3 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }
        assert_eq!(editor.line_buffer().selection_anchor(), Some(0));
        assert_eq!(editor.insertion_point(), 3);
        // In Vi normal mode, selection should be inclusive (include character at position 3)
        assert_eq!(editor.get_selection(), Some((0, 4)));
    }

    #[test]
    fn test_vi_normal_mode_inclusive_selection_backward() {
        let mut editor = editor_with("This is some test content");
        editor.line_buffer.set_insertion_point(4); // Start at position 4 ('i')
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.update_selection_anchor(true);

        for _ in 0..3 {
            editor.run_edit_command(&EditCommand::MoveLeft { select: true });
        }
        // Inclusivity is geometric now: the anchor flips onto the far edge of
        // its grapheme (4 → 5) so the char at 4 stays covered, instead of an
        // anchor-stays-at-4 + query-time `+1`. The selected span is unchanged.
        assert_eq!(editor.line_buffer().selection_anchor(), Some(5));
        assert_eq!(editor.insertion_point(), 1); // cursor at position 1 ('h')
                                                 // In Vi normal mode, selection should be inclusive from cursor to anchor+1
                                                 // So it should select from position 1 to 5 (inclusive of char at position 4)
        assert_eq!(editor.get_selection(), Some((1, 5)));
    }

    #[test]
    fn test_vi_normal_mode_cut_selection_backward() {
        let mut editor = editor_with("This is some test content");

        editor.line_buffer.set_insertion_point(4); // Start at position 4 (' ')
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));
        editor.update_selection_anchor(true);

        for _ in 0..3 {
            editor.run_edit_command(&EditCommand::MoveLeft { select: true });
        }

        // Should select "his " (from position 1 to 5, inclusive of char at position 4)
        assert_eq!(editor.get_selection(), Some((1, 5)));

        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::CharWise,
        });

        // After cutting, should have "Tis some test content" (removed "his ")
        assert_eq!(editor.get_buffer(), "Tis some test content");
        assert_eq!(editor.insertion_point(), 1); // cursor should be at start of cut
    }

    #[test]
    fn test_vi_visual_mode_c_command() {
        // Test the exact scenario: select in visual mode, then press 'c'
        let mut editor = editor_with("hello world");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));

        // Start at position 0, enter visual mode by selecting
        editor.line_buffer.set_insertion_point(0);
        editor.update_selection_anchor(true);

        // Move right 4 characters to select "hello" (from pos 0 to pos 4)
        for _ in 0..4 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }

        // In vi normal mode, this should be inclusive selection
        // So we should select "hello" (positions 0-4, inclusive of position 4)
        assert_eq!(editor.get_selection(), Some((0, 5))); // should include character at position 4

        // Now simulate pressing 'c' - this should cut the selection
        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::CharWise,
        });

        // Should have " world" left (removed "hello")
        assert_eq!(editor.get_buffer(), " world");
        assert_eq!(editor.insertion_point(), 0);
    }

    #[test]
    fn test_vi_normal_mode_c_command_with_selection() {
        // Test the exact issue: c command in vi normal mode with selection
        let mut editor = editor_with("hello world");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));

        // Start at position 0, create selection by moving cursor
        editor.line_buffer.set_insertion_point(0);
        editor.update_selection_anchor(true);

        // Move right to select "hello" (positions 0-4, should be inclusive of pos 4)
        for _ in 0..4 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }

        // In vi normal mode, selection should include character at cursor position
        assert_eq!(editor.get_selection(), Some((0, 5))); // inclusive selection

        // Now simulate pressing 'c' - this should cut the selection
        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::CharWise,
        });

        // Should have " world" left (removed "hello" including the 'o')
        assert_eq!(editor.get_buffer(), " world");
        assert_eq!(editor.insertion_point(), 0);
    }

    #[cfg(feature = "system_clipboard")]
    mod without_system_clipboard {
        use super::*;
        #[test]
        fn test_cut_selection_system() {
            let mut editor = with_local_system_clipboard(editor_with("This is a test!"), "");
            // Select the whole buffer backward: anchor at the end, head at the start.
            let end = editor.line_buffer.len();
            editor.line_buffer.set_cursor(Cursor::new(end, 0));
            editor.run_edit_command(&EditCommand::CutSelectionSystem);
            assert!(editor.line_buffer.get_buffer().is_empty());
        }
        #[test]
        fn test_copypaste_selection_system() {
            let s = "This is a test!";
            let mut editor = with_local_system_clipboard(editor_with(s), "");
            // The whole buffer, selected backward as in `test_cut_selection_system`.
            let end = editor.line_buffer.len();
            editor.line_buffer.set_cursor(Cursor::new(end, 0));
            editor.run_edit_command(&EditCommand::CopySelectionSystem);
            editor.run_edit_command(&EditCommand::PasteSystem);
            pretty_assertions::assert_eq!(editor.line_buffer.len(), s.len() * 2);
        }
    }

    /// [`EditCommand::OnSystemClipboard`] as vi's `"+` lowers it, checked
    /// against vim's register rules.
    #[cfg(feature = "system_clipboard")]
    mod system_register {
        use super::*;
        use pretty_assertions::assert_eq;

        /// Vi normal mode at the buffer start, with an empty clipboard.
        fn vi_editor(buffer: &str) -> Editor {
            let editor = super::vi_editor(buffer, PromptViMode::Normal);
            let mut editor = with_local_system_clipboard(editor, "");
            editor.move_to_position(0, false);
            editor.commit_cursor();
            editor
        }

        fn yank_line() -> EditCommand {
            EditCommand::Copy {
                target: MotionTarget::LineEdge(Direction::Forward),
                granularity: Granularity::LineWise,
            }
        }

        /// `"+yy`: vim's unnamed register follows the register that was
        /// written, so a plain `p` afterwards pastes the same line.
        #[test]
        fn a_yank_fills_the_clipboard_and_the_cut_buffer_alike() {
            let mut editor = vi_editor("foo\nbar");
            editor.cut_buffer.set("reg", Granularity::CharWise);

            run_on_system(&mut editor, yank_line());

            let yanked = editor.system_clipboard.get();
            assert!(yanked.0.starts_with("foo"));
            assert_eq!(yanked.1, Granularity::LineWise);
            assert_eq!(editor.cut_buffer.get(), yanked);
        }

        /// `"+p` reads the clipboard and leaves the unnamed register alone.
        #[test]
        fn a_paste_reads_the_clipboard_and_keeps_the_cut_buffer() {
            let mut editor = vi_editor("ab");
            editor.system_clipboard.set("XY", Granularity::CharWise);
            editor.cut_buffer.set("reg", Granularity::CharWise);

            run_on_system(&mut editor, EditCommand::PasteCutBufferAfter);

            assert_eq!(editor.get_buffer(), "aXYb");
            assert_eq!(editor.cut_buffer.get().0, "reg");
            assert_eq!(editor.system_clipboard.get().0, "XY");
        }

        /// `"+yy` then `"+p`: the linewise type survives the round trip, as it
        /// does in vim while it still owns the selection.
        #[test]
        fn a_yanked_line_pastes_back_as_a_line() {
            let mut editor = vi_editor("foo\nbar");

            run_on_system(&mut editor, yank_line());
            run_on_system(&mut editor, EditCommand::PasteCutBufferAfter);

            assert_eq!(editor.get_buffer(), "foo\nfoo\nbar");
        }

        /// A command that cuts nothing must not wipe either register.
        #[rstest]
        #[case::a_motion(EditCommand::MoveRight { select: false })]
        #[case::a_cut_with_nothing_to_cut(EditCommand::CutFromLineStart)]
        fn a_command_that_cuts_nothing_leaves_both_alone(#[case] command: EditCommand) {
            let mut editor = vi_editor("ab");
            editor.system_clipboard.set("keep", Granularity::CharWise);
            editor.cut_buffer.set("reg", Granularity::CharWise);

            run_on_system(&mut editor, command);

            assert_eq!(editor.system_clipboard.get().0, "keep");
            assert_eq!(editor.cut_buffer.get().0, "reg");
        }

        /// Visual `"+y`: the wrapper must leave the selection for the yank.
        #[test]
        fn the_wrapped_command_still_sees_the_selection() {
            let mut editor = vi_editor("foo bar");
            editor.line_buffer.set_cursor(Cursor::new(4, 7));

            run_on_system(&mut editor, EditCommand::CopySelection);

            assert_eq!(editor.system_clipboard.get().0, "bar");
        }

        /// A doubled wrapper still reads the clipboard: swapping the two
        /// buffers twice would hand the paste the cut buffer back.
        #[test]
        fn a_doubled_wrapper_reads_the_clipboard_once() {
            let mut editor = vi_editor("ab");
            editor.system_clipboard.set("XY", Granularity::CharWise);
            editor.cut_buffer.set("reg", Granularity::CharWise);

            run_on_system(
                &mut editor,
                EditCommand::OnSystemClipboard(Box::new(EditCommand::PasteCutBufferAfter)),
            );

            assert_eq!(editor.get_buffer(), "aXYb");
        }

        /// Visual `"+p` and `"+P` with nothing on the clipboard, which is
        /// also how an unreadable clipboard reads: vim refuses the paste
        /// (E353) instead of deleting the selection it would have replaced.
        #[rstest]
        #[case::after(EditCommand::PasteCutBufferAfter)]
        #[case::before(EditCommand::PasteCutBufferBefore)]
        fn a_paste_of_an_empty_clipboard_keeps_the_selected_text(#[case] paste: EditCommand) {
            let mut editor = vi_editor("foo bar");
            editor.line_buffer.set_cursor(Cursor::new(4, 7));
            editor.cut_buffer.set("reg", Granularity::CharWise);

            run_on_system(&mut editor, paste);

            assert_eq!(editor.get_buffer(), "foo bar");
            assert_eq!(editor.cut_buffer.get().0, "reg");
        }

        /// Another program may have put `\r\n` or a lone `\r` on the
        /// clipboard. `"+p` and `"+P` take them as `\n`, like helix `Space p`
        /// and a bracketed paste.
        #[rstest]
        #[case::after(EditCommand::PasteCutBufferAfter, "aX\nY\nZb")]
        #[case::before(EditCommand::PasteCutBufferBefore, "X\nY\nZab")]
        fn a_paste_normalises_the_line_endings_of_the_clipboard(
            #[case] paste: EditCommand,
            #[case] expected: &str,
        ) {
            let mut editor = vi_editor("ab");
            editor
                .system_clipboard
                .set("X\r\nY\rZ", Granularity::CharWise);

            run_on_system(&mut editor, paste);

            assert_eq!(editor.get_buffer(), expected);
            // The clipboard itself is not rewritten.
            assert_eq!(editor.system_clipboard.get().0, "X\r\nY\rZ");
        }

        /// A line copied in another program arrives without a type. Vim
        /// takes text that ends in a line ending as lines, so `"+p` puts it
        /// below the current line and `"+P` above it.
        #[rstest]
        #[case::after(EditCommand::PasteCutBufferAfter, "ab\nX\ncd")]
        #[case::before(EditCommand::PasteCutBufferBefore, "X\nab\ncd")]
        #[case::crlf(EditCommand::PasteCutBufferAfter, "ab\nX\ncd")]
        fn a_paste_of_foreign_text_ending_in_a_line_ending_is_linewise(
            #[case] paste: EditCommand,
            #[case] expected: &str,
        ) {
            let mut editor = vi_editor("ab\ncd");
            editor.system_clipboard.set("X\r\n", Granularity::CharWise);

            run_on_system(&mut editor, paste);

            assert_eq!(editor.get_buffer(), expected);
        }

        /// Visual `"+p`: the paste that replaces a selection.
        #[test]
        fn a_paste_over_a_selection_normalises_line_endings() {
            let mut editor = vi_editor("foo bar");
            editor.line_buffer.set_cursor(Cursor::new(4, 7));
            editor.system_clipboard.set("X\r\nY", Granularity::CharWise);

            run_on_system(&mut editor, EditCommand::PasteCutBufferAfter);

            assert_eq!(editor.get_buffer(), "foo X\nY");
        }

        /// The plain cut buffer only ever holds text cut from the buffer, and
        /// a round trip must hand it back unchanged.
        #[test]
        fn a_plain_paste_keeps_the_line_endings_of_the_cut_buffer() {
            let mut editor = vi_editor("ab");
            editor.cut_buffer.set("X\r\nY", Granularity::CharWise);

            editor.run_edit_command(&EditCommand::PasteCutBufferAfter);

            assert_eq!(editor.get_buffer(), "aX\r\nYb");
        }

        /// `Ctrl-Shift-v` refuses an empty clipboard the way `"+P` does.
        #[test]
        fn paste_system_of_an_empty_clipboard_keeps_the_selected_text() {
            let mut editor = vi_editor("foo bar");
            editor.line_buffer.set_cursor(Cursor::new(4, 7));

            editor.run_edit_command(&EditCommand::PasteSystem);

            assert_eq!(editor.get_buffer(), "foo bar");
        }

        /// `"+yy` marks the clipboard linewise for `"+p`. `Ctrl-Shift-v` is
        /// the paste of the insert modes and puts text where the caret is,
        /// not on a line above it.
        #[test]
        fn paste_system_after_a_yanked_line_pastes_at_the_caret() {
            let mut editor = vi_editor("foo\nbar");
            run_on_system(&mut editor, yank_line());
            let yanked = editor.system_clipboard.get().0;
            editor.line_buffer.set_cursor(Cursor::point(5));

            editor.run_edit_command(&EditCommand::PasteSystem);

            assert_eq!(editor.get_buffer(), format!("foo\nb{yanked}ar"));
        }

        #[test]
        fn paste_system_normalises_the_line_endings_of_the_clipboard() {
            let mut editor = vi_editor("ab");
            editor
                .system_clipboard
                .set("X\r\nY\rZ", Granularity::CharWise);
            editor.line_buffer.set_cursor(Cursor::point(1));

            editor.run_edit_command(&EditCommand::PasteSystem);

            assert_eq!(editor.get_buffer(), "aX\nY\nZb");
        }
    }

    /// The `"+` register typed as key events: [`Vi`] lowers each key and the
    /// editor runs what comes out, the way the engine does between two paints.
    #[cfg(feature = "system_clipboard")]
    mod typed_system_register {
        use super::*;
        use crate::{EditMode, ReedlineEvent, ReedlineRawEvent, Vi};
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use pretty_assertions::assert_eq;

        struct Typed {
            vi: Vi,
            editor: Editor,
        }

        impl Typed {
            /// Vi normal mode at the start of `buffer`, with `clipboard` on a
            /// stand-in for the system clipboard.
            fn new(buffer: &str, clipboard: &str) -> Self {
                let editor = with_local_system_clipboard(editor_with(buffer), clipboard);
                let mut typed = Self {
                    vi: Vi::default(),
                    editor,
                };
                typed.esc();
                typed.editor.move_to_position(0, false);
                typed.editor.commit_cursor();
                typed
            }

            fn press(&mut self, code: KeyCode, modifiers: KeyModifiers) {
                let raw =
                    ReedlineRawEvent::try_from(Event::Key(KeyEvent::new(code, modifiers))).unwrap();
                let event = self.vi.parse_event(raw);
                self.editor.sync_edit_mode(self.vi.edit_mode());
                self.run(event);
                self.editor.set_edit_mode(self.vi.edit_mode());
            }

            /// Type `keys` one character at a time, an uppercase letter with
            /// `Shift` held as a terminal reports it.
            fn keys(&mut self, keys: &str) {
                for c in keys.chars() {
                    let modifiers = if c.is_ascii_uppercase() {
                        KeyModifiers::SHIFT
                    } else {
                        KeyModifiers::NONE
                    };
                    self.press(KeyCode::Char(c), modifiers);
                }
            }

            fn esc(&mut self) {
                self.press(KeyCode::Esc, KeyModifiers::NONE);
            }

            /// The part of the engine's event handling these tests need.
            fn run(&mut self, event: ReedlineEvent) {
                match event {
                    ReedlineEvent::Edit(commands) => {
                        for command in &commands {
                            self.editor.run_edit_command(command);
                        }
                    }
                    ReedlineEvent::Multiple(events) => {
                        for event in events {
                            self.run(event);
                        }
                    }
                    ReedlineEvent::Repeat { count, event } => {
                        (0..count).for_each(|_| self.run(*event.clone()));
                    }
                    ReedlineEvent::Esc => self.editor.clear_selection(),
                    _ => {}
                }
            }

            fn mode(&self) -> PromptEditMode {
                self.vi.edit_mode()
            }

            fn clipboard(&mut self) -> String {
                self.editor.system_clipboard.get().0
            }

            fn cut_buffer(&mut self) -> String {
                self.editor.cut_buffer.get().0
            }
        }

        const NORMAL: PromptEditMode = PromptEditMode::Vi(PromptViMode::Normal);
        const VISUAL: PromptEditMode = PromptEditMode::Vi(PromptViMode::Visual);

        /// `foo bar` with `bar` selected in visual mode.
        fn bar_selected(clipboard: &str) -> Typed {
            let mut typed = Typed::new("foo bar", clipboard);
            typed.keys("wve");
            assert_eq!(typed.mode(), VISUAL);
            assert_eq!(typed.editor.get_selection(), Some((4, 7)));
            typed
        }

        #[rstest]
        #[case::plus("\"+y")]
        #[case::star("\"*y")]
        fn a_visual_yank_copies_the_selection_to_the_clipboard(#[case] keys: &str) {
            let mut typed = bar_selected("old");

            typed.keys(keys);

            assert_eq!(typed.clipboard(), "bar");
            assert_eq!(typed.cut_buffer(), "bar");
            assert_eq!(typed.editor.get_buffer(), "foo bar");
            assert_eq!(typed.mode(), NORMAL);
        }

        #[rstest]
        #[case::d("\"+d")]
        #[case::x("\"+x")]
        fn a_visual_delete_cuts_the_selection_to_the_clipboard(#[case] keys: &str) {
            let mut typed = bar_selected("old");

            typed.keys(keys);

            assert_eq!(typed.clipboard(), "bar");
            assert_eq!(typed.cut_buffer(), "bar");
            assert_eq!(typed.editor.get_buffer(), "foo ");
            assert_eq!(typed.mode(), NORMAL);
        }

        #[rstest]
        #[case::after("\"+p")]
        #[case::before("\"+P")]
        #[case::star("\"*p")]
        fn a_visual_paste_replaces_the_selection_by_the_clipboard(#[case] keys: &str) {
            let mut typed = bar_selected("X\r\nY");
            typed.editor.cut_buffer.set("reg", Granularity::CharWise);

            typed.keys(keys);

            assert_eq!(typed.editor.get_buffer(), "foo X\nY");
            assert_eq!(typed.clipboard(), "X\r\nY");
            assert_eq!(typed.cut_buffer(), "reg");
        }

        #[rstest]
        #[case::after("\"+p")]
        #[case::before("\"+P")]
        fn a_visual_paste_of_an_empty_clipboard_keeps_the_selected_text(#[case] keys: &str) {
            let mut typed = bar_selected("");

            typed.keys(keys);

            assert_eq!(typed.editor.get_buffer(), "foo bar");
        }

        /// `Esc` after `"` or `"+` drops the prefix: the next key is a plain
        /// command on the cut buffer, not a register name or a clipboard cut.
        #[rstest]
        #[case::after_the_quote("\"")]
        #[case::after_the_register("\"+")]
        #[case::after_a_count_and_the_register("2\"+")]
        fn esc_drops_a_half_typed_register(#[case] prefix: &str) {
            let mut typed = Typed::new("+abc", "keep");

            typed.keys(prefix);
            typed.esc();
            typed.keys("x");

            assert_eq!(typed.editor.get_buffer(), "abc");
            assert_eq!(typed.cut_buffer(), "+");
            assert_eq!(typed.clipboard(), "keep");
            assert_eq!(typed.mode(), NORMAL);
        }

        /// A count makes one cut of the whole counted text, as in vim, rather
        /// than a run of cuts that each replace the clipboard.
        #[rstest]
        #[case::count_after_the_prefix("abcdef", "\"+3x", "abc", "def")]
        #[case::count_before_the_prefix("abcdef", "3\"+x", "abc", "def")]
        #[case::count_on_both_sides("abcdef", "2\"+2x", "abcd", "ef")]
        #[case::words("one two three four", "\"+3dw", "one two three ", "four")]
        #[case::words_counted_first("one two three four", "3\"+dw", "one two three ", "four")]
        #[case::words_counted_on_the_motion(
            "one two three four",
            "\"+d3w",
            "one two three ",
            "four"
        )]
        #[case::chars_to_the_left("abcdef", "$\"+3X", "cde", "abf")]
        #[case::words_to_the_left("ab cd ef", "$\"+2db", "cd e", "ab f")]
        #[case::lines("a\nb\nc", "\"+2dd", "a\nb\n", "c")]
        #[case::a_change("one two three four", "\"+2cw", "one two", " three four")]
        fn a_counted_cut_puts_all_of_it_on_the_clipboard(
            #[case] buffer: &str,
            #[case] keys: &str,
            #[case] clipboard: &str,
            #[case] rest: &str,
        ) {
            let mut typed = Typed::new(buffer, "old");

            typed.keys(keys);

            assert_eq!(typed.clipboard(), clipboard);
            assert_eq!(typed.cut_buffer(), clipboard);
            assert_eq!(typed.editor.get_buffer(), rest);
        }

        /// The last line of the buffer has no terminator, and the cut stays
        /// linewise all the same.
        #[test]
        fn counted_lines_are_cut_as_lines_up_to_the_last_one() {
            let mut typed = Typed::new("a\nb\nc", "old");
            typed.editor.move_to_position(2, false);
            typed.editor.commit_cursor();

            typed.keys("\"+2dd");

            assert_eq!(
                typed.editor.system_clipboard.get(),
                ("b\nc".to_string(), Granularity::LineWise)
            );
            assert_eq!(typed.editor.get_buffer(), "a");

            typed.keys("\"+p");
            assert_eq!(typed.editor.get_buffer(), "a\nb\nc");
        }

        #[rstest]
        #[case::to_a_found_char("a b c b d", 0, "\"+2dfb", "a b c b", " d")]
        #[case::back_to_a_found_char("a b c b d", 8, "\"+2dFb", "b c b ", "a d")]
        fn a_counted_find_is_one_cut(
            #[case] buffer: &str,
            #[case] at: usize,
            #[case] keys: &str,
            #[case] clipboard: &str,
            #[case] rest: &str,
        ) {
            let mut typed = Typed::new(buffer, "old");
            typed.editor.move_to_position(at, false);
            typed.editor.commit_cursor();

            typed.keys(keys);

            assert_eq!(typed.clipboard(), clipboard);
            assert_eq!(typed.editor.get_buffer(), rest);
        }

        /// The count is one cut, two sequences are two: the second replaces
        /// what the first put on the clipboard.
        #[test]
        fn a_second_sequence_replaces_the_clipboard() {
            let mut typed = Typed::new("abcdef", "old");

            typed.keys("\"+x\"+x");

            assert_eq!(typed.clipboard(), "b");
            assert_eq!(typed.editor.get_buffer(), "cdef");
        }

        #[test]
        fn dot_repeats_a_counted_cut_as_one_cut() {
            let mut typed = Typed::new("abcdef", "old");

            typed.keys("\"+3x.");

            assert_eq!(typed.clipboard(), "def");
            assert_eq!(typed.editor.get_buffer(), "");
        }

        #[test]
        fn a_counted_paste_reads_the_clipboard_every_time() {
            let mut typed = Typed::new("ab", "XY");
            typed.editor.cut_buffer.set("reg", Granularity::CharWise);

            typed.keys("\"+3p");

            assert_eq!(typed.editor.get_buffer(), "aXYbXYXY");
            assert_eq!(typed.clipboard(), "XY");
            assert_eq!(typed.cut_buffer(), "reg");
        }

        #[test]
        fn a_counted_yank_takes_all_the_lines() {
            let mut typed = Typed::new("a\nb\nc", "old");

            typed.keys("\"+2yy");

            assert_eq!(typed.clipboard(), "a\nb\n");
            assert_eq!(typed.editor.get_buffer(), "a\nb\nc");
        }
    }

    /// Counted vi cuts typed as key events, on the plain cut buffer.
    mod typed_counted_cut {
        use super::*;
        use crate::{EditMode, ReedlineEvent, ReedlineRawEvent, Vi};
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use pretty_assertions::assert_eq;

        fn run(editor: &mut Editor, event: ReedlineEvent) {
            match event {
                ReedlineEvent::Edit(commands) => commands.iter().for_each(|command| {
                    editor.run_edit_command(command);
                }),
                ReedlineEvent::Multiple(events) => events.into_iter().for_each(|e| run(editor, e)),
                ReedlineEvent::Repeat { count, event } => {
                    (0..count).for_each(|_| run(editor, *event.clone()));
                }
                _ => {}
            }
        }

        /// Type `keys` in vi normal mode at the start of `buffer`.
        fn typed(buffer: &str, keys: &str) -> Editor {
            typed_at(buffer, 0, keys)
        }

        fn typed_at(buffer: &str, at: usize, keys: &str) -> Editor {
            let mut editor = vi_editor(buffer, PromptViMode::Normal);
            editor.cut_buffer.set("reg", Granularity::CharWise);
            let mut vi = Vi::default();
            for code in std::iter::once(KeyCode::Esc).chain(keys.chars().map(KeyCode::Char)) {
                let modifiers = match code {
                    KeyCode::Char('A'..='Z') => KeyModifiers::SHIFT,
                    _ => KeyModifiers::NONE,
                };
                let key = Event::Key(KeyEvent::new(code, modifiers));
                let event = vi.parse_event(ReedlineRawEvent::try_from(key).unwrap());
                editor.sync_edit_mode(vi.edit_mode());
                run(&mut editor, event);
                editor.set_edit_mode(vi.edit_mode());
                // `Esc` steps left.
                if code == KeyCode::Esc {
                    editor.move_to_position(at, false);
                }
            }
            editor
        }

        #[rstest]
        #[case::chars("abcdef", "3x", "abc", "def")]
        #[case::chars_to_the_left("abcdef", "$3X", "cde", "abf")]
        #[case::words("one two three four", "3dw", "one two three ", "four")]
        #[case::text_objects("one two three", "2daw", "one two ", "three")]
        #[case::a_change("one two three", "2cw", "one two", " three")]
        #[case::dot_cuts_the_count_again("a b c d e", "2dw.", "c d ", "e")]
        #[case::undo_takes_back_all_of_it("a b c d", "3dwu", "a b c ", "a b c d")]
        #[case::nothing_to_cut("abc", "3X", "reg", "abc")]
        fn the_cut_buffer_holds_all_of_it(
            #[case] buffer: &str,
            #[case] keys: &str,
            #[case] cut: &str,
            #[case] rest: &str,
        ) {
            let mut editor = typed(buffer, keys);

            assert_eq!(editor.cut_buffer.get().0, cut);
            assert_eq!(editor.get_buffer(), rest);
        }

        /// Results of vim from the cursor on byte `at`, but for the two cases on
        /// an empty line, where vim does nothing. A command run
        /// once per count got these wrong: the caret steps back at the line
        /// end, so the next run took text in front of it, and a yank took the
        /// same text again.
        #[rstest]
        #[case::chars_at_the_line_end("foo bar", 6, "3x", "r", "foo ba")]
        #[case::chars_stay_on_the_line("ab\ncd", 1, "3x", "b", "a\ncd")]
        #[case::right_at_the_line_end("foo bar", 5, "4dl", "reg", "foo b")]
        #[case::word_ends("foo bar", 4, "2de", "bar", "foo ")]
        #[case::words("foo bar", 5, "d2w", "ar", "foo b")]
        #[case::yanked_words("one two three", 0, "y2w", "one two ", "one two three")]
        #[case::yanked_words_back("one two three", 8, "y2b", "one two ", "one two three")]
        #[case::yanked_chars("abcd", 1, "y2l", "bc", "abcd")]
        #[case::yanked_lines("a\nb\nc", 0, "2yy", "a\nb\n", "a\nb\nc")]
        #[case::lines_down("a\nb\nc\nd", 0, "d2j", "a\nb\nc\n", "d")]
        #[case::changed_lines("a\nb\nc", 0, "2cc", "a\nb", "\nc")]
        #[case::to_a_line_end("ab\ncd\nef", 1, "d2$", "b\ncd", "a\nef")]
        #[case::rest_of_the_line("ab cd", 4, "2D", "d", "ab c")]
        #[case::till_the_second("1a2a3", 0, "d2ta", "1a2", "a3")]
        #[case::to_a_line_number("a\nb\nc\nd", 0, "d3gg", "a\nb\nc\n", "d")]
        #[case::back_to_a_line_number("ab\ncd\nef", 6, "2dG", "cd\nef", "ab")]
        #[case::left_from_an_empty_line("a\n\nb", 2, "2dh", "reg", "a\nb")]
        #[case::chars_on_an_empty_line("\nabc", 0, "3x", "\n", "abc")]
        #[case::found_on_another_line("foo bar\n  baz", 12, "2dTa", "reg", "foo bar\n  baz")]
        #[case::too_few_to_find("1a23", 0, "d2fa", "reg", "1a23")]
        fn a_count_goes_into_the_motion(
            #[case] buffer: &str,
            #[case] at: usize,
            #[case] keys: &str,
            #[case] register: &str,
            #[case] rest: &str,
        ) {
            let mut editor = typed_at(buffer, at, keys);

            assert_eq!(editor.cut_buffer.get().0, register);
            assert_eq!(editor.get_buffer(), rest);
        }

        #[rstest]
        #[case::words("one two three four", "3dwP")]
        #[case::lines("a\nb\nc", "2ddP")]
        fn a_paste_puts_it_back(#[case] buffer: &str, #[case] keys: &str) {
            assert_eq!(typed(buffer, keys).get_buffer(), buffer);
        }
    }

    /// End-to-end Vi `ge` / `gE` motions, operators, counts, and visual mode.
    mod vi_ge_motions {
        use super::*;
        use crate::{EditMode, ReedlineEvent, ReedlineRawEvent, Vi};
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use pretty_assertions::assert_eq;

        struct Harness {
            editor: Editor,
            vi: Vi,
        }

        impl Harness {
            fn new(buffer: &str, at: usize) -> Self {
                let mut editor = vi_editor(buffer, PromptViMode::Normal);
                editor.move_to_position(at, false);
                editor.commit_cursor();
                editor.cut_buffer.set("reg", Granularity::CharWise);
                let mut vi = Vi::default();
                vi.handle_mode_specific_event(ReedlineEvent::SwitchMode(PromptEditMode::Vi(
                    PromptViMode::Normal,
                )));
                Self { editor, vi }
            }

            fn press(&mut self, code: KeyCode, modifiers: KeyModifiers) {
                let key = Event::Key(KeyEvent::new(code, modifiers));
                let event = self
                    .vi
                    .parse_event(ReedlineRawEvent::try_from(key).unwrap());
                self.editor.sync_edit_mode(self.vi.edit_mode());
                self.run(event);
                self.editor.set_edit_mode(self.vi.edit_mode());
            }

            fn keys(&mut self, keys: &str) {
                for c in keys.chars() {
                    let modifiers = if c.is_ascii_uppercase() {
                        KeyModifiers::SHIFT
                    } else {
                        KeyModifiers::NONE
                    };
                    self.press(KeyCode::Char(c), modifiers);
                }
            }

            fn run(&mut self, event: ReedlineEvent) {
                match event {
                    ReedlineEvent::Edit(commands) => {
                        for command in &commands {
                            self.editor.run_edit_command(command);
                        }
                    }
                    ReedlineEvent::Multiple(events) => {
                        for event in events {
                            self.run(event);
                        }
                    }
                    ReedlineEvent::Repeat { count, event } => {
                        (0..count).for_each(|_| self.run(*event.clone()));
                    }
                    ReedlineEvent::Esc => self.editor.clear_selection(),
                    _ => {}
                }
            }
        }

        #[rstest]
        #[case::word_end("foo bar baz", 10, "ge", 6)]
        #[case::word_start("foo bar baz", 8, "ge", 6)]
        #[case::space_between("foo bar baz", 7, "ge", 6)]
        #[case::first_word("foo bar baz", 2, "ge", 0)]
        #[case::at_zero("foo bar baz", 0, "ge", 0)]
        #[case::counted_2ge("foo bar baz", 10, "2ge", 2)]
        #[case::counted_3ge("foo bar baz", 10, "3ge", 0)]
        #[case::dots_step_by_step("a.b.c", 4, "ge", 3)]
        #[case::dots_2ge("a.b.c", 4, "2ge", 2)]
        #[case::dots_big_word("a.b.c", 4, "gE", 0)]
        #[case::ellipsis_word("foo...bar", 8, "ge", 5)]
        #[case::ellipsis_2ge("foo...bar", 8, "2ge", 2)]
        #[case::ellipsis_big_word("foo...bar baz", 12, "gE", 8)]
        #[case::ellipsis_2g_big_e("foo...bar baz", 12, "2gE", 0)]
        #[case::leading_whitespace("   foo   bar   ", 14, "ge", 11)]
        #[case::leading_whitespace_first_word("   foo   bar   ", 5, "ge", 0)]
        #[case::multiline_lf("foo\nbar", 6, "ge", 2)]
        #[case::multiline_crlf("foo\r\nbar", 5, "ge", 2)]
        #[case::multibyte_utf8("café bar", 8, "ge", 3)]
        #[case::cjk("你好 世界", 10, "ge", 3)]
        fn normal_mode_ge_and_big_ge_move_cursor(
            #[case] buf: &str,
            #[case] at: usize,
            #[case] keys: &str,
            #[case] expected_pos: usize,
        ) {
            let mut h = Harness::new(buf, at);
            h.keys(keys);
            assert_eq!(h.editor.insertion_point(), expected_pos);
            assert_eq!(h.editor.get_buffer(), buf);
        }

        #[rstest]
        // Single `dge` across word boundaries, whitespace, and start of buffer.
        #[case::dge_word_end("foo bar", 6, "dge", "fo", 1, "o bar")]
        #[case::dge_mid_word("foo bar", 5, "dge", "for", 2, "o ba")]
        #[case::dge_word_start("foo bar", 4, "dge", "foar", 2, "o b")]
        #[case::dge_on_space("foo bar", 3, "dge", "fobar", 2, "o ")]
        #[case::dge_first_word_end("foo bar", 2, "dge", " bar", 0, "foo")]
        #[case::dge_first_word_second_char("foo bar", 1, "dge", "o bar", 0, "fo")]
        #[case::dge_at_zero_is_noop("foo bar", 0, "dge", "foo bar", 0, "reg")]
        #[case::dge_leading_spaces("   foo", 5, "dge", "", 0, "   foo")]
        #[case::dge_leading_spaces_first_char("   foo", 3, "dge", "oo", 0, "   f")]
        #[case::dge_leading_spaces_on_space("   foo", 1, "dge", " foo", 0, "  ")]
        #[case::dge_leading_spaces_at_zero("   foo", 0, "dge", "   foo", 0, "reg")]
        // Punctuation and big WORD (`dgE`).
        #[case::dge_dots("a.b.c", 4, "dge", "a.b", 2, ".c")]
        #[case::dge_2_dots("a.b.c", 4, "2dge", "a.", 1, "b.c")]
        #[case::dg_big_e_dots("a.b.c", 4, "dgE", "", 0, "a.b.c")]
        #[case::dg_big_e_mixed("foo.bar baz", 9, "dgE", "foo.baz", 6, "r ba")]
        #[case::dge_ellipsis("foo...bar", 8, "dge", "foo..", 4, ".bar")]
        // Counted `dge` (`2dge`, `d2ge`, `3dge`) must not eat chars past origin.
        #[case::two_dge_at_end("foo bar baz", 10, "2dge", "fo", 1, "o bar baz")]
        #[case::d_two_ge_at_end("foo bar baz", 10, "d2ge", "fo", 1, "o bar baz")]
        #[case::two_dge_word_start("foo bar baz", 8, "2dge", "foaz", 2, "o bar b")]
        #[case::d_two_ge_word_start("foo bar baz", 8, "d2ge", "foaz", 2, "o bar b")]
        #[case::two_dge_mid_word("foo bar baz", 9, "2dge", "foz", 2, "o bar ba")]
        #[case::two_dge_on_space("foo bar baz", 7, "2dge", "fobaz", 2, "o bar ")]
        #[case::three_dge_to_start("foo bar baz", 10, "3dge", "", 0, "foo bar baz")]
        #[case::two_dge_at_zero_is_noop("foo bar baz", 0, "2dge", "foo bar baz", 0, "reg")]
        // Multiline and empty interior line.
        #[case::dge_multiline_start("foo\nbar", 4, "dge", "foar", 2, "o\nb")]
        #[case::dge_multiline_mid("foo\nbar", 5, "dge", "for", 2, "o\nba")]
        #[case::dge_empty_line_keeps_own_newline("foo\n\nbar", 4, "dge", "fo\nbar", 1, "o\n")]
        // Multi-byte UTF-8.
        #[case::dge_multibyte("café bar", 6, "dge", "cafar", 3, "é b")]
        #[case::dge_multibyte_origin("foo café", 7, "dge", "fo", 1, "o café")]
        fn dge_and_dg_big_e_delete_inclusively(
            #[case] buf: &str,
            #[case] at: usize,
            #[case] keys: &str,
            #[case] expected_buf: &str,
            #[case] expected_pos: usize,
            #[case] expected_reg: &str,
        ) {
            let mut h = Harness::new(buf, at);
            h.keys(keys);
            assert_eq!(h.editor.get_buffer(), expected_buf);
            assert_eq!(h.editor.insertion_point(), expected_pos);
            assert_eq!(h.editor.cut_buffer.get().0, expected_reg);
            assert_eq!(h.vi.edit_mode(), PromptEditMode::Vi(PromptViMode::Normal));
        }

        #[rstest]
        #[case::cge_mid_word("foo bar", 5, "cgeX", "foXr", 3, "o ba")]
        #[case::cge_word_end("foo bar", 6, "cgeX", "foX", 3, "o bar")]
        #[case::cge_multiline("foo\nbar", 5, "cgeX", "foXr", 3, "o\nba")]
        #[case::cg_big_e("foo.bar baz", 9, "cgEX", "foo.baXz", 7, "r ba")]
        #[case::two_cge("foo bar baz", 10, "2cgeX", "foX", 3, "o bar baz")]
        #[case::c_two_ge("foo bar baz", 10, "c2geX", "foX", 3, "o bar baz")]
        #[case::two_cge_mid_word("foo bar baz", 9, "2cgeX", "foXz", 3, "o bar ba")]
        #[case::cge_at_zero_is_noop("foo bar", 0, "cge", "foo bar", 0, "reg")]
        #[case::two_cge_at_zero_is_noop("foo bar", 0, "2cge", "foo bar", 0, "reg")]
        fn cge_and_cg_big_e_change_inclusively_and_enter_insert(
            #[case] buf: &str,
            #[case] at: usize,
            #[case] keys: &str,
            #[case] expected_buf: &str,
            #[case] expected_pos: usize,
            #[case] expected_reg: &str,
        ) {
            let mut h = Harness::new(buf, at);
            h.keys(keys);
            assert_eq!(h.editor.get_buffer(), expected_buf);
            assert_eq!(h.editor.insertion_point(), expected_pos);
            assert_eq!(h.editor.cut_buffer.get().0, expected_reg);
            assert_eq!(h.vi.edit_mode(), PromptEditMode::Vi(PromptViMode::Insert));
        }

        #[rstest]
        #[case::yge_mid_word("foo bar", 5, "yge", "o ba")]
        #[case::yge_word_end("foo bar", 6, "yge", "o bar")]
        #[case::yge_at_zero_keeps_register("foo bar", 0, "yge", "reg")]
        #[case::yg_big_e("foo.bar baz", 9, "ygE", "r ba")]
        #[case::two_yge("foo bar baz", 10, "2yge", "o bar baz")]
        #[case::y_two_ge("foo bar baz", 10, "y2ge", "o bar baz")]
        #[case::two_yge_mid_word("foo bar baz", 9, "2yge", "o bar ba")]
        #[case::two_yge_at_zero_keeps_register("foo bar baz", 0, "2yge", "reg")]
        #[case::three_yge_clamps_to_start("foo bar baz", 10, "3yge", "foo bar baz")]
        #[case::two_yg_big_e("a.b c.d e.f", 10, "2ygE", "b c.d e.f")]
        #[case::y_two_g_big_e("a.b c.d e.f", 10, "y2gE", "b c.d e.f")]
        #[case::two_y_two_ge("0 a b c d e", 10, "2y2ge", "a b c d e")]
        fn yge_and_yg_big_e_yank_inclusively(
            #[case] buf: &str,
            #[case] at: usize,
            #[case] keys: &str,
            #[case] expected_reg: &str,
        ) {
            let mut h = Harness::new(buf, at);
            h.keys(keys);
            assert_eq!(h.editor.get_buffer(), buf);
            assert_eq!(h.editor.insertion_point(), at);
            assert_eq!(h.editor.cut_buffer.get().0, expected_reg);
            assert_eq!(h.vi.edit_mode(), PromptEditMode::Vi(PromptViMode::Normal));
        }

        #[rstest]
        // Inside: the lines up to a blank one, from any of them.
        #[case::dip("x\n\na\nb\n\nc", 5, "dip", "x\n\n\nc", "a\nb\n")]
        #[case::dip_only_paragraph("a\nb", 0, "dip", "", "a\nb")]
        #[case::dip_last("x\n\na\nb", 3, "dip", "x\n", "a\nb")]
        #[case::dip_on_blank_lines("a\n\n \t\nb", 2, "dip", "a\nb", "\n \t\n")]
        #[case::dip_whitespace_line_separates("a\n  \nb", 0, "dip", "  \nb", "a\n")]
        #[case::dip_crlf("a\r\nb\r\n\r\nc", 0, "dip", "\r\nc", "a\r\nb\r\n")]
        // Around: the blank lines after it too, or before it if none follow.
        #[case::dap("x\n\na\nb\n\nc", 3, "dap", "x\n\nc", "a\nb\n\n")]
        #[case::dap_last("x\n\na\nb", 3, "dap", "x", "\na\nb")]
        #[case::dap_only_paragraph("a\nb", 0, "dap", "", "a\nb")]
        #[case::dap_on_blank_line("x\n\na\nb\n\nc", 2, "dap", "x\n\nc", "\na\nb\n")]
        #[case::dap_on_blank_lines_at_the_end("a\n\n\n", 3, "dap", "a\n\n\n", "reg")]
        // A run of blank lines counts as one object inside.
        #[case::counted_dip("a\n\nb\n\nc", 0, "2dip", "b\n\nc", "a\n\n")]
        #[case::counted_dap("a\n\nb\n\nc", 0, "2dap", "c", "a\n\nb\n\n")]
        #[case::counted_dap_to_the_end("x\n\na\n\nb", 3, "2dap", "x", "\na\n\nb")]
        #[case::dip_count_past_the_end("x\n\na\n\nb", 3, "4dip", "x\n\na\n\nb", "reg")]
        #[case::dap_count_past_the_end("x\n\na\n\nb", 3, "3dap", "x\n\na\n\nb", "reg")]
        // Change keeps a line to type on.
        #[case::cip("x\n\na\nb\n\nc", 5, "cipZ", "x\n\nZ\n\nc", "a\nb")]
        #[case::cap("x\n\na\nb\n\nc", 3, "capZ", "x\n\nZ\nc", "a\nb\n")]
        #[case::counted_cap("a\n\nb\n\nc", 0, "2capZ", "Z\nc", "a\n\nb\n")]
        #[case::yip("x\n\na\nb\n\nc", 3, "yip", "x\n\na\nb\n\nc", "a\nb\n")]
        #[case::counted_yap("a\n\nb\n\nc", 0, "2yap", "a\n\nb\n\nc", "a\n\nb\n\n")]
        #[case::repeat("a\n\nb\n\nc", 0, "dap.", "c", "b\n\n")]
        fn paragraph_text_objects(
            #[case] buf: &str,
            #[case] at: usize,
            #[case] keys: &str,
            #[case] expected_buf: &str,
            #[case] expected_reg: &str,
        ) {
            let mut h = Harness::new(buf, at);

            h.keys(keys);

            assert_eq!(h.editor.get_buffer(), expected_buf);
            assert_eq!(h.editor.cut_buffer.get().0, expected_reg);
        }

        #[test]
        fn a_cut_paragraph_is_pasted_as_lines() {
            let mut h = Harness::new("a\nb\n\nc", 0);
            h.keys("dapp");
            assert_eq!(h.editor.get_buffer(), "c\na\nb\n");
        }

        #[test]
        fn counted_yge_preserves_undo_history_and_zero_count_is_noop() {
            let mut h = Harness::new("foo bar baz", 10);
            h.keys("x");
            h.keys("u");
            assert_eq!(h.editor.get_buffer(), "foo bar baz");

            h.keys("$2yge");
            assert_eq!(h.editor.get_buffer(), "foo bar baz");
            assert_eq!(h.editor.insertion_point(), 10);
            assert_eq!(h.editor.cut_buffer.get().0, "o bar baz");

            // Redo must still see the undone `x` — `2yge` did not push an undo point.
            h.editor.run_edit_command(&EditCommand::Redo);
            assert_eq!(h.editor.get_buffer(), "foo bar ba");

            let mut h2 = Harness::new("foo bar baz", 10);
            let status = h2.editor.run_edit_command(&EditCommand::Repeat {
                count: 0,
                command: Box::new(EditCommand::Copy {
                    target: MotionTarget::Word {
                        kind: WordKind::Word,
                        edge: WordEdge::End,
                        direction: Direction::Backward,
                    },
                    granularity: Granularity::CharWise,
                }),
            });
            assert_eq!(status, EditCommandStatus::Inapplicable);
            assert_eq!(h2.editor.cut_buffer.get().0, "reg");
        }

        #[rstest]
        #[case::vged("foo bar", 5, "vged", "for", 2, "o ba", PromptViMode::Normal)]
        #[case::vgey("foo bar", 5, "vgey", "foo bar", 2, "o ba", PromptViMode::Normal)]
        #[case::vgec("foo bar", 5, "vgec", "for", 2, "o ba", PromptViMode::Insert)]
        #[case::vgec_types_in_insert(
            "foo bar",
            5,
            "vgecX",
            "foXr",
            3,
            "o ba",
            PromptViMode::Insert
        )]
        #[case::vg_big_e_d("foo.bar baz", 9, "vgEd", "foo.baz", 6, "r ba", PromptViMode::Normal)]
        #[case::v2ged("foo bar baz", 10, "v2ged", "fo", 1, "o bar baz", PromptViMode::Normal)]
        // Visual direction reversal: moving forward then reversing past the
        // anchor with `ge` flips the anchor so the starting cell stays covered.
        #[case::vlged_reverses_across_anchor(
            "foo bar",
            4,
            "vlged",
            "foar",
            2,
            "o b",
            PromptViMode::Normal
        )]
        #[case::vwged_reverses_across_anchor(
            "foo bar baz",
            7,
            "vwged",
            "foo babaz",
            6,
            "r ",
            PromptViMode::Normal
        )]
        #[case::vw2ged_reverses_across_anchor(
            "foo bar baz",
            4,
            "vw2ged",
            "foar baz",
            2,
            "o b",
            PromptViMode::Normal
        )]
        fn visual_ge_and_big_ge_cover_inclusive_range(
            #[case] buf: &str,
            #[case] at: usize,
            #[case] keys: &str,
            #[case] expected_buf: &str,
            #[case] expected_pos: usize,
            #[case] expected_reg: &str,
            #[case] expected_mode: PromptViMode,
        ) {
            let mut h = Harness::new(buf, at);
            h.keys(keys);
            assert_eq!(h.editor.get_buffer(), expected_buf);
            assert_eq!(h.editor.insertion_point(), expected_pos);
            assert_eq!(h.editor.cut_buffer.get().0, expected_reg);
            assert_eq!(h.vi.edit_mode(), PromptEditMode::Vi(expected_mode));
        }

        #[test]
        fn dot_repeats_dge_and_undo_restores_counted_dge() {
            let mut h = Harness::new("one two three", 12);
            h.keys("dge");
            assert_eq!(h.editor.get_buffer(), "one tw");
            assert_eq!(h.editor.cut_buffer.get().0, "o three");

            h.keys(".");
            assert_eq!(h.editor.get_buffer(), "on");
            assert_eq!(h.editor.cut_buffer.get().0, "e tw");

            let mut h2 = Harness::new("foo bar baz", 8);
            h2.keys("2dge");
            assert_eq!(h2.editor.get_buffer(), "foaz");
            h2.keys("u");
            assert_eq!(h2.editor.get_buffer(), "foo bar baz");
        }

        #[test]
        fn counted_dot_repeats_dge() {
            // `2dge` followed by `.` repeats with count 2 without eating chars past origin.
            let mut h = Harness::new("aa1 bb2 cc3 dd4 ee5", 16);
            h.keys("2dge");
            assert_eq!(h.editor.get_buffer(), "aa1 bb2 cce5");
            assert_eq!(h.editor.insertion_point(), 10);
            assert_eq!(h.editor.cut_buffer.get().0, "3 dd4 e");

            h.keys(".");
            assert_eq!(h.editor.get_buffer(), "aa5");
            assert_eq!(h.editor.insertion_point(), 2);
            assert_eq!(h.editor.cut_buffer.get().0, "1 bb2 cce");

            // `dge` followed by `2.` overrides the recorded count to 2.
            let mut h2 = Harness::new("aa1 bb2 cc3 dd4", 12);
            h2.keys("dge");
            assert_eq!(h2.editor.get_buffer(), "aa1 bb2 ccd4");
            assert_eq!(h2.editor.insertion_point(), 10);
            assert_eq!(h2.editor.cut_buffer.get().0, "3 d");

            h2.keys("2.");
            assert_eq!(h2.editor.get_buffer(), "aa4");
            assert_eq!(h2.editor.insertion_point(), 2);
            assert_eq!(h2.editor.cut_buffer.get().0, "1 bb2 ccd");
        }

        #[cfg(feature = "system_clipboard")]
        #[rstest]
        #[case::delete_single("foo bar", 5, "\"+dge", "for", 2, "o ba", "o ba")]
        #[case::delete_counted("foo bar baz", 8, "\"+2dge", "foaz", 2, "o bar b", "o bar b")]
        #[case::delete_single_noop_at_zero("foo bar", 0, "\"+dge", "foo bar", 0, "old", "reg")]
        #[case::delete_counted_noop_at_zero(
            "foo bar baz",
            0,
            "\"+2dge",
            "foo bar baz",
            0,
            "old",
            "reg"
        )]
        #[case::yank_single("foo bar", 5, "\"+yge", "foo bar", 5, "o ba", "o ba")]
        #[case::yank_counted(
            "foo bar baz",
            10,
            "\"+2yge",
            "foo bar baz",
            10,
            "o bar baz",
            "o bar baz"
        )]
        #[case::yank_motion_count(
            "foo bar baz",
            10,
            "\"+y2ge",
            "foo bar baz",
            10,
            "o bar baz",
            "o bar baz"
        )]
        #[case::yank_counted_big_e(
            "a.b c.d e.f",
            10,
            "\"+2ygE",
            "a.b c.d e.f",
            10,
            "b c.d e.f",
            "b c.d e.f"
        )]
        #[case::yank_counted_noop_at_zero(
            "foo bar baz",
            0,
            "\"+2yge",
            "foo bar baz",
            0,
            "old",
            "reg"
        )]
        fn system_register_ge_operators(
            #[case] buf: &str,
            #[case] at: usize,
            #[case] keys: &str,
            #[case] expected_buf: &str,
            #[case] expected_pos: usize,
            #[case] expected_sys: &str,
            #[case] expected_reg: &str,
        ) {
            let mut h = Harness::new(buf, at);
            h.editor = with_local_system_clipboard(h.editor, "old");
            h.keys(keys);
            assert_eq!(h.editor.get_buffer(), expected_buf);
            assert_eq!(h.editor.insertion_point(), expected_pos);
            assert_eq!(h.editor.system_clipboard.get().0, expected_sys);
            assert_eq!(h.editor.cut_buffer.get().0, expected_reg);
        }
    }

    /// [`EditCommand::Repeat`] on the plain cut buffer.
    mod repeat {
        use super::*;
        use pretty_assertions::assert_eq;

        fn repeat(count: usize, command: EditCommand) -> EditCommand {
            EditCommand::Repeat {
                count,
                command: Box::new(command),
            }
        }

        /// Vi normal mode on `abcdef` with the cursor on byte `at`.
        fn editor_at(at: usize) -> Editor {
            let mut editor = vi_editor("abcdef", PromptViMode::Normal);
            editor.move_to_position(at, false);
            editor.commit_cursor();
            editor.cut_buffer.set("reg", Granularity::CharWise);
            editor
        }

        #[rstest]
        #[case::forward(0, EditCommand::CutChar, "abc", "def")]
        #[case::backward(5, EditCommand::CutCharLeft, "cde", "abf")]
        fn the_pieces_are_gathered_in_line_order(
            #[case] at: usize,
            #[case] command: EditCommand,
            #[case] cut: &str,
            #[case] rest: &str,
        ) {
            let mut editor = editor_at(at);

            let status = editor.run_edit_command(&repeat(3, command));

            assert_eq!(status, EditCommandStatus::Applied);
            assert_eq!(editor.cut_buffer.get().0, cut);
            assert_eq!(editor.get_buffer(), rest);
        }

        #[rstest]
        #[case::nothing_to_cut(0, repeat(3, EditCommand::CutCharLeft))]
        #[case::a_motion(0, repeat(3, EditCommand::MoveRight { select: false }))]
        #[case::no_runs(0, repeat(0, EditCommand::CutChar))]
        fn a_run_that_cuts_nothing_keeps_the_cut_buffer(
            #[case] at: usize,
            #[case] command: EditCommand,
        ) {
            let mut editor = editor_at(at);

            editor.run_edit_command(&command);

            assert_eq!(editor.cut_buffer.get().0, "reg");
            assert_eq!(editor.get_buffer(), "abcdef");
        }

        #[test]
        fn a_copy_is_kept_once() {
            let mut editor = editor_at(0);

            editor.run_edit_command(&repeat(3, EditCommand::CopyRight));

            assert_eq!(editor.cut_buffer.get().0, "a");
        }

        #[test]
        fn a_paste_reads_the_cut_buffer_on_every_run() {
            let mut editor = editor_at(0);

            editor.run_edit_command(&repeat(2, EditCommand::PasteCutBufferBefore));

            assert_eq!(editor.get_buffer(), "regregabcdef");
            assert_eq!(editor.cut_buffer.get().0, "reg");
        }
    }

    #[test]
    fn test_kill_line() {
        let mut editor = editor_with("foo\nbar");
        editor.move_to_position(1, false);
        editor.kill_line();
        assert_eq!(editor.get_buffer(), "f\nbar"); // Just cut until the end of line
        assert_eq!(editor.insertion_point(), 1); // Cursor should return to original position
        assert_eq!(editor.cut_buffer.get().0, "oo");
        // continue kill line at current position.
        editor.kill_line();
        assert_eq!(editor.get_buffer(), "fbar"); // Just cut the new line character
        assert_eq!(editor.insertion_point(), 1);
        assert_eq!(editor.cut_buffer.get().0, "\n");

        // Test when editor start with newline character point.
        let mut editor = editor_with("foo\nbar");
        editor.move_to_position(3, false);
        editor.kill_line();
        assert_eq!(editor.get_buffer(), "foobar"); // Just cut the new line character
        assert_eq!(editor.insertion_point(), 3); // Cursor should return to original position
        assert_eq!(editor.cut_buffer.get().0, "\n");
        // continue kill line at current position.
        editor.kill_line();
        assert_eq!(editor.get_buffer(), "foo"); // Just cut until line end.
        assert_eq!(editor.insertion_point(), 3);
        assert_eq!(editor.cut_buffer.get().0, "bar");
        // continue kill line, all remains the same.
        editor.kill_line();
        assert_eq!(editor.get_buffer(), "foo");
        assert_eq!(editor.insertion_point(), 3);
        assert_eq!(editor.cut_buffer.get().0, "bar");
    }

    #[test]
    fn test_kill_line_with_windows_newline() {
        let mut editor = editor_with("foo\r\nbar");
        editor.move_to_position(1, false);
        editor.kill_line();
        assert_eq!(editor.get_buffer(), "f\r\nbar"); // Just cut until the end of line
        assert_eq!(editor.insertion_point(), 1); // Cursor should return to original position
        assert_eq!(editor.cut_buffer.get().0, "oo");
        // continue kill line at current position.
        editor.kill_line();
        assert_eq!(editor.get_buffer(), "fbar"); // Just cut the new line character
        assert_eq!(editor.insertion_point(), 1);
        assert_eq!(editor.cut_buffer.get().0, "\r\n");

        let mut editor = editor_with("foo\r\nbar");
        editor.move_to_position(3, false);
        editor.kill_line();
        assert_eq!(editor.get_buffer(), "foobar"); // Just cut the newline
        assert_eq!(editor.insertion_point(), 3); // Cursor should return to original position
        assert_eq!(editor.cut_buffer.get().0, "\r\n");
    }

    #[test]
    fn test_vi_normal_mode_shift_select_right_c_command() {
        // Test vi normal mode inclusive selection with cut operation
        let mut editor = editor_with("hello world");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));

        editor.line_buffer.set_insertion_point(0);
        editor.update_selection_anchor(true);

        for _ in 0..4 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }

        assert_eq!(editor.insertion_point(), 4);
        assert_eq!(editor.line_buffer().selection_anchor(), Some(0));
        assert_eq!(editor.get_selection(), Some((0, 5))); // inclusive selection

        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::CharWise,
        });

        assert_eq!(editor.get_buffer(), " world");
        assert_eq!(editor.insertion_point(), 0);
        assert_eq!(editor.cut_buffer.get().0, "hello");
    }

    #[test]
    fn test_vi_mode_selection_calculation_bug() {
        // Test selection calculation preserves original mode after mode switch
        let mut editor = editor_with("hello world");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));

        editor.line_buffer.set_insertion_point(0);
        editor.update_selection_anchor(true);

        for _ in 0..4 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }

        assert_eq!(editor.get_selection(), Some((0, 5))); // inclusive in normal mode

        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Insert));

        assert_eq!(editor.get_selection(), Some((0, 5))); // still inclusive after mode switch
    }

    #[test]
    fn test_vi_c_command_mode_switch_bug_fix() {
        // Test vi 'c' command selection behavior with mode switching
        let mut editor = editor_with("hello world");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));

        editor.line_buffer.set_insertion_point(0);
        editor.update_selection_anchor(true);

        for _ in 0..4 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }

        assert_eq!(editor.get_selection(), Some((0, 5))); // inclusive selection

        // Simulate vi 'c' command: mode switches to insert then cuts selection
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Insert));
        editor.run_edit_command(&EditCommand::CutSelection {
            granularity: Granularity::CharWise,
        });

        assert_eq!(editor.get_buffer(), " world");
        assert_eq!(editor.insertion_point(), 0);
        assert_eq!(editor.cut_buffer.get().0, "hello");
    }

    #[test]
    fn test_vi_x_command_with_shift_selection() {
        // Test that 'x' (cut char) works with shift+selection in vi normal mode
        let mut editor = editor_with("hello world");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Normal));

        editor.line_buffer.set_insertion_point(0);
        editor.update_selection_anchor(true);

        for _ in 0..4 {
            editor.run_edit_command(&EditCommand::MoveRight { select: true });
        }

        assert_eq!(editor.get_selection(), Some((0, 5))); // inclusive selection

        // Simulate vi 'x' command - should cut the selection, not just one character
        editor.run_edit_command(&EditCommand::CutChar);

        assert_eq!(editor.get_buffer(), " world");
        assert_eq!(editor.insertion_point(), 0);
        assert_eq!(editor.cut_buffer.get().0, "hello");
    }

    #[rstest]
    #[case("hello world test", 7, "hello  test", 6, "world")] // cursor inside word
    #[case("hello world test", 6, "hello  test", 6, "world")] // cursor at start of word
    #[case("hello world test", 10, "hello  test", 6, "world")] // cursor at end of word
    fn test_cut_inside_word(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: usize,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(TextObject {
            scope: TextObjectScope::Inner,
            object_type: TextObjectType::Word,
            ..Default::default()
        });
        assert_eq!(editor.get_buffer(), expected_buffer);
        assert_eq!(editor.insertion_point(), expected_cursor);
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    #[case("hello world test", 7, "world")] // cursor inside word
    #[case("hello world test", 6, "world")] // cursor at start of word
    #[case("hello world test", 10, "world")] // cursor at end of word
    fn test_yank_inside_word(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] expected_yank: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.copy_text_object(TextObject {
            scope: TextObjectScope::Inner,
            object_type: TextObjectType::Word,
            ..Default::default()
        });
        assert_eq!(editor.get_buffer(), input); // Buffer shouldn't change
        assert_eq!(editor.insertion_point(), cursor_pos); // Cursor should return to original position
        assert_eq!(editor.cut_buffer.get().0, expected_yank);
    }

    #[rstest]
    #[case("hello world test", 7, "hello test", 6, "world ")] // word with following space
    #[case("hello world", 7, "hello", 5, " world")] // word at end, gets preceding space
    #[case("word test", 2, "test", 0, "word ")] // first word with following space
    #[case("hello word", 7, "hello", 5, " word")] // last word gets preceding space
    // Edge cases at end of string
    #[case("word", 2, "", 0, "word")] // single word, no whitespace
    #[case(" word", 2, "", 0, " word")] // word with only leading space
    // Edge cases with punctuation boundaries
    #[case("word.", 2, ".", 0, "word")] // word followed by punctuation
    #[case(".word", 2, ".", 1, "word")] // word preceded by punctuation
    #[case("(word)", 2, "()", 1, "word")] // word surrounded by punctuation
    #[case("hello,world", 2, ",world", 0, "hello")] // word followed by punct+word
    #[case("hello,world", 7, "hello,", 6, "world")] // word preceded by word+punct
    fn test_cut_around_word(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: usize,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(TextObject {
            scope: TextObjectScope::Around,
            object_type: TextObjectType::Word,
            ..Default::default()
        });
        assert_eq!(editor.get_buffer(), expected_buffer);
        assert_eq!(editor.insertion_point(), expected_cursor);
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    #[case("hello world test", 7, "world ")] // word with following space
    #[case("hello world", 7, " world")] // word at end, gets preceding space
    #[case("word test", 2, "word ")] // first word with following space
    fn test_yank_around_word(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] expected_yank: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.copy_text_object(TextObject {
            scope: TextObjectScope::Around,
            object_type: TextObjectType::Word,
            ..Default::default()
        });
        assert_eq!(editor.get_buffer(), input); // Buffer shouldn't change
        assert_eq!(editor.insertion_point(), cursor_pos); // Cursor should return to original position
        assert_eq!(editor.cut_buffer.get().0, expected_yank);
    }

    #[rstest]
    #[case("hello big-word test", 10, "hello  test", 6, "big-word")] // big word with punctuation
    #[case("hello BIGWORD test", 10, "hello  test", 6, "BIGWORD")] // simple big word
    #[case("test@example.com file", 8, " file", 0, "test@example.com")] //cursor on email address
    #[case("test@example.com file", 17, "test@example.com ", 17, "file")] // cursor at end of "file"
    fn test_cut_inside_big_word(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: usize,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(TextObject {
            scope: TextObjectScope::Inner,
            object_type: TextObjectType::BigWord,
            ..Default::default()
        });

        assert_eq!(editor.get_buffer(), expected_buffer);
        assert_eq!(editor.insertion_point(), expected_cursor);
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    #[case("hello-world test", 2, "-world test", 0, "hello")] // cursor on "hello"
    #[case("hello-world test", 5, "helloworld test", 5, "-")] // cursor on "-"
    #[case("hello-world test", 8, "hello- test", 6, "world")] // cursor on "world"
    #[case("a-b-c test", 0, "-b-c test", 0, "a")] // single char "a"
    #[case("a-b-c test", 2, "a--c test", 2, "b")] // single char "b"
    fn test_cut_inside_word_with_punctuation(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: usize,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(TextObject {
            scope: TextObjectScope::Inner,
            object_type: TextObjectType::Word,
            ..Default::default()
        });
        assert_eq!(editor.get_buffer(), expected_buffer);
        assert_eq!(editor.insertion_point(), expected_cursor);
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    #[case("foo bar baz", 0, 3, EditCommand::LowercaseSelection, "foo bar baz")]
    #[case("Foo Bar Baz", 0, 7, EditCommand::LowercaseSelection, "foo bar Baz")]
    #[case("FOO BAR BAZ", 0, 11, EditCommand::LowercaseSelection, "foo bar baz")]
    #[case("foo bar baz", 0, 3, EditCommand::UppercaseSelection, "FOO bar baz")]
    #[case("Foo Bar Baz", 0, 7, EditCommand::UppercaseSelection, "FOO BAR Baz")]
    #[case("FOO BAR BAZ", 0, 11, EditCommand::UppercaseSelection, "FOO BAR BAZ")]
    #[case("foo bar baz", 0, 3, EditCommand::SwitchcaseSelection, "FOO bar baz")]
    #[case("Foo Bar Baz", 0, 7, EditCommand::SwitchcaseSelection, "fOO bAR Baz")]
    #[case("FOO BAR BAZ", 0, 11, EditCommand::SwitchcaseSelection, "foo bar baz")]
    fn test_lower_upper_switchcase_selection(
        #[case] input: &str,
        #[case] selection_start: usize,
        #[case] selection_end: usize,
        #[case] command: EditCommand,
        #[case] expected_buffer: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(selection_start, false);
        editor.move_to_position(selection_end, true);
        editor.run_edit_command(&command);
        assert_eq!(editor.get_buffer(), expected_buffer);
    }

    #[rstest]
    #[case("hello-world test", 2, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "-world test", "hello")] // small word gets just "hello"
    #[case("hello-world test", 2, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::BigWord, ..Default::default() }, " test", "hello-world")] // big word gets "hello-word"
    #[case("test@example.com", 6, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "test@", "example.com")] // small word in email (UAX#29 extends across punct)
    #[case("test@example.com", 6, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::BigWord, ..Default::default() }, "", "test@example.com")] // big word gets entire email
    fn test_word_vs_big_word_comparison(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] text_object: TextObject,
        #[case] expected_buffer: &str,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(text_object);
        assert_eq!(editor.get_buffer(), expected_buffer);
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    // Test inside operations (iw) at word boundaries
    #[case("hello world", 0, "hello")] // start of first word
    #[case("hello world", 4, "hello")] // end of first word
    #[case("hello world", 6, "world")] // start of second word
    #[case("hello world", 10, "world")] // end of second word
    // Test at exact word boundaries with punctuation
    #[case("hello-world", 4, "hello")] // just before punctuation
    #[case("hello-world", 5, "-")] // on punctuation
    #[case("hello-world", 6, "world")] // just after punctuation
    fn test_cut_inside_word_boundaries(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(TextObject {
            scope: TextObjectScope::Inner,
            object_type: TextObjectType::Word,
            ..Default::default()
        });
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    // Test around operations (aw) at word boundaries
    #[case("hello world", 0, "hello ")] // start of first word
    #[case("hello world", 4, "hello ")] // end of first word
    #[case("hello world", 6, " world")] // start of second word (gets preceding space)
    #[case("hello world", 10, " world")] // end of second word
    #[case("word", 0, "word")] // single word, no whitespace
    #[case("word ", 0, "word ")] // word with trailing space
    #[case(" word", 1, " word")] // word with leading space
    fn test_cut_around_word_boundaries(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(TextObject {
            scope: TextObjectScope::Around,
            object_type: TextObjectType::Word,
            ..Default::default()
        });
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    fn test_cut_text_object_unicode_safety() {
        let mut editor = editor_with("hello 🦀end");
        editor.move_to_position(10, false); // Position after the emoji
        editor.move_to_position(6, false); // Move to the emoji

        editor.cut_text_object(TextObject {
            scope: TextObjectScope::Inner,
            object_type: TextObjectType::Word,
            ..Default::default()
        }); // Cut the emoji

        assert!(editor.line_buffer.is_valid()); // Should not panic or be invalid
    }

    #[rstest]
    // Test operations when cursor is IN WHITESPACE (middle of spaces)
    #[case("hello world test", 5, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "helloworld test", 5, " ")] // single space
    #[case("hello  world", 6, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "helloworld", 5, "  ")] // multiple spaces, cursor on second
    #[case("hello   world", 7, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "helloworld", 5, "   ")] // multiple spaces, cursor on middle
    #[case("   hello", 1, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "hello", 0, "   ")] // leading spaces, cursor on middle
    #[case("hello   ", 7, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "hello", 5, "   ")] // trailing spaces, cursor on middle
    #[case("hello\tworld", 5, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "helloworld", 5, "\t")] // tab character
    #[case("hello\nworld", 5, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "helloworld", 5, "\n")] // newline character
    #[case("hello world test", 5, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::BigWord, ..Default::default() }, "helloworld test", 5, " ")] // single space (big word)
    #[case("hello  world", 6, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::BigWord, ..Default::default() }, "helloworld", 5, "  ")] // multiple spaces (big word)
    #[case("  ", 0, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "", 0, "  ")] // only whitespace at start
    #[case("  ", 1, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "", 0, "  ")] // only whitespace at end
    #[case("hello  ", 5, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "hello", 5, "  ")] // trailing whitespace at string end
    #[case("  hello", 0, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "hello", 0, "  ")] // leading whitespace at string start
    #[case("é  world", 3, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Word, ..Default::default() }, "éworld", 2, "  ")] // whitespace after a multi-byte char
    fn test_text_object_in_whitespace(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] text_object: TextObject,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: usize,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(text_object);
        assert_eq!(editor.get_buffer(), expected_buffer);
        assert_eq!(editor.insertion_point(), expected_cursor);
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    // Test text object jumping behavior in various scenarios
    // Cursor inside empty pairs should operate on current pair (cursor stays, nothing cut)
    #[case(r#"foo()bar"#, 4, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Brackets(TextObjectBracket::All), ..Default::default() }, "foo()bar", 4, "")] // inside empty brackets
    #[case(r#"foo""bar"#, 4, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Quotes(TextObjectQuote::All), ..Default::default() }, "foo\"\"bar", 4, "")] // inside empty quotes
    // Cursor outside pairs should jump to next pair (even if empty)
    #[case(r#"foo ()bar"#, 2, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Brackets(TextObjectBracket::All), ..Default::default() }, "foo ()bar", 5, "")] // jump to empty brackets
    #[case(r#"foo ""bar"#, 2, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Quotes(TextObjectQuote::All), ..Default::default() }, "foo \"\"bar", 5, "")] // jump to empty quote
    #[case(r#"foo (content)bar"#, 2, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Brackets(TextObjectBracket::All), ..Default::default() }, "foo ()bar", 5, "content")] // jump to non-empty brackets
    #[case(r#"foo "content"bar"#, 2, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Quotes(TextObjectQuote::All), ..Default::default() }, "foo \"\"bar", 5, "content")] // jump to non-empty quotes
    // Cursor between pairs should jump to next pair
    #[case(r#"(first) (second)"#, 8, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Brackets(TextObjectBracket::All), ..Default::default() }, "(first) ()", 9, "second")] // between brackets
    #[case(r#""first" "second""#, 8, TextObject { scope: TextObjectScope::Inner, object_type: TextObjectType::Quotes(TextObjectQuote::All), ..Default::default() }, "\"first\" \"\"", 9, "second")] // on a string's opening quote
    // Around scope should include the pair characters
    #[case(r#"foo (bar)"#, 2, TextObject { scope: TextObjectScope::Around, object_type: TextObjectType::Brackets(TextObjectBracket::All), ..Default::default() }, "foo ", 4, "(bar)")] // around includes parentheses
    #[case(r#"foo "bar""#, 2, TextObject { scope: TextObjectScope::Around, object_type: TextObjectType::Quotes(TextObjectQuote::All), ..Default::default() }, "foo ", 4, "\"bar\"")] // around includes quotes
    fn test_text_object_jumping_behavior(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] text_object: TextObject,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: usize,
        #[case] expected_cut: &str,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        editor.cut_text_object(text_object);
        assert_eq!(editor.get_buffer(), expected_buffer);
        assert_eq!(editor.insertion_point(), expected_cursor);
        assert_eq!(editor.cut_buffer.get().0, expected_cut);
    }

    #[rstest]
    // Test bracket_text_object_range with Inner scope - just the content inside brackets
    #[case("foo(bar)baz", 5, TextObjectScope::Inner, TextObjectBracket::All, Some(4..7))] // cursor inside brackets
    #[case("foo[bar]baz", 5, TextObjectScope::Inner, TextObjectBracket::All, Some(4..7))] // square brackets
    #[case("foo{bar}baz", 5, TextObjectScope::Inner, TextObjectBracket::All, Some(4..7))] // curly brackets
    #[case("foo<bar>baz", 5, TextObjectScope::Inner, TextObjectBracket::All, Some(4..7))] // angle brackets
    #[case("foo(bar)baz", 5, TextObjectScope::Inner, TextObjectBracket::Parenthesis, Some(4..7))] // cursor inside brackets
    #[case("foo[bar]baz", 5, TextObjectScope::Inner, TextObjectBracket::SquareBracket, Some(4..7))] // square brackets
    #[case("foo{bar}baz", 5, TextObjectScope::Inner, TextObjectBracket::CurlyBracket, Some(4..7))] // curly brackets
    #[case("foo<bar>baz", 5, TextObjectScope::Inner, TextObjectBracket::AngleBracket, Some(4..7))] // angle brackets
    #[case("foo()bar", 4, TextObjectScope::Inner, TextObjectBracket::All, Some(4..4))] // empty brackets
    #[case("(nested[inner]outer)", 8, TextObjectScope::Inner, TextObjectBracket::All, Some(8..13))] // nested, innermost
    #[case("(nested[mixed{inner}brackets]outer)", 8, TextObjectScope::Inner, TextObjectBracket::All, Some(8..28))] // nested, innermost
    #[case("next(nested[mixed{inner}brackets]outer)", 0, TextObjectScope::Inner, TextObjectBracket::All, Some(5..38))] // next nested mixed
    #[case("foo (bar)baz", 0, TextObjectScope::Inner, TextObjectBracket::All, Some(5..8))] // next pair from line start
    #[case("    (bar)baz", 1, TextObjectScope::Inner, TextObjectBracket::All, Some(5..8))] // next pair from whitespace
    #[case("foo(bar)baz", 2, TextObjectScope::Inner, TextObjectBracket::All, Some(4..7))] // next pair from word
    #[case("foo(bar\nbaz)qux", 8, TextObjectScope::Inner, TextObjectBracket::All, Some(4..11))] // multi-line brackets
    #[case("foo\n(bar\nbaz)qux", 0, TextObjectScope::Inner, TextObjectBracket::All, Some(5..12))] // next multi-line brackets
    #[case("foo\n(bar\nbaz)qux", 3, TextObjectScope::Around, TextObjectBracket::All, Some(4..13))] // next multi-line brackets
    #[case("{hello}", 3, TextObjectScope::Around, TextObjectBracket::All, Some(0..7))] // includes curly brackets
    #[case("foo()bar", 4, TextObjectScope::Around, TextObjectBracket::All, Some(3..5))] // around empty brackets
    #[case("(nested(inner)outer)", 8, TextObjectScope::Around, TextObjectBracket::All, Some(7..14))] // nested around includes delimiters
    #[case("start(nested(inner)outer)", 2, TextObjectScope::Around, TextObjectBracket::All, Some(5..25))] // Next outer nested pair
    #[case("(mixed{nested)brackets", 1, TextObjectScope::Inner, TextObjectBracket::All, Some(1..13))] // mixed nesting
    #[case("(unclosed(nested)brackets", 1, TextObjectScope::Inner, TextObjectBracket::All, Some(10..16))] // unclosed bracket, find next closed
    #[case(
        "no brackets here",
        5,
        TextObjectScope::Inner,
        TextObjectBracket::All,
        None
    )] // no brackets found
    #[case("(unclosed", 1, TextObjectScope::Inner, TextObjectBracket::All, None)] // unclosed bracket
    #[case(
        "(mismatched}",
        1,
        TextObjectScope::Inner,
        TextObjectBracket::All,
        None
    )] // mismatched brackets
    fn test_bracket_text_object_range(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] scope: TextObjectScope,
        #[case] bracket_type: TextObjectBracket,
        #[case] expected: Option<std::ops::Range<usize>>,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);
        let result = editor.bracket_text_object_range(scope, bracket_type, true);
        assert_eq!(result, expected);
    }

    #[rstest]
    // Test quote_text_object_range with Inner scope - just the content inside quotes
    #[case(r#"foo"bar"baz"#, 5, TextObjectScope::Inner, TextObjectQuote::All, Some(4..7))] // cursor inside double quotes
    #[case("foo'bar'baz", 5, TextObjectScope::Inner, TextObjectQuote::All, Some(4..7))] // single quotes
    #[case("foo`bar`baz", 5, TextObjectScope::Inner, TextObjectQuote::All, Some(4..7))] // backticks
    #[case(r#"foo"bar"baz"#, 5, TextObjectScope::Inner, TextObjectQuote::DoubleQuote, Some(4..7))] // cursor inside double quotes
    #[case("foo'bar'baz", 5, TextObjectScope::Inner, TextObjectQuote::SingleQuote, Some(4..7))] // single quotes
    #[case("foo`bar`baz", 5, TextObjectScope::Inner, TextObjectQuote::Tick, Some(4..7))] // backticks
    #[case(r#"foo""bar"#, 4, TextObjectScope::Inner, TextObjectQuote::All, Some(4..4))] // empty quotes
    #[case(r#""nested'inner'outer""#, 8, TextObjectScope::Inner, TextObjectQuote::All, Some(8..13))] // nested, innermost
    #[case(r#""nested`mixed'inner'backticks`outer""#, 8, TextObjectScope::Inner, TextObjectQuote::All, Some(8..29))] // nested, innermost
    #[case(r#"next"nested'mixed`inner`quotes'outer""#, 0, TextObjectScope::Inner, TextObjectQuote::All, Some(5..36))] // next nested mixed
    #[case(r#"foo "bar"baz"#, 0, TextObjectScope::Inner, TextObjectQuote::All, Some(5..8))] // next pair
    #[case(r#"foo"bar"baz"#, 2, TextObjectScope::Inner, TextObjectQuote::All, Some(4..7))] // next from inside word
    #[case(r#"foo"bar"baz"#, 4, TextObjectScope::Around, TextObjectQuote::All, Some(3..8))] // around includes quotes
    #[case(r#"foo"bar"baz"#, 3, TextObjectScope::Around, TextObjectQuote::All, Some(3..8))] // around on opening quote
    #[case(r#"foo"bar"baz"#, 2, TextObjectScope::Around, TextObjectQuote::All, Some(3..8))] // around next quotes
    #[case(r#"foo""bar"#, 4, TextObjectScope::Around, TextObjectQuote::All, Some(3..5))] // around empty quotes
    #[case(r#"foo""bar"#, 1, TextObjectScope::Around, TextObjectQuote::All, Some(3..5))] // around empty quotes
    #[case(r#""nested"inner"outer""#, 8, TextObjectScope::Around, TextObjectQuote::All, Some(13..20))] // between two strings, the next one: the quotes around `inner` belong to two strings
    #[case(r#"start"nested'inner'outer""#, 2, TextObjectScope::Around, TextObjectQuote::All, Some(5..25))] // Next outer nested pair
    #[case(
        "no quotes here",
        5,
        TextObjectScope::Inner,
        TextObjectQuote::All,
        None
    )] // no quotes found
    #[case(r#"foo"bar"#, 1, TextObjectScope::Inner, TextObjectQuote::All, None)] // unclosed quote
    #[case(
        "foo'bar\nbaz'qux",
        5,
        TextObjectScope::Inner,
        TextObjectQuote::All,
        None
    )] // quotes don't span multiple lines
    #[case(
        "foo'bar\nbaz'qux",
        0,
        TextObjectScope::Inner,
        TextObjectQuote::All,
        None
    )] // quotes don't span multiple lines
    #[case(
        "foobar\n`baz`qux",
        6,
        TextObjectScope::Inner,
        TextObjectQuote::All,
        None
    )] // quotes don't span multiple lines
    #[case(
        "foo\n(bar\nbaz)qux",
        0,
        TextObjectScope::Inner,
        TextObjectQuote::All,
        None
    )] // next multi-line brackets
    #[case(
        "foo\n(bar\nbaz)qux",
        3,
        TextObjectScope::Around,
        TextObjectQuote::All,
        None
    )] // next multi-line brackets
    fn test_quote_text_object_range(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] scope: TextObjectScope,
        #[case] quote_type: TextObjectQuote,
        #[case] expected: Option<std::ops::Range<usize>>,
    ) {
        let mut editor = editor_with(input);
        editor.line_buffer.set_insertion_point(cursor_pos);
        let result = editor.quote_text_object_range(scope, quote_type, true);
        assert_eq!(result, expected);
    }

    #[rstest]
    // Test edge cases and complex scenarios for both bracket and quote text objects
    #[case("", 0, TextObjectScope::Inner, None, None)] // empty buffer
    #[case("a", 0, TextObjectScope::Inner, None, None)] // single character
    #[case("()", 1, TextObjectScope::Inner, Some(1..1), None)] // empty brackets, cursor inside
    #[case(r#""""#, 1, TextObjectScope::Inner, None, Some(1..1))] // empty quotes, cursor inside
    #[case("([{}])", 3, TextObjectScope::Inner, Some(3..3), None)] // deeply nested brackets
    #[case(r#""'`text`'""#, 5, TextObjectScope::Inner, None, Some(3..7))] // deeply nested quotes
    #[case("(text) and [more]", 5, TextObjectScope::Around, Some(0..6), None)] // multiple bracket types
    #[case(r#""text" and 'more'"#, 5, TextObjectScope::Around, None, Some(0..6))] // multiple quote types
    fn test_text_object_edge_cases(
        #[case] input: &str,
        #[case] cursor_pos: usize,
        #[case] scope: TextObjectScope,
        #[case] expected_bracket: Option<std::ops::Range<usize>>,
        #[case] expected_quote: Option<std::ops::Range<usize>>,
    ) {
        let mut editor = editor_with(input);
        editor.move_to_position(cursor_pos, false);

        let bracket_result = editor.bracket_text_object_range(scope, TextObjectBracket::All, true);
        let quote_result = editor.quote_text_object_range(scope, TextObjectQuote::All, true);

        assert_eq!(bracket_result, expected_bracket);
        assert_eq!(quote_result, expected_quote);
    }

    #[rstest]
    #[case(
        "",
        Cursor::new(0, 0),
        TextObjectType::Quotes(TextObjectQuote::DoubleQuote),
        "\"\""
    )] // add text object in an empty buffer
    #[case(
        "",
        Cursor::new(0, 0),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "{}"
    )] // add another type of text object in an empty buffer
    #[case(
        "text",
        Cursor::new(0, 4),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "{text}"
    )] // add a text object around a word
    #[case(
        "text",
        Cursor::new(0, 1),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "{t}ext"
    )] // add a text object around a character
    #[case("text", Cursor::new(0, 4), TextObjectType::Word, "text")] // Attempting to add a "word" around a word, which won't do anything
    #[case("text", Cursor::new(0, 4), TextObjectType::BigWord, "text")] // Attempting to add a "big word" around a word, which won't do anything
    #[case(
        "text1 text2 text3",
        Cursor::new(6, 11),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 {text2} text3"
    )] // Add a text object around a word in the middle of the buffer
    #[case(
        "text1 {text2} text3",
        Cursor::new(7, 12),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 {{text2}} text3"
    )] // Add a new text object around a word inside of the same text object
    fn test_add_text_object(
        #[case] input: &str,
        #[case] cursor: Cursor,
        #[case] object_type: TextObjectType,
        #[case] expected_output: &str,
    ) {
        let mut editor = editor_with(input);
        editor.place(cursor);

        editor.run_edit_command(&EditCommand::AddTextObject {
            text_object: object_type,
        });
        let result = editor.get_buffer();
        assert_eq!(result, expected_output);
    }

    #[rstest]
    #[case(
        "",
        Cursor::new(0, 0),
        TextObjectType::Quotes(TextObjectQuote::DoubleQuote),
        ""
    )] // remove text object in an empty buffer
    #[case(
        "",
        Cursor::new(0, 0),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        ""
    )] // remove another type of text object in an empty buffer
    #[case(
        "{}",
        Cursor::new(0, 1),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        ""
    )] // remove another type of text object in an empty buffer
    #[case(
        "{text}",
        Cursor::new(0, 4),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text"
    )] // remove a text object around a word
    #[case(
        "{t}ext",
        Cursor::new(0, 1),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text"
    )] // remove a text object around a character
    #[case("{text}", Cursor::new(0, 4), TextObjectType::Word, "{text}")] // Attempting to remove a "word" around a word, which won't do anything
    #[case("{text}", Cursor::new(0, 4), TextObjectType::BigWord, "{text}")] // Attempting to remove a "big word" around a word, which won't do anything
    #[case(
        "text1 {text2} text3",
        Cursor::new(6, 11),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 text2 text3"
    )] // remove a text object around a word in the middle of the buffer
    #[case(
        "text1 {{text2}} text3",
        Cursor::new(7, 12),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 {text2} text3"
    )]
    // remove a new text object around a word inside of the same text object
    // For the following test, removing a text object may occur only around the cursor head
    #[case(
        "text1 {text2} text3",
        Cursor::new(0, 8),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 text2 text3"
    )] // anchor outside (left), head inside
    #[case(
        "text1 {text2} text3",
        Cursor::new(18, 8),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 text2 text3"
    )]
    // anchor outside (right), head inside
    #[case(
        "text1 {text2} text3",
        Cursor::new(0, 2),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 {text2} text3"
    )]
    // anchor outside, head outside (left)
    #[case(
        "text1 {text2} text3",
        Cursor::new(16, 2),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 {text2} text3"
    )]
    // anchor outside (right), head outside (left)
    #[case(
        "text1 {text2} text3",
        Cursor::new(18, 16),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 {text2} text3"
    )] // anchor outside, head outside (right)
    #[case(
        "text1 {text2} text3",
        Cursor::new(2, 16),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        "text1 {text2} text3"
    )] // anchor outside (left), head outside (right)
    fn test_remove_text_object(
        #[case] input: &str,
        #[case] cursor: Cursor,
        #[case] object_type: TextObjectType,
        #[case] expected_output: &str,
    ) {
        let mut editor = editor_with(input);
        editor.place(cursor);

        editor.run_edit_command(&EditCommand::RemoveTextObject {
            text_object: object_type,
        });
        let result = editor.get_buffer();
        assert_eq!(result, expected_output);
    }

    #[rstest]
    // `[]` => `[]`
    #[case("", Cursor::new(0, 0), "", Cursor::new(0, 0))]
    // Quick test of commit_cursor
    #[case("", Cursor::new(0, 1), "", Cursor::new(0, 0))]
    // `[{}]` => `[]`
    #[case("{}", Cursor::new(0, 1), "", Cursor::new(0, 0))]
    // `]{}[` => `[]`
    #[case("{}", Cursor::new(1, 0), "", Cursor::new(0, 0))]
    // `abc[{}]def` => `ab[c]def`
    #[case("abc{}def", Cursor::new(3, 4), "abcdef", Cursor::new(2, 2))]
    // `[abc]` => `[abc]`
    #[case("abc", Cursor::new(0, 2), "abc", Cursor::new(0, 2))]
    // `]abc[` => `]abc[`
    #[case("abc", Cursor::new(2, 0), "abc", Cursor::new(2, 0))]
    // `{[abc]}` => `[abc]`
    #[case("{abc}", Cursor::new(1, 3), "abc", Cursor::new(0, 2))]
    // `[{abc}]` => `[abc]`
    #[case("{abc}", Cursor::new(0, 4), "abc", Cursor::new(0, 3))]
    // `[abc]{def}ghi` => `[abc]{def}ghi`
    #[case("abc{def}ghi", Cursor::new(0, 2), "abc{def}ghi", Cursor::new(0, 2))]
    // `abc{[def]}ghi` => `abc[def]ghi`
    #[case("abc{def}ghi", Cursor::new(4, 6), "abcdefghi", Cursor::new(3, 5))]
    // `abc{]def[}ghi` => `abc]def[ghi`
    #[case("abc{def}ghi", Cursor::new(6, 4), "abcdefghi", Cursor::new(5, 3))]
    // `abc{def}[ghi]` => `abc{def}[ghi]`
    #[case("abc{def}ghi", Cursor::new(8, 10), "abc{def}ghi", Cursor::new(8, 10))]
    // `[abc{def}ghi]` => `[abc{def}ghi]`
    #[case("abc{def}ghi", Cursor::new(0, 10), "abc{def}ghi", Cursor::new(0, 10))]
    // `]abc{def}ghi[` => `]abc{def}ghi[`
    #[case("abc{def}ghi", Cursor::new(10, 0), "abc{def}ghi", Cursor::new(10, 0))]
    // `abc[{def}]ghi` => `abc[def]ghi`
    #[case("abc{def}ghi", Cursor::new(3, 7), "abcdefghi", Cursor::new(3, 6))]
    // `abc{d[ef}gh]i` => `abc{d[ef}gh]i`
    // Note : only the head inside a text object can remove the text object
    #[case("abc{def}ghi", Cursor::new(5, 9), "abc{def}ghi", Cursor::new(5, 9))]
    // `a[bc{de]f}ghi` => `a[bcde]fghi`
    #[case("abc{def}ghi", Cursor::new(1, 5), "abcdefghi", Cursor::new(1, 4))]
    // `abc{de]f}gh[i` => `abcde]fgh[i`
    #[case("abc{def}ghi", Cursor::new(9, 5), "abcdefghi", Cursor::new(7, 4))]
    fn test_selection_after_removing_text_object(
        #[case] input: &str,
        #[case] input_cursor: Cursor,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: Cursor,
    ) {
        let mut editor = editor_with(input);
        editor.place(input_cursor);

        editor.run_edit_command(&EditCommand::RemoveTextObject {
            text_object: TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        });
        assert_eq!(editor.line_buffer().cursor(), expected_cursor);
        assert_eq!(editor.get_buffer(), expected_buffer);
    }

    #[rstest]
    #[case("", Cursor::new(0, 0), "{}", Cursor::new(1, 1))]
    #[case("abc", Cursor::new(0, 3), "{abc}", Cursor::new(1, 4))]
    #[case("abc", Cursor::new(3, 0), "{abc}", Cursor::new(4, 1))]
    #[case("abc def ghi", Cursor::new(4, 7), "abc {def} ghi", Cursor::new(5, 8))]
    #[case("abc def ghi", Cursor::new(7, 4), "abc {def} ghi", Cursor::new(8, 5))]
    fn test_selection_after_adding_text_object(
        #[case] input: &str,
        #[case] input_cursor: Cursor,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: Cursor,
    ) {
        let mut editor = editor_with(input);
        editor.place(input_cursor);

        editor.run_edit_command(&EditCommand::AddTextObject {
            text_object: TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        });
        assert_eq!(editor.line_buffer().cursor(), expected_cursor);
        assert_eq!(editor.get_buffer(), expected_buffer);
    }

    #[rstest]
    #[case("", Cursor::new(0, 0), "", Cursor::new(0, 0))]
    #[case("abc", Cursor::new(0, 2), "abc", Cursor::new(0, 2))]
    #[case("[abc]", Cursor::new(1, 3), "{abc}", Cursor::new(1, 3))]
    #[case("[abc]", Cursor::new(3, 1), "{abc}", Cursor::new(3, 1))]
    #[case("abc def ghi", Cursor::new(4, 6), "abc def ghi", Cursor::new(4, 6))]
    #[case("abc def ghi", Cursor::new(6, 4), "abc def ghi", Cursor::new(6, 4))]
    #[case("abc [def] ghi", Cursor::new(5, 7), "abc {def} ghi", Cursor::new(5, 7))]
    #[case("abc [def] ghi", Cursor::new(7, 5), "abc {def} ghi", Cursor::new(7, 5))]
    fn test_selection_after_replacing_text_object(
        #[case] input: &str,
        #[case] input_cursor: Cursor,
        #[case] expected_buffer: &str,
        #[case] expected_cursor: Cursor,
    ) {
        let mut editor = editor_with(input);
        editor.place(input_cursor);

        editor.run_edit_command(&EditCommand::ReplaceTextObject {
            old: TextObjectType::Brackets(TextObjectBracket::SquareBracket),
            new: TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        });
        assert_eq!(editor.line_buffer().cursor(), expected_cursor);
        assert_eq!(editor.get_buffer(), expected_buffer);
    }

    #[rstest]
    #[case(
        "",
        Cursor::new(0, 0),
        TextObjectType::Quotes(TextObjectQuote::DoubleQuote),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        ""
    )] // replace text object in an empty buffer
    #[case(
        "",
        Cursor::new(0, 0),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        ""
    )] // replace another type of text object in an empty buffer
    #[case(
        "{}",
        Cursor::new(0, 1),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "()"
    )] // replace a text object surrounded by nothing else
    #[case(
        "{text}",
        Cursor::new(0, 4),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "(text)"
    )] // replace a text object around a word
    #[case(
        "{t}ext",
        Cursor::new(0, 1),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "(t)ext"
    )] // replace a text object around a character
    #[case(
        "{text}",
        Cursor::new(0, 4),
        TextObjectType::Word,
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "{text}"
    )] // Attempting to replace a "word" around a word, which won't do anything
    #[case(
        "{text}",
        Cursor::new(0, 4),
        TextObjectType::BigWord,
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "{text}"
    )] // Attempting to replace a "big word" around a word, which won't do anything
    #[case(
        "text1 {text2} text3",
        Cursor::new(6, 11),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "text1 (text2) text3"
    )] // replace a text object around a word in the middle of the buffer
    #[case(
        "text1 {{text2}} text3",
        Cursor::new(7, 12),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "text1 {(text2)} text3"
    )]
    // replace a new text object around a word inside of the same text object
    // For the following test, replacing a text object may occur only around the cursor head
    #[case(
        "text1 {text2} text3",
        Cursor::new(0, 8),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "text1 (text2) text3"
    )] // anchor outside (left), head inside
    #[case(
        "text1 {text2} text3",
        Cursor::new(18, 8),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "text1 (text2) text3"
    )]
    // anchor outside (right), head inside
    #[case(
        "text1 {text2} text3",
        Cursor::new(0, 2),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "text1 {text2} text3"
    )]
    // anchor outside, head outside (left)
    #[case(
        "text1 {text2} text3",
        Cursor::new(16, 2),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "text1 {text2} text3"
    )]
    // anchor outside (right), head outside (left)
    #[case(
        "text1 {text2} text3",
        Cursor::new(18, 16),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "text1 {text2} text3"
    )] //
    #[case(
        "text1 {text2} text3",
        Cursor::new(2, 16),
        TextObjectType::Brackets(TextObjectBracket::CurlyBracket),
        TextObjectType::Brackets(TextObjectBracket::Parenthesis),
        "text1 {text2} text3"
    )] // anchor outside (left), head outside (right)
    fn test_replace_text_object(
        #[case] input: &str,
        #[case] cursor: Cursor,
        #[case] old: TextObjectType,
        #[case] new: TextObjectType,
        #[case] expected_output: &str,
    ) {
        let mut editor = editor_with(input);
        editor.place(cursor);

        editor.run_edit_command(&EditCommand::ReplaceTextObject { old, new });
        let result = editor.get_buffer();
        assert_eq!(result, expected_output);
    }

    #[rstest]
    #[case("f(a, \"b c\")", 7, TextObjectScope::Inner, "b c")] // quote inside brackets
    #[case("f(a, \"b c\")", 3, TextObjectScope::Inner, "a, \"b c\"")] // brackets only
    #[case("\"x (y) z\"", 4, TextObjectScope::Inner, "y")] // brackets inside quotes
    #[case("\"x (y) z\"", 1, TextObjectScope::Around, "\"x (y) z\"")] // quotes only
    #[case("{[a]}", 2, TextObjectScope::Around, "[a]")] // mixed brackets
    fn test_select_any_pair(
        #[case] input: &str,
        #[case] head: usize,
        #[case] scope: TextObjectScope,
        #[case] expected_selection: &str,
    ) {
        let mut editor = editor_with(input);
        editor.place(Cursor::point(head));
        editor.run_edit_command(&EditCommand::SelectTextObject(TextObject {
            scope,
            object_type: TextObjectType::AnyPair,
            check_next: false,
        }));
        let cursor = editor.line_buffer().cursor();
        assert_eq!(&input[cursor.anchor()..cursor.head()], expected_selection);
    }

    #[rstest]
    #[case("f(a, \"b c\")", 7, TextObjectType::AnyPair, "f(a, b c)")]
    #[case("f(a, \"b c\")", 3, TextObjectType::AnyPair, "fa, \"b c\"")]
    #[case("{[a]}", 2, TextObjectType::AnyPair, "{a}")]
    #[case("{[a]}", 2, TextObjectType::Brackets(TextObjectBracket::All), "{a}")]
    #[case("'a \"b\"'", 4, TextObjectType::Quotes(TextObjectQuote::All), "'a b'")]
    #[case("abc", 1, TextObjectType::AnyPair, "abc")]
    fn test_remove_found_pair(
        #[case] input: &str,
        #[case] head: usize,
        #[case] object_type: TextObjectType,
        #[case] expected_output: &str,
    ) {
        let mut editor = editor_with(input);
        editor.place(Cursor::point(head));
        editor.run_edit_command(&EditCommand::RemoveTextObject {
            text_object: object_type,
        });
        assert_eq!(editor.get_buffer(), expected_output);
    }

    #[rstest]
    #[case("f(a, \"b c\")", 7, "f(a, [b c])")]
    #[case("f(a, \"b c\")", 3, "f[a, \"b c\"]")]
    #[case("abc", 1, "abc")]
    fn test_replace_any_pair(
        #[case] input: &str,
        #[case] head: usize,
        #[case] expected_output: &str,
    ) {
        let mut editor = editor_with(input);
        editor.place(Cursor::point(head));
        editor.run_edit_command(&EditCommand::ReplaceTextObject {
            old: TextObjectType::AnyPair,
            new: TextObjectType::Brackets(TextObjectBracket::SquareBracket),
        });
        assert_eq!(editor.get_buffer(), expected_output);
    }

    #[allow(clippy::identity_op)]
    #[test]
    fn test_custom_pair_unicode_safety() {
        let (left_char, right_char) = ('𐊢', '»');
        let left_len = left_char.len_utf8();
        let custom_pair = TextObjectType::Pair {
            left: left_char,
            right: right_char,
        };
        let mut editor = editor_with("abc");

        editor.place(Cursor::new(0, 3));

        editor.run_edit_command(&EditCommand::AddTextObject {
            text_object: custom_pair,
        });
        assert_eq!(
            editor.line_buffer().cursor(),
            Cursor::new(0 + left_len, 3 + left_len)
        );
        assert_eq!(editor.get_buffer(), "𐊢abc»");
        editor.run_edit_command(&EditCommand::RemoveTextObject {
            text_object: custom_pair,
        });
        assert_eq!(editor.line_buffer().cursor(), Cursor::new(0, 3));
        assert_eq!(editor.get_buffer(), "abc");
        editor.set_buffer(String::from("[abc]"), UndoBehavior::NoOp);
        editor.place(Cursor::new(1, 4));
        editor.run_edit_command(&EditCommand::ReplaceTextObject {
            old: TextObjectType::Brackets(TextObjectBracket::SquareBracket),
            new: custom_pair,
        });
        assert_eq!(
            editor.line_buffer().cursor(),
            Cursor::new(0 + left_len, 3 + left_len)
        );
        assert_eq!(editor.get_buffer(), "𐊢abc»");
        editor.run_edit_command(&EditCommand::ReplaceTextObject {
            old: custom_pair,
            new: TextObjectType::Brackets(TextObjectBracket::SquareBracket),
        });
        assert_eq!(editor.line_buffer().cursor(), Cursor::new(1, 4));
        assert_eq!(editor.get_buffer(), "[abc]");
        // with reversed cursor
        editor.place(Cursor::new(4, 1));
        editor.run_edit_command(&EditCommand::ReplaceTextObject {
            old: TextObjectType::Brackets(TextObjectBracket::SquareBracket),
            new: custom_pair,
        });
        assert_eq!(
            editor.line_buffer().cursor(),
            Cursor::new(3 + left_len, 0 + left_len)
        );
        assert_eq!(editor.get_buffer(), "𐊢abc»");
        editor.run_edit_command(&EditCommand::ReplaceTextObject {
            old: custom_pair,
            new: TextObjectType::Brackets(TextObjectBracket::SquareBracket),
        });
        assert_eq!(editor.line_buffer().cursor(), Cursor::new(4, 1));
        assert_eq!(editor.get_buffer(), "[abc]");
    }

    // --- MotionTarget verbs (Move / Extend / Cut / Copy / Erase) ---
    //
    // These drive the public verbs through the full lowering
    // (`MotionTarget` -> `resolve_motion`) in the default (emacs)
    // editor, proving the substrate in isolation before any keymap emits it.

    /// `w` as a target: small-word start, forward.
    fn word_start_fwd() -> MotionTarget {
        MotionTarget::Word {
            kind: WordKind::Word,
            edge: WordEdge::Start,
            direction: Direction::Forward,
        }
    }

    #[test]
    fn move_word_forward_lands_on_next_word_start() {
        let mut editor = editor_with("foo bar baz");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Move(word_start_fwd()));
        assert_eq!(editor.insertion_point(), 4);
        assert_eq!(editor.get_selection(), None); // Move collapses — no selection
    }

    #[test]
    fn move_grapheme_right_steps_over_multibyte() {
        let mut editor = editor_with("café"); // 'é' is 2 bytes: graphemes at 0,1,2,3, len 5
        editor.move_to_position(3, false);
        editor.run_edit_command(&EditCommand::Move(MotionTarget::Grapheme(
            Direction::Forward,
        )));
        assert_eq!(editor.insertion_point(), 5); // one grapheme, two bytes
    }

    // --- an operator span is always safe to slice with ---
    //
    // `MotionTarget::Position` is the one target that can name a byte the caller
    // picked rather than one a motion produced, so it can land *inside* a
    // grapheme. An operator consumes its span before the commit boundary would
    // normalize anything, so without the `recohere` in `operator_span` these
    // panic on a non-char-boundary slice rather than failing an assertion.
    //
    // `recohere` expands outward, thus the straddled grapheme is consumed whole
    // from either side rather than truncated.

    #[test]
    fn cut_to_a_position_inside_a_grapheme_takes_it_whole() {
        let mut editor = editor_with("café"); // c0 a1 f2, 'é' spans [3, 5)
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Position(4), // inside the 'é'
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "");
        let (content, _) = editor.cut_buffer.get();
        assert_eq!(content, "café");
    }

    #[test]
    fn cut_back_to_a_position_inside_a_grapheme_takes_it_whole() {
        let mut editor = editor_with("café");
        editor.move_to_position(5, false);
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Position(4),
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "caf");
        let (content, _) = editor.cut_buffer.get();
        assert_eq!(content, "é");
    }

    #[test]
    fn cut_to_a_position_past_the_buffer_stops_at_the_end() {
        let mut editor = editor_with("café");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Position(99),
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "");
    }

    #[test]
    fn extend_word_forward_keeps_anchor_at_origin() {
        let mut editor = editor_with("foo bar baz");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
        assert_eq!(editor.insertion_point(), 4);
        assert_eq!(editor.get_selection(), Some((0, 4))); // anchor stays at the origin
    }

    #[test]
    fn vi_visual_extend_word_covers_landing() {
        // `CoverLanding`: vi visual sweeps the grapheme the motion lands *on*, so
        // `Extend(w)` over "foo bar" selects "foo b" (vim's inclusive visual).
        let mut editor = editor_with("foo bar baz");
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Visual));
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
        assert_eq!(editor.get_selection(), Some((0, 5)));
        assert_eq!(editor.insertion_point(), 4);
    }

    #[test]
    fn emacs_extend_word_is_exclusive_span() {
        // The contrast that proves the axis is real: the *same* `Extend(w)` from
        // the *same position in a `Span` (bar) mode stops at the boundary "foo "
        // instead of sweeping the landing grapheme.
        let mut editor = editor_with("foo bar baz");
        editor.set_edit_mode(PromptEditMode::Emacs);
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
        assert_eq!(editor.get_selection(), Some((0, 4)))
    }

    #[test]
    fn emacs_extend_word_twice_grows_span() {
        // A second `Extend` resolves the next motion from the live head and grows
        // the existing Span — not from a collapsed or retreated caret. "foo bar
        // baz": 0 → "foo " (0,4) → "foo bar " (0,8), anchor pinned at the origin.
        let mut editor = editor_with("foo bar baz");
        editor.set_edit_mode(PromptEditMode::Emacs);
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
        assert_eq!(editor.get_selection(), Some((0, 4)));
        editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
        assert_eq!(editor.get_selection(), Some((0, 8)));
    }

    #[test]
    fn vi_visual_still_stops_before_the_newline() {
        // The reason `Block` and `BlockOverNewline` are separate: vim's visual
        // `l` does not step onto the terminator.
        let mut editor = vi_editor("ab\ncd", PromptViMode::Visual);
        editor.line_buffer.set_cursor(Cursor::new(1, 2));
        editor.run_edit_command(&EditCommand::Move(MotionTarget::Grapheme(
            Direction::Forward,
        )));
        assert_eq!(editor.get_selection(), Some((3, 4)));
    }

    #[rstest]
    #[case(EditCommand::InsertNewlineBelow, 1)]
    #[case(EditCommand::InsertNewlineAbove, 5)]
    fn open_line_is_unchanged_for_a_bar_caret(#[case] command: EditCommand, #[case] caret: usize) {
        // Pinned so the collapse added for helix cannot regress the bar modes.
        let mut editor = editor_with("abc\ndef");
        editor.move_to_position(caret, false);
        editor.run_edit_command(&command);
        assert_eq!(editor.get_buffer(), "abc\n\ndef");
        assert_eq!(editor.insertion_point(), 4);
    }

    /// Helix-only editor behaviour. One gate for the whole block so it
    /// lifts in a single edit once helix stops being feature gated.
    mod helix {
        use super::*;
        use pretty_assertions::assert_eq;

        fn helix_editor(buffer: &str) -> Editor {
            let mut editor = editor_with(buffer);
            editor.set_edit_mode(PromptEditMode::Helix(crate::PromptHelixMode::Normal));
            editor
        }

        #[test]
        fn cursor_at_buffer_end_holds_for_the_resting_block_caret() {
            // Regression: the resting cursor is a min-width-1 block
            // `[len-1, len)`, not an empty point, so "at buffer end" must still
            // hold there, or up/`k` does plain history traversal instead of the
            // prefix search vi normal gets.
            let mut editor = helix_editor("abc");
            editor.run_edit_command(&EditCommand::MoveToLineEnd { select: false });
            assert!(editor.is_cursor_at_buffer_end());
            // Not at the end: a min-width-1 block on the first grapheme.
            editor.run_edit_command(&EditCommand::MoveToLineStart { select: false });
            assert!(!editor.is_cursor_at_buffer_end());
        }

        #[test]
        fn resting_cursor_cell_is_the_whole_head_cell() {
            // A 1-wide resting selection IS the cursor: with a cursor style
            // configured it claims the entire range and no selection style
            // remains.
            let mut editor = helix_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Move(MotionTarget::Grapheme(
                Direction::Forward,
            )));
            assert_eq!(editor.get_selection(), Some((1, 2)), "setup");
            assert_eq!(editor.selection_head_cell(), Some((1, 2)));
        }

        #[test]
        fn head_cell_tracks_the_extending_head() {
            let mut editor = helix_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((0, 4)), "setup");
            assert_eq!(editor.insertion_point(), 3, "setup: head on the space");
            assert_eq!(editor.selection_head_cell(), Some((3, 4)));
        }

        #[test]
        fn helix_select_re_anchors_at_each_word() {
            // Successive `Select(w)` tile the line — "foo " then "bar " — instead
            // of growing from the origin like `Extend` does above.
            let mut editor = helix_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((0, 4)));
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((4, 8)));
        }

        // --- `Extend` grows on every press (helix select `l` / `w` / `h`) ---
        //
        // These drive the editor rather than asserting the emitted event, which
        // is why they catch what the keybinding tests cannot: `Extend` resolved
        // its motion from the caret, a grapheme behind the head, so an exclusive
        // forward motion landed on the boundary the previous press had already
        // parked the head on and froze there.
        //
        // Every case presses more than once on purpose. At rest the caret and the
        // head grapheme coincide, so the first press is correct even when no
        // later one can move.

        fn helix_select_editor(buffer: &str) -> Editor {
            let mut editor = editor_with(buffer);
            editor.set_edit_mode(PromptEditMode::Helix(crate::PromptHelixMode::Select));
            editor
        }

        #[test]
        fn helix_extend_grapheme_forward_grows_on_every_press() {
            let mut editor = helix_select_editor("hello");
            editor.move_to_position(2, false);
            let l = EditCommand::Extend(MotionTarget::Grapheme(Direction::Forward));
            editor.run_edit_command(&l);
            assert_eq!(editor.get_selection(), Some((2, 3)));
            editor.run_edit_command(&l);
            assert_eq!(editor.get_selection(), Some((2, 4)));
            editor.run_edit_command(&l);
            assert_eq!(editor.get_selection(), Some((2, 5)));
        }

        #[test]
        fn helix_extend_word_forward_grows_on_every_press() {
            // Unlike `Select(w)`, which re-anchors and tiles, `Extend(w)` keeps
            // the anchor and sweeps whole words into one selection.
            let mut editor = helix_select_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((0, 4)));
            editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((0, 8)));
            editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((0, 11)));
        }

        #[test]
        fn helix_extend_grapheme_backward_flips_the_anchor_then_grows() {
            // The backward path was already correct — for a backward range the
            // caret *is* the head, so it never had the origin split. Pinned so
            // the forward fix cannot regress it.
            let mut editor = helix_select_editor("hello");
            editor.move_to_position(2, false);
            let h = EditCommand::Extend(MotionTarget::Grapheme(Direction::Backward));
            editor.run_edit_command(&h);
            assert_eq!(editor.get_selection(), Some((1, 3)));
            editor.run_edit_command(&h);
            assert_eq!(editor.get_selection(), Some((0, 3)));
            // At the buffer start there is nowhere left to go.
            editor.run_edit_command(&h);
            assert_eq!(editor.get_selection(), Some((0, 3)));
        }

        #[test]
        fn helix_extend_hops_a_whole_multibyte_grapheme() {
            // "cafe\u{301}x" is c0 a1 f2 e+combining[3,6) x6 — the head must clear
            // the combining mark in one step rather than land inside it.
            let mut editor = helix_select_editor("cafe\u{301}x");
            editor.move_to_position(0, false);
            let l = EditCommand::Extend(MotionTarget::Grapheme(Direction::Forward));
            editor.run_edit_command(&l);
            assert_eq!(editor.get_selection(), Some((0, 1)));
            editor.run_edit_command(&l);
            assert_eq!(editor.get_selection(), Some((0, 2)));
            editor.run_edit_command(&l);
            assert_eq!(editor.get_selection(), Some((0, 3)));
            editor.run_edit_command(&l);
            assert_eq!(editor.get_selection(), Some((0, 6)));
        }

        // --- `gs` (goto first non-blank) ---

        #[test]
        fn helix_extend_line_start_non_blank_forward_covers_the_landing() {
            // From inside the indent `gs` travels forward, so the selection must
            // hold the 'f' it lands on. Extending via `Span` stopped at (0, 4).
            let mut editor = helix_select_editor("    foo");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Extend(MotionTarget::LineStartNonBlank));
            assert_eq!(editor.get_selection(), Some((0, 5)));
        }

        #[test]
        fn helix_extend_line_start_non_blank_backward_reaches_the_indent_end() {
            // Pinned separately: a backward range covers its target at the low
            // end, so this direction never widens.
            let mut editor = helix_select_editor("    foo");
            editor.move_to_position(6, false);
            editor.run_edit_command(&EditCommand::Extend(MotionTarget::LineStartNonBlank));
            assert_eq!(editor.get_selection(), Some((4, 7)));
        }

        #[test]
        fn helix_extend_line_start_non_blank_is_idempotent() {
            // The anchor governs the widening, not the caret, so repeated
            // presses must neither creep forward nor shrink back.
            let mut editor = helix_select_editor("    foo");
            editor.move_to_position(0, false);
            let gs = EditCommand::Extend(MotionTarget::LineStartNonBlank);
            editor.run_edit_command(&gs);
            assert_eq!(editor.get_selection(), Some((0, 5)));
            editor.run_edit_command(&gs);
            assert_eq!(editor.get_selection(), Some((0, 5)));
        }

        #[test]
        fn helix_move_line_start_non_blank_lands_on_the_first_non_blank() {
            // Normal mode collapses onto the target.
            let mut editor = helix_editor("    foo");
            editor.move_to_position(6, false);
            editor.run_edit_command(&EditCommand::Move(MotionTarget::LineStartNonBlank));
            assert_eq!(editor.insertion_point(), 4);
        }

        #[test]
        fn helix_move_line_start_non_blank_stays_on_a_blank_line() {
            // `LineBuffer::line_non_blank_start_index` settles for the
            // terminator, so lowering `gs` onto it would move here.
            let mut editor = helix_editor("   \nfoo");
            editor.move_to_position(1, false);
            editor.run_edit_command(&EditCommand::Move(MotionTarget::LineStartNonBlank));
            assert_eq!(editor.insertion_point(), 1);
        }

        // --- `mm` (goto matching bracket) ---

        #[test]
        fn helix_extend_matching_bracket_covers_both_brackets() {
            let mut editor = helix_select_editor("f(a)b");
            editor.move_to_position(1, false);
            editor.run_edit_command(&EditCommand::Extend(MotionTarget::MatchingBracket));
            assert_eq!(editor.get_selection(), Some((1, 4)));
        }

        // --- operations that keep the selection ---

        #[test]
        fn helix_yank_leaves_the_selection_standing() {
            // Helix yanks without collapsing, so the same span stays operable.
            let mut editor = helix_editor("abc def");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((0, 4)), "setup");
            editor.run_edit_command(&EditCommand::CopySelection);
            assert_eq!(editor.get_selection(), Some((0, 4)));
            assert_eq!(editor.cut_buffer.get().0, "abc ");
        }

        #[test]
        fn helix_case_change_leaves_the_selection_standing() {
            let mut editor = helix_editor("abc def");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            editor.run_edit_command(&EditCommand::SwitchcaseSelection);
            assert_eq!(editor.get_buffer(), "ABC def");
            assert_eq!(editor.get_selection(), Some((0, 4)));
        }

        #[test]
        fn vi_yank_still_collapses_the_selection() {
            // The contrast that gives the two above their meaning. Not `None`:
            // under `Block` the collapsed point re-widens, so a dropped
            // selection still reads as a one-grapheme cursor.
            let mut editor = vi_editor("abc def", PromptViMode::Visual);
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            assert_eq!(
                editor.get_selection(),
                Some((0, 5)),
                "setup: vim's inclusive visual sweeps onto the `b`"
            );
            editor.run_edit_command(&EditCommand::CopySelection);
            assert_eq!(editor.get_selection(), Some((4, 5)));
        }

        // --- `Alt-d` (erase without yanking) ---

        /// The register is seeded with text the erase does *not* delete, so a
        /// `Cut` in its place would visibly overwrite it.
        #[test]
        fn helix_erase_selection_leaves_the_cut_buffer_alone() {
            let mut editor = helix_editor("abc def");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            editor.run_edit_command(&EditCommand::CopySelection);
            assert_eq!(editor.cut_buffer.get().0, "abc ", "setup");

            editor.move_to_position(4, false);
            editor.run_edit_command(&EditCommand::Select(MotionTarget::BufferEdge(
                Direction::Forward,
            )));
            editor.run_edit_command(&EditCommand::EraseSelection);
            assert_eq!(editor.get_buffer(), "abc ");
            assert_eq!(
                editor.cut_buffer.get().0,
                "abc ",
                "erase must not fill the register"
            );
        }

        #[test]
        fn helix_cut_selection_still_fills_the_cut_buffer() {
            // The contrast that gives the test above its meaning.
            let mut editor = helix_editor("abc def");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            editor.run_edit_command(&EditCommand::CopySelection);

            editor.move_to_position(4, false);
            editor.run_edit_command(&EditCommand::Select(MotionTarget::BufferEdge(
                Direction::Forward,
            )));
            editor.run_edit_command(&EditCommand::CutSelection {
                granularity: Granularity::CharWise,
            });
            assert_eq!(editor.get_buffer(), "abc ");
            assert_eq!(editor.cut_buffer.get().0, "def");
        }

        #[test]
        fn helix_erase_selection_takes_only_the_selection() {
            let mut editor = helix_editor("abc def");
            editor.move_to_position(0, false);
            // `w` selects "abc " as a small-word start motion.
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((0, 4)), "setup");
            editor.run_edit_command(&EditCommand::EraseSelection);
            assert_eq!(editor.get_buffer(), "def");
        }

        // --- `x` (line selection) ---

        #[test]
        fn helix_select_line_snaps_out_to_the_whole_line() {
            // "ab\ncd\nef": line 2 is bytes 3..6, terminator included.
            let mut editor = helix_editor("ab\ncd\nef");
            editor.move_to_position(4, false);
            editor.run_edit_command(&EditCommand::SelectLine);
            assert_eq!(editor.get_selection(), Some((3, 6)));
        }

        #[test]
        fn helix_select_line_takes_one_more_line_on_repeat() {
            // The press that composition cannot reproduce: growing needs the
            // command to notice the selection already spans whole lines.
            let mut editor = helix_editor("ab\ncd\nef");
            editor.move_to_position(0, false);
            let x = EditCommand::SelectLine;
            editor.run_edit_command(&x);
            assert_eq!(editor.get_selection(), Some((0, 3)));
            editor.run_edit_command(&x);
            assert_eq!(editor.get_selection(), Some((0, 6)));
            editor.run_edit_command(&x);
            assert_eq!(editor.get_selection(), Some((0, 8)));
        }

        #[test]
        fn helix_select_line_stops_at_the_last_line() {
            // The final line is unterminated, so the buffer end is its edge and
            // a further press has nowhere to grow.
            let mut editor = helix_editor("ab\ncd");
            editor.move_to_position(4, false);
            let x = EditCommand::SelectLine;
            editor.run_edit_command(&x);
            assert_eq!(editor.get_selection(), Some((3, 5)));
            editor.run_edit_command(&x);
            assert_eq!(editor.get_selection(), Some((3, 5)));
        }

        #[test]
        fn helix_select_line_from_a_terminator_keeps_its_own_line() {
            // Helix rests *on* the terminator, so `x` there must select the line
            // that terminator ends, not the one after it.
            let mut editor = helix_editor("ab\ncd\nef");
            editor.move_to_position(2, false);
            editor.run_edit_command(&EditCommand::SelectLine);
            assert_eq!(editor.get_selection(), Some((0, 3)));
        }

        #[test]
        fn helix_select_line_covers_an_empty_line_whole() {
            // "ab\n\ncd": the blank line is just its terminator at 3.
            let mut editor = helix_editor("ab\n\ncd");
            editor.move_to_position(3, false);
            editor.run_edit_command(&EditCommand::SelectLine);
            assert_eq!(editor.get_selection(), Some((3, 4)));
        }

        /// `b` as a target: small-word start, backward.
        fn word_start_bwd() -> MotionTarget {
            MotionTarget::Word {
                kind: WordKind::Word,
                edge: WordEdge::Start,
                direction: Direction::Backward,
            }
        }

        /// `e` as a target: small-word end, forward.
        fn word_end_fwd() -> MotionTarget {
            MotionTarget::Word {
                kind: WordKind::Word,
                edge: WordEdge::End,
                direction: Direction::Forward,
            }
        }

        // --- every select motion, from an already-grown selection ---
        //
        // "foo bar baz" is f0 o1 o2 _3 b4 a5 r6 _7 b8 a9 z10, len 11.
        //
        // One `Extend(w)` first, so each case starts from (0, 4) rather than a
        // resting cursor: that is where the caret and the head diverge, and a
        // motion resolved from the wrong one shows up as a frozen selection.
        // Two presses each, since the first can succeed where the second cannot.

        #[rstest]
        #[case::word_start(word_start_fwd(), (0, 8), (0, 11))]
        #[case::word_end(word_end_fwd(), (0, 7), (0, 11))]
        #[case::line_end(MotionTarget::LineEdge(Direction::Forward), (0, 11), (0, 11))]
        #[case::buffer_end(MotionTarget::BufferEdge(Direction::Forward), (0, 11), (0, 11))]
        #[case::find_on(find('a', Direction::Forward, FindStop::On), (0, 6), (0, 10))]
        #[case::find_before(find('a', Direction::Forward, FindStop::Before), (0, 5), (0, 9))]
        fn helix_extend_forward_targets_keep_growing(
            #[case] target: MotionTarget,
            #[case] after_one: (usize, usize),
            #[case] after_two: (usize, usize),
        ) {
            let mut editor = helix_select_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
            assert_eq!(editor.get_selection(), Some((0, 4)));
            editor.run_edit_command(&EditCommand::Extend(target));
            assert_eq!(editor.get_selection(), Some(after_one));
            editor.run_edit_command(&EditCommand::Extend(target));
            assert_eq!(editor.get_selection(), Some(after_two));
        }

        // --- backward targets that land on the anchor ---
        //
        // Each of these drives the head onto the anchor itself, so `extend_span`
        // writes an *empty* cursor and only the commit boundary's min-width-1
        // rule widens it back onto a grapheme. Pinned because that dependency is
        // invisible at the call site: drop the rest policy and these collapse to
        // a bare point rather than a helix cursor.

        #[rstest]
        #[case::word_start(word_start_bwd())]
        #[case::line_start(MotionTarget::LineEdge(Direction::Backward))]
        #[case::buffer_start(MotionTarget::BufferEdge(Direction::Backward))]
        fn helix_extend_backward_onto_the_anchor_stays_one_grapheme(#[case] target: MotionTarget) {
            let mut editor = helix_select_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
            editor.run_edit_command(&EditCommand::Extend(target));
            assert_eq!(editor.get_selection(), Some((0, 1)));
        }

        // --- backward targets that cross the anchor ---
        //
        // Anchored at 4 and grown to 8 ("bar "), so a backward target has to pass
        // *through* the anchor. `flip_anchor` then hops the anchor to the far edge
        // of its grapheme (4 -> 5) to keep `b` covered, which is the one place the
        // block reversal rule is observable from the outside.

        #[rstest]
        #[case::line_start(MotionTarget::LineEdge(Direction::Backward), (5, 0))]
        #[case::buffer_start(MotionTarget::BufferEdge(Direction::Backward), (5, 0))]
        fn helix_extend_backward_across_the_anchor_flips_it(
            #[case] target: MotionTarget,
            #[case] expected: (usize, usize),
        ) {
            let mut editor = helix_select_editor("foo bar baz");
            editor.move_to_position(4, false);
            editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
            assert_eq!(editor.line_buffer.cursor(), Cursor::new(4, 8));
            editor.run_edit_command(&EditCommand::Extend(target));
            let (anchor, head) = expected;
            assert_eq!(editor.line_buffer.cursor(), Cursor::new(anchor, head));
            // The anchor moved, but the grapheme it started on is still covered.
            assert_eq!(editor.get_selection(), Some((0, 5)));
        }

        #[test]
        fn helix_extend_backward_shrinks_without_crossing_the_anchor() {
            // The contrast with the flip cases above: `b` and `h` stop short of
            // the anchor, so it stays put and the selection only narrows.
            let mut editor = helix_select_editor("foo bar baz");
            editor.move_to_position(4, false);
            editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
            editor.run_edit_command(&EditCommand::Extend(word_start_bwd()));
            assert_eq!(editor.line_buffer.cursor(), Cursor::new(4, 5));

            let mut editor = helix_select_editor("foo bar baz");
            editor.move_to_position(4, false);
            editor.run_edit_command(&EditCommand::Extend(word_start_fwd()));
            // "bar " with the caret on the trailing space, thus one `h` walks it
            // onto `r` and the selection reads "bar". This pinned 6 back when the
            // backward rebuild moved the caret two cells (#1190).
            editor.run_edit_command(&EditCommand::Extend(MotionTarget::Grapheme(
                Direction::Backward,
            )));
            assert_eq!(editor.line_buffer.cursor(), Cursor::new(4, 7));
            assert_eq!(editor.get_selection(), Some((4, 7)));
        }

        // --- the caret rests on the resolved target (#1190) ---
        //
        // Every case starts from a selection left *forward* and wider than one
        // grapheme, since that is the only shape the two-cell step shows up in.
        // From the resting block the first press reverses the cursor, and a
        // backward cursor's caret is its head, thus the doubling cancels there.
        //
        // For a grapheme target that reads as one cell per press; for the word
        // and line targets it reads as landing on the target rather than one
        // past it. Both are the same invariant. The anchor is pinned alongside,
        // since a rebuild that got the caret right and the anchor wrong would
        // draw the wrong highlight.

        #[rstest]
        #[case::grapheme(MotionTarget::Grapheme(Direction::Backward), vec![4, 3, 2, 1, 0])]
        #[case::word_start(word_start_bwd(), vec![4, 0, 0])]
        #[case::line_start(MotionTarget::LineEdge(Direction::Backward), vec![0, 0])]
        fn helix_extend_backward_rests_the_caret_on_the_target(
            #[case] target: MotionTarget,
            #[case] carets: Vec<usize>,
        ) {
            let mut editor = helix_select_editor("abc de");
            editor.run_edit_command(&EditCommand::SelectAll);
            assert_eq!(editor.insertion_point(), 5);
            for expected in carets {
                editor.run_edit_command(&EditCommand::Extend(target));
                assert_eq!(editor.insertion_point(), expected);
                assert_eq!(
                    editor.get_selection(),
                    Some((0, expected + 1)),
                    "the anchor stays where `%` left it"
                );
            }
        }

        #[test]
        fn helix_extend_backward_still_flips_the_resting_block() {
            // The case that was already right, pinned so the backward rebuild
            // cannot regress it: the press reverses the cursor and keeps `e`
            // covered rather than shrinking to a point.
            let mut editor = helix_select_editor("abc de");
            editor.run_edit_command(&EditCommand::MoveToLineEnd { select: false });
            assert_eq!(editor.line_buffer.cursor(), Cursor::new(5, 6));
            editor.run_edit_command(&EditCommand::Extend(MotionTarget::Grapheme(
                Direction::Backward,
            )));
            assert_eq!(editor.line_buffer.cursor(), Cursor::new(6, 4));
            assert_eq!(editor.insertion_point(), 4);
        }

        // --- the newline as a cell (helix `l` / `h`) ---
        //
        // "ab\ncd" is a0 b1 \n2 c3 d4.

        #[rstest]
        #[case(Direction::Forward, 1, (2, 3))]
        #[case(Direction::Backward, 3, (2, 3))]
        fn helix_grapheme_step_rests_on_the_newline(
            #[case] direction: Direction,
            #[case] from: usize,
            #[case] expected: (usize, usize),
        ) {
            let mut editor = helix_editor("ab\ncd");
            editor.line_buffer.set_cursor(Cursor::new(from, from + 1));
            editor.run_edit_command(&EditCommand::Move(MotionTarget::Grapheme(direction)));
            assert_eq!(editor.get_selection(), Some(expected));
        }

        #[test]
        fn helix_cut_on_the_newline_joins_the_lines() {
            let mut editor = helix_editor("ab\ncd");
            editor.line_buffer.set_cursor(Cursor::new(1, 2));
            editor.run_edit_command(&EditCommand::Move(MotionTarget::Grapheme(
                Direction::Forward,
            )));
            editor.run_edit_command(&EditCommand::CutSelection {
                granularity: Granularity::CharWise,
            });
            assert_eq!(editor.get_buffer(), "abcd");
        }

        // --- open line (`o` / `O`) ---
        //
        // "abc\ndef" is a0 b1 c2 \n3 d4 e5 f6; after either insert the buffer is
        // "abc\n\ndef", whose new empty line is the second `\n` at byte 4.

        #[rstest]
        #[case(EditCommand::InsertNewlineBelow, 1)]
        #[case(EditCommand::InsertNewlineAbove, 5)]
        fn open_line_lands_on_the_new_line_from_an_anchored_cursor(
            #[case] command: EditCommand,
            #[case] caret: usize,
        ) {
            // The helix regression: a resting block cursor is always anchored, and
            // the line-edge seek used to move only its head, so the stale anchor
            // pulled the caret back onto the original line.
            let mut editor = helix_editor("abc\ndef");
            editor.line_buffer.set_cursor(Cursor::new(caret, caret + 1));
            editor.run_edit_command(&command);
            assert_eq!(editor.get_buffer(), "abc\n\ndef");
            assert_eq!(editor.insertion_point(), 4);
        }

        #[rstest]
        #[case(EditCommand::InsertNewlineBelow, 1)]
        #[case(EditCommand::InsertNewlineAbove, 5)]
        fn open_line_then_opens_above_stack(#[case] open: EditCommand, #[case] caret: usize) {
            // Opening N lines means one seeking open plus N-1 opens *above* it:
            // only the first has a line edge to find. See the negative case below.
            let mut editor = helix_editor("abc\ndef");
            editor.line_buffer.set_cursor(Cursor::new(caret, caret + 1));
            editor.run_edit_command(&open);
            editor.run_edit_command(&EditCommand::InsertNewlineAbove);
            editor.run_edit_command(&EditCommand::InsertNewlineAbove);
            assert_eq!(editor.get_buffer(), "abc\n\n\n\ndef");
            assert_eq!(editor.insertion_point(), 4);
        }

        #[test]
        fn repeating_open_below_does_not_stack() {
            // The second seek finds no `\n` past the blank line just made, so it
            // appends at the buffer end rather than stacking.
            let mut editor = helix_editor("abc\ndef");
            editor.line_buffer.set_cursor(Cursor::new(1, 2));
            for _ in 0..3 {
                editor.run_edit_command(&EditCommand::InsertNewlineBelow);
            }
            assert_eq!(editor.get_buffer(), "abc\n\ndef\n\n");
        }

        #[test]
        fn helix_collapse_selection_forward_lands_after_it() {
            // The collapse lands as a point, but the Block rest policy widens it
            // back onto one grapheme — a helix caret is always a 1-wide cover, so
            // `a` rests *on* 'b' with the old selection gone.
            let mut editor = helix_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            editor.run_edit_command(&EditCommand::CollapseSelection(Direction::Forward));
            assert_eq!(editor.get_selection(), Some((4, 5)));
            assert_eq!(editor.insertion_point(), 4);
        }

        #[test]
        fn helix_collapse_selection_backward_lands_at_its_start() {
            let mut editor = helix_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            editor.run_edit_command(&EditCommand::CollapseSelection(Direction::Backward));
            assert_eq!(editor.get_selection(), Some((0, 1)));
            assert_eq!(editor.insertion_point(), 0);
        }

        #[test]
        fn helix_undo_re_widens_the_restored_caret() {
            // `undo()` replaces the whole LineBuffer, cursor included, so the
            // restored cursor is whatever the undo stack recorded — here the pre-cut
            // selection (0, 4). Nothing in the Undo arm normalizes it: the
            // unconditional `commit_cursor()` at the end of `run_edit_command` does,
            // via the Block rest policy. That is the guarantee under test — a command
            // that never mentions the cursor still cannot leave a helix caret
            // rendering as a bar.
            //
            // Note *where* it lands. Undo's `EditType` is not
            // `MoveCursor { select: true }`, so `run_edit_command` calls
            // `clear_selection`, which collapses to the caret — for a forward Block
            // selection that is the last covered grapheme's start (3, the space), not
            // the selection start. So `d` then `u` restores the text but parks the
            // caret at the end of it. Real helix re-highlights the restored selection
            // instead; pinned here so that deviation is visible rather than
            // rediscovered.
            let mut editor = helix_editor("foo bar baz");
            editor.move_to_position(0, false);
            editor.run_edit_command(&EditCommand::Select(word_start_fwd()));
            editor.run_edit_command(&EditCommand::CutSelection {
                granularity: Granularity::CharWise,
            });
            assert_eq!(editor.get_buffer(), "bar baz");

            editor.run_edit_command(&EditCommand::Undo);
            assert_eq!(editor.get_buffer(), "foo bar baz");
            // a 1-wide cover, not a bare point
            assert_eq!(editor.get_selection(), Some((3, 4)));
            assert_eq!(editor.insertion_point(), 3);
        }

        /// Helix `p`: insert at the selection's far edge, leaving the pasted text
        /// selected. The resting block covers the final `o`, so the far edge is 3.
        #[test]
        fn helix_paste_after_lands_past_the_selection_and_selects_it() {
            let mut editor = helix_editor("foo");
            editor.move_to_position(2, false);
            editor.commit_cursor();
            editor.cut_buffer.set("bar", Granularity::CharWise);

            editor.run_edit_command(&EditCommand::PasteAtSelectionEdge {
                direction: Direction::Forward,
                count: 1,
                select_pasted: true,
            });

            assert_eq!(editor.get_buffer(), "foobar");
            assert_eq!(editor.get_selection(), Some((3, 6)));
        }

        /// Helix `P`: the near edge instead, so the pasted text pushes the covered
        /// grapheme right rather than following it.
        #[test]
        fn helix_paste_before_lands_at_the_selection_start_and_selects_it() {
            let mut editor = helix_editor("foo");
            editor.move_to_position(2, false);
            editor.commit_cursor();
            editor.cut_buffer.set("bar", Granularity::CharWise);

            editor.run_edit_command(&EditCommand::PasteAtSelectionEdge {
                direction: Direction::Backward,
                count: 1,
                select_pasted: true,
            });

            assert_eq!(editor.get_buffer(), "fobaro");
            assert_eq!(editor.get_selection(), Some((2, 5)));
        }

        /// `3p` pastes three copies and selects *all* of them. This is the reason
        /// the count rides inside the command rather than repeating the event.
        #[test]
        fn helix_paste_count_selects_every_copy() {
            let mut editor = helix_editor("foo");
            editor.move_to_position(2, false);
            editor.commit_cursor();
            editor.cut_buffer.set("ab", Granularity::CharWise);

            editor.run_edit_command(&EditCommand::PasteAtSelectionEdge {
                direction: Direction::Forward,
                count: 3,
                select_pasted: true,
            });

            assert_eq!(editor.get_buffer(), "fooababab");
            assert_eq!(editor.get_selection(), Some((3, 9)));
        }

        /// Pasting nothing must not move the caret: the guard has to run *before*
        /// the cursor is written, or the block would shift one grapheme right for a
        /// paste that inserted no text.
        #[test]
        fn helix_paste_of_an_empty_cut_buffer_leaves_the_caret_put() {
            let mut editor = helix_editor("foobar");
            editor.move_to_position(1, false);
            editor.commit_cursor();
            let before = editor.get_selection();
            editor.cut_buffer.set("", Granularity::CharWise);

            editor.run_edit_command(&EditCommand::PasteAtSelectionEdge {
                direction: Direction::Forward,
                count: 1,
                select_pasted: true,
            });

            assert_eq!(editor.get_buffer(), "foobar");
            assert_eq!(editor.get_selection(), before);
        }

        /// `café` has `é` at [3,5), so a caret resting on it has a far edge of 5.
        /// Byte arithmetic that assumed one byte per grapheme would land mid-`é`.
        ///
        /// The pasted text is deliberately multibyte *and* more than one grapheme
        /// wide: with a single-grapheme payload, "selection covers what was pasted"
        /// and "1-wide block at the far end" are the same answer, so the assertion
        /// would hold even if the selection were being collapsed.
        #[test]
        fn helix_paste_does_not_split_a_multibyte_grapheme() {
            let mut editor = helix_editor("café");
            editor.move_to_position(3, false);
            editor.commit_cursor();
            editor.cut_buffer.set("éx", Granularity::CharWise);

            editor.run_edit_command(&EditCommand::PasteAtSelectionEdge {
                direction: Direction::Forward,
                count: 1,
                select_pasted: true,
            });

            assert_eq!(editor.get_buffer(), "cafééx");
            // 3 bytes of payload from the far edge of the first `é`
            assert_eq!(editor.get_selection(), Some((5, 8)));
        }

        /// Text ending in a line ending goes in as whole lines, wherever in the
        /// line the caret rests. `foo\nbaz` with the caret on the first `o`.
        #[rstest]
        #[case::below(Direction::Forward, "foo\nbar\nbaz", (4, 8))]
        #[case::above(Direction::Backward, "bar\nfoo\nbaz", (0, 4))]
        fn helix_paste_of_a_terminated_line_lands_on_a_line_boundary(
            #[case] direction: Direction,
            #[case] buffer: &str,
            #[case] selection: (usize, usize),
        ) {
            let mut editor = helix_editor("foo\nbaz");
            editor.move_to_position(1, false);
            editor.commit_cursor();
            editor.cut_buffer.set("bar\n", Granularity::CharWise);

            editor.run_edit_command(&EditCommand::PasteAtSelectionEdge {
                direction,
                count: 1,
                select_pasted: true,
            });

            assert_eq!(editor.get_buffer(), buffer);
            assert_eq!(editor.get_selection(), Some(selection));
        }

        /// `x` `y` `p` duplicates the line below itself: the selection's `end`
        /// is already the next line's first byte, and reading the last line off
        /// it would skip a line.
        #[test]
        fn helix_paste_after_a_line_selection_lands_right_below_it() {
            let mut editor = helix_editor("foo\nbaz\nqux");
            editor.line_buffer.set_cursor(Cursor::new(0, 4));
            editor.cut_buffer.set("foo\n", Granularity::CharWise);

            editor.run_edit_command(&EditCommand::PasteAtSelectionEdge {
                direction: Direction::Forward,
                count: 1,
                select_pasted: true,
            });

            assert_eq!(editor.get_buffer(), "foo\nfoo\nbaz\nqux");
            assert_eq!(editor.get_selection(), Some((4, 8)));
        }

        /// Below an unterminated last line is the buffer end. Upstream inserts
        /// no newline of its own there either.
        #[test]
        fn helix_paste_below_an_unterminated_last_line_appends() {
            let mut editor = helix_editor("foo");
            editor.move_to_position(1, false);
            editor.commit_cursor();
            editor.cut_buffer.set("bar\n", Granularity::CharWise);

            editor.run_edit_command(&EditCommand::PasteAtSelectionEdge {
                direction: Direction::Forward,
                count: 1,
                select_pasted: true,
            });

            assert_eq!(editor.get_buffer(), "foobar\n");
        }

        /// Pasting from select mode leaves the selection on the text it
        /// covered: untouched by a paste after it, pushed along by one before.
        /// Built head-first, so the shift has to keep the direction too.
        #[rstest]
        #[case::after(Direction::Forward, "foo barXY", (4, 7))]
        #[case::before(Direction::Backward, "foo XYbar", (6, 9))]
        fn helix_paste_without_select_pasted_keeps_the_selection(
            #[case] direction: Direction,
            #[case] buffer: &str,
            #[case] selection: (usize, usize),
        ) {
            let mut editor = helix_editor("foo bar");
            editor.line_buffer.set_cursor(Cursor::new(7, 4));
            editor.cut_buffer.set("XY", Granularity::CharWise);

            editor.run_edit_command(&EditCommand::PasteAtSelectionEdge {
                direction,
                count: 1,
                select_pasted: false,
            });

            assert_eq!(editor.get_buffer(), buffer);
            assert_eq!(editor.get_selection(), Some(selection));
            let cursor = editor.line_buffer.cursor();
            assert!(cursor.head() < cursor.anchor(), "direction is kept");
        }

        /// Pasted text arrives with `\n` line endings whatever its source
        /// used, as upstream rewrites them to the document's.
        #[rstest]
        #[case::paste(
            EditCommand::PasteAtSelectionEdge {
                direction: Direction::Forward,
                count: 1,
                select_pasted: true,
            },
            "fooa\nb\n"
        )]
        #[case::replace(EditCommand::ReplaceSelection { count: 1 }, "fa\nb\n")]
        fn helix_paste_normalizes_line_endings(#[case] command: EditCommand, #[case] buffer: &str) {
            let mut editor = helix_editor("foo");
            editor.line_buffer.set_cursor(Cursor::new(1, 3));
            editor.cut_buffer.set("a\r\nb\r", Granularity::CharWise);

            editor.run_edit_command(&command);

            assert_eq!(editor.get_buffer(), buffer);
        }

        /// A `LineWise` cut buffer, which vi's `yy` leaves without its
        /// terminator, pastes as the line it stands for. Reachable by
        /// switching edit mode.
        #[test]
        fn helix_paste_of_a_linewise_cut_buffer_pastes_a_line() {
            let mut editor = helix_editor("foo\nbaz");
            editor.move_to_position(1, false);
            editor.commit_cursor();
            editor.cut_buffer.set("bar", Granularity::LineWise);

            editor.run_edit_command(&EditCommand::PasteAtSelectionEdge {
                direction: Direction::Forward,
                count: 1,
                select_pasted: true,
            });

            assert_eq!(editor.get_buffer(), "foo\nbar\nbaz");
        }

        /// The `Space` commands of helix mode.
        #[cfg(feature = "system_clipboard")]
        mod system_clipboard {
            use super::*;
            use pretty_assertions::assert_eq;

            /// `foo bar` with `bar` selected and `content` on the system
            /// clipboard.
            fn editor_with_clipboard(content: &str) -> Editor {
                let mut editor = with_local_system_clipboard(helix_editor("foo bar"), content);
                editor.line_buffer.set_cursor(Cursor::new(4, 7));
                editor
            }

            /// `Space y` fills the system clipboard, leaves the register alone
            /// and keeps the selection, as `y` does.
            #[test]
            fn yank_fills_the_system_clipboard_only() {
                let mut editor = editor_with_clipboard("");
                editor.cut_buffer.set("reg", Granularity::CharWise);

                editor.run_edit_command(&EditCommand::CopySelectionSystem);

                assert_eq!(editor.system_clipboard.get().0, "bar");
                assert_eq!(editor.cut_buffer.get().0, "reg");
                assert_eq!(editor.get_selection(), Some((4, 7)));
            }

            /// `Space p`/`Space P` read the system clipboard, not the register.
            #[rstest]
            #[case::after(Direction::Forward, "foo barXY", (7, 9))]
            #[case::before(Direction::Backward, "foo XYbar", (4, 6))]
            fn paste_reads_the_system_clipboard(
                #[case] direction: Direction,
                #[case] buffer: &str,
                #[case] selection: (usize, usize),
            ) {
                let mut editor = editor_with_clipboard("XY");
                editor.cut_buffer.set("reg", Granularity::CharWise);

                run_on_system(
                    &mut editor,
                    EditCommand::PasteAtSelectionEdge {
                        direction,
                        count: 1,
                        select_pasted: true,
                    },
                );

                assert_eq!(editor.get_buffer(), buffer);
                assert_eq!(editor.get_selection(), Some(selection));
                assert_eq!(editor.cut_buffer.get().0, "reg");
            }

            /// `Space R` reads the system clipboard, not the register.
            #[test]
            fn replace_reads_the_system_clipboard() {
                let mut editor = editor_with_clipboard("XY");
                editor.cut_buffer.set("reg", Granularity::CharWise);

                run_on_system(&mut editor, EditCommand::ReplaceSelection { count: 1 });

                assert_eq!(editor.get_buffer(), "foo XY");
                assert_eq!(editor.get_selection(), Some((4, 6)));
                assert_eq!(editor.cut_buffer.get().0, "reg");
            }

            /// An empty clipboard must not turn `Space R` into a delete.
            #[test]
            fn replace_from_an_empty_clipboard_keeps_the_selection() {
                let mut editor = editor_with_clipboard("");

                run_on_system(&mut editor, EditCommand::ReplaceSelection { count: 1 });

                assert_eq!(editor.get_buffer(), "foo bar");
                assert_eq!(editor.get_selection(), Some((4, 7)));
            }
        }

        /// Helix `R`: the selection becomes the yanked text, which stays
        /// selected.
        #[rstest]
        #[case::once(1, "foo XY", (4, 6))]
        #[case::counted(2, "foo XYXY", (4, 8))]
        fn helix_replace_swaps_the_selection_and_selects_the_result(
            #[case] count: usize,
            #[case] buffer: &str,
            #[case] selection: (usize, usize),
        ) {
            let mut editor = helix_editor("foo bar");
            editor.line_buffer.set_cursor(Cursor::new(4, 7));
            editor.cut_buffer.set("XY", Granularity::CharWise);

            editor.run_edit_command(&EditCommand::ReplaceSelection { count });

            assert_eq!(editor.get_buffer(), buffer);
            assert_eq!(editor.get_selection(), Some(selection));
        }

        /// A host can build the command with any count. `str::repeat` panics
        /// when the length overflows, so the count is capped.
        #[rstest]
        #[case::replace(EditCommand::ReplaceSelection { count: usize::MAX })]
        #[case::paste(EditCommand::PasteAtSelectionEdge {
            direction: Direction::Forward,
            count: usize::MAX,
            select_pasted: true,
        })]
        fn a_counted_helix_paste_caps_an_absurd_count(#[case] command: EditCommand) {
            let mut editor = helix_editor("foo bar");
            editor.line_buffer.set_cursor(Cursor::new(4, 7));
            editor.cut_buffer.set("XY", Granularity::CharWise);

            editor.run_edit_command(&command);

            assert_eq!(editor.get_selection().map(|(s, e)| e - s), Some(2 * 65535));
        }

        /// The replacement is one undo step back to the original text.
        #[test]
        fn helix_replace_is_a_single_undo_step() {
            let mut editor = helix_editor("foo bar");
            editor.line_buffer.set_cursor(Cursor::new(4, 7));
            editor.cut_buffer.set("XY", Granularity::CharWise);

            editor.run_edit_command(&EditCommand::ReplaceSelection { count: 1 });
            editor.run_edit_command(&EditCommand::Undo);

            assert_eq!(editor.get_buffer(), "foo bar");
        }

        /// An empty cut buffer must not turn `R` into a delete.
        #[test]
        fn helix_replace_from_an_empty_cut_buffer_keeps_the_selection() {
            let mut editor = helix_editor("foo bar");
            editor.line_buffer.set_cursor(Cursor::new(4, 7));

            editor.run_edit_command(&EditCommand::ReplaceSelection { count: 1 });

            assert_eq!(editor.get_buffer(), "foo bar");
            assert_eq!(editor.get_selection(), Some((4, 7)));
        }
    }

    #[test]
    fn cut_word_forward_removes_range_and_yanks() {
        let mut editor = editor_with("foo bar baz");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Cut {
            target: word_start_fwd(),
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "bar baz");
        assert_eq!(editor.insertion_point(), 0);
        assert_eq!(editor.cut_buffer.get().0, "foo ");
    }

    #[test]
    fn cut_word_backward_removes_preceding_word() {
        let mut editor = editor_with("foo bar");
        editor.move_to_position(7, false); // end of buffer
        editor.run_edit_command(&EditCommand::Cut {
            target: MotionTarget::Word {
                kind: WordKind::Word,
                edge: WordEdge::Start,
                direction: Direction::Backward,
            },
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "foo ");
        assert_eq!(editor.insertion_point(), 4); // cursor lands at the range start
        assert_eq!(editor.cut_buffer.get().0, "bar");
    }

    #[test]
    fn copy_word_forward_yanks_without_editing() {
        let mut editor = editor_with("foo bar");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Copy {
            target: word_start_fwd(),
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), "foo bar"); // buffer untouched
        assert_eq!(editor.insertion_point(), 0); // cursor untouched
        assert_eq!(editor.cut_buffer.get().0, "foo ");
    }

    #[test]
    fn erase_word_forward_deletes_without_touching_register() {
        let mut editor = editor_with("foo bar baz");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Erase(word_start_fwd()));
        assert_eq!(editor.get_buffer(), "bar baz");
        assert_eq!(editor.insertion_point(), 0);
        assert_eq!(editor.cut_buffer.get().0, ""); // register left untouched
    }

    #[test]
    fn erase_find_forward_is_inclusive() {
        // op_end (inclusive forward find) must reach Erase through `operate`:
        // `dt`-style would stop short, but `Find { On }` eats through the 'b'.
        let mut editor = editor_with("foo bar baz");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Erase(find(
            'b',
            Direction::Forward,
            FindStop::On,
        )));
        assert_eq!(editor.get_buffer(), "ar baz"); // removed "foo b"
        assert_eq!(editor.insertion_point(), 0);
        assert_eq!(editor.cut_buffer.get().0, ""); // register left untouched
    }

    #[test]
    fn erase_grapheme_backward_over_multibyte() {
        // backward span (origin > op_end) across a 2-byte grapheme.
        let mut editor = editor_with("café"); // 'é' is [3,5)
        editor.move_to_position(5, false);
        editor.run_edit_command(&EditCommand::Erase(MotionTarget::Grapheme(
            Direction::Backward,
        )));
        assert_eq!(editor.get_buffer(), "caf");
        assert_eq!(editor.insertion_point(), 3);
        assert_eq!(editor.cut_buffer.get().0, ""); // register left untouched
    }

    /// `e` as a target: small-word end, forward.
    fn word_end_fwd() -> MotionTarget {
        MotionTarget::Word {
            kind: WordKind::Word,
            edge: WordEdge::End,
            direction: Direction::Forward,
        }
    }

    #[test]
    fn move_word_end_landing_follows_caret_geometry() {
        // The same `Word{End}` target lands differently by caret geometry: a
        // block caret (vi normal) rests *on* the last grapheme; a bar caret
        // (emacs / default) rests on the word's trailing boundary one past it.
        let mut block = vi_editor("foo bar", PromptViMode::Normal);
        block.move_to_position(0, false);
        block.run_edit_command(&EditCommand::Move(word_end_fwd()));
        assert_eq!(block.insertion_point(), 2); // on the second 'o'

        let mut bar = editor_with("foo bar"); // default = emacs, Between
        bar.move_to_position(0, false);
        bar.run_edit_command(&EditCommand::Move(word_end_fwd()));
        assert_eq!(bar.insertion_point(), 3); // trailing boundary, past the 'o'
    }

    #[test]
    fn cut_word_end_is_inclusive_of_last_char() {
        // vi `de`: same target as `e`, but the operator *consumes* the char the
        // motion lands on — so `de` from the start of "foo" deletes all of "foo".
        let mut editor = editor_with("foo bar");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::Cut {
            target: word_end_fwd(),
            granularity: Granularity::CharWise,
        });
        assert_eq!(editor.get_buffer(), " bar");
        assert_eq!(editor.cut_buffer.get().0, "foo");
    }

    // --- emacs word-command lowering (legacy `*Word*` sugar) -------------
    //
    // The `MoveWord*`/`CutWord*`/`CopyWord*` commands now lower onto the
    // `MotionTarget` verb path with `WordKind::Unicode`. These pin the two
    // properties that lowering could silently break: the emacs `M-f` "rest
    // after the word" fork, and that emacs words stay UAX-29 (contractions /
    // punctuation kept whole) rather than drifting to the vi class-word rule.

    /// Differential guard: every word command must, at *every* cursor position,
    /// produce exactly what the legacy `LineBuffer::*_index` spec produces. The
    /// `*_index` methods are still present (deleted only in a later step), so
    /// this compares the live command against the pre-migration definition
    /// across a sweep of positions — catching the position-dependent skips that
    /// the hand-picked single-position tests above missed.
    #[test]
    fn word_commands_match_legacy_spec_at_every_position() {
        let buffers = [
            "foo bar baz",
            "foo.bar baz",    // punctuation kept whole by UAX-29
            "can't stop now", // contraction
            "café résumé",    // multibyte graphemes
            "  lead trail  ", // leading / trailing whitespace
            "a",
            "",
        ];
        for buf in buffers {
            for pos in (0..=buf.len()).filter(|p| buf.is_char_boundary(*p)) {
                // Each entry: the command under test, and the resolver
                // expression it must agree with in this (default = emacs, bar)
                // editor. Move commands compare the landing position; cut/copy
                // compare the resulting (buffer, register). `wb` resolves a word
                // boundary the same way the commands' plumbing does, so this pins
                // that the dispatch/operate wiring stays faithful to `locate_word`.
                fn wb(lb: &LineBuffer, kind: WordKind, edge: WordEdge, fwd: bool) -> usize {
                    use crate::core_editor::word;
                    let dir = if fwd {
                        Direction::Forward
                    } else {
                        Direction::Backward
                    };
                    word::locate_word(lb.get_buffer(), lb.insertion_point(), kind, edge, dir)
                }
                #[allow(clippy::type_complexity)]
                let moves: &[(EditCommand, fn(&LineBuffer) -> usize)] = &[
                    (EditCommand::MoveWordLeft { select: false }, |lb| {
                        wb(lb, WordKind::Unicode, WordEdge::Start, false)
                    }),
                    (EditCommand::MoveBigWordLeft { select: false }, |lb| {
                        wb(lb, WordKind::LongWord, WordEdge::Start, false)
                    }),
                    // bar caret: forward word-end rests on the trailing boundary
                    (EditCommand::MoveWordRight { select: false }, |lb| {
                        wb(lb, WordKind::Unicode, WordEdge::End, true)
                    }),
                    (EditCommand::MoveWordRightStart { select: false }, |lb| {
                        wb(lb, WordKind::Unicode, WordEdge::Start, true)
                    }),
                    (EditCommand::MoveBigWordRightStart { select: false }, |lb| {
                        wb(lb, WordKind::LongWord, WordEdge::Start, true)
                    }),
                    (EditCommand::MoveBigWordRightEnd { select: false }, |lb| {
                        wb(lb, WordKind::LongWord, WordEdge::End, true)
                    }),
                ];
                for (cmd, legacy) in moves {
                    let mut got = editor_with(buf);
                    got.move_to_position(pos, false);
                    got.run_edit_command(cmd);
                    let mut spec = editor_with(buf);
                    spec.move_to_position(pos, false);
                    let target = legacy(&spec.line_buffer);
                    assert_eq!(
                        got.insertion_point(),
                        target,
                        "{cmd:?} at pos {pos} of {buf:?}"
                    );
                }

                // Cut/Copy commands: legacy consumed `lo..hi`. Cut compares the
                // resulting (buffer, register); Copy leaves the buffer and only
                // fills the register.
                #[allow(clippy::type_complexity)]
                let ops: &[(
                    EditCommand,
                    EditCommand,
                    fn(&LineBuffer, usize) -> (usize, usize),
                )] = &[
                    (
                        EditCommand::CutWordLeft,
                        EditCommand::CopyWordLeft,
                        |lb, ip| (wb(lb, WordKind::Unicode, WordEdge::Start, false), ip),
                    ),
                    (
                        EditCommand::CutBigWordLeft,
                        EditCommand::CopyBigWordLeft,
                        |lb, ip| (wb(lb, WordKind::LongWord, WordEdge::Start, false), ip),
                    ),
                    (
                        EditCommand::CutWordRight,
                        EditCommand::CopyWordRight,
                        |lb, ip| (ip, wb(lb, WordKind::Unicode, WordEdge::End, true)),
                    ),
                    (
                        EditCommand::CutBigWordRight,
                        EditCommand::CopyBigWordRight,
                        |lb, ip| (ip, wb(lb, WordKind::LongWord, WordEdge::End, true)),
                    ),
                    (
                        EditCommand::CutWordRightToNext,
                        EditCommand::CopyWordRightToNext,
                        |lb, ip| (ip, wb(lb, WordKind::Unicode, WordEdge::Start, true)),
                    ),
                    (
                        EditCommand::CutBigWordRightToNext,
                        EditCommand::CopyBigWordRightToNext,
                        |lb, ip| (ip, wb(lb, WordKind::LongWord, WordEdge::Start, true)),
                    ),
                ];
                for (cut_cmd, copy_cmd, legacy) in ops {
                    // Cut
                    let mut got = editor_with(buf);
                    got.move_to_position(pos, false);
                    got.run_edit_command(cut_cmd);
                    let mut spec = editor_with(buf);
                    spec.move_to_position(pos, false);
                    let (lo, hi) = legacy(&spec.line_buffer, pos);
                    spec.cut_range(lo..hi);
                    let got_pair = (got.get_buffer().to_string(), got.cut_buffer.get().0);
                    let spec_pair = (spec.get_buffer().to_string(), spec.cut_buffer.get().0);
                    assert_eq!(got_pair, spec_pair, "{cut_cmd:?} at pos {pos} of {buf:?}");

                    // Copy: buffer untouched, register == legacy slice.
                    let mut got = editor_with(buf);
                    got.move_to_position(pos, false);
                    got.run_edit_command(copy_cmd);
                    assert_eq!(got.get_buffer(), buf, "{copy_cmd:?} touched buffer");
                    let expect = buf.get(lo..hi).unwrap_or("");
                    assert_eq!(
                        got.cut_buffer.get().0,
                        expect,
                        "{copy_cmd:?} at pos {pos} of {buf:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn move_word_right_rests_after_word_like_emacs_meta_f() {
        // emacs `M-f`: the bar lands *after* "foo" (byte 3), not *on* its last
        // char (byte 2, where a bare `e`/`Move(End)` would stop).
        let mut editor = editor_with("foo bar");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::MoveWordRight { select: false });
        assert_eq!(editor.insertion_point(), 3);
    }

    #[test]
    fn move_word_right_keeps_contraction_whole() {
        // UAX-29 keeps "can't" one word, so `M-f` skips past the apostrophe to
        // byte 5; a vi class-word would have stopped on the `'` at byte 3.
        let mut editor = editor_with("can't stop");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::MoveWordRight { select: false });
        assert_eq!(editor.insertion_point(), 5);
    }

    #[test]
    fn cut_word_right_consumes_whole_contraction() {
        // emacs `M-d` over "can't" removes the whole contraction (bytes 0..5),
        // leaving " stop" — a class-word `dw` would cut only "can" (0..3).
        let mut editor = editor_with("can't stop");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::CutWordRight);
        assert_eq!(editor.get_buffer(), " stop");
        assert_eq!(editor.cut_buffer.get().0, "can't");
    }

    #[test]
    fn move_word_right_with_select_extends_anchor() {
        // The `select` flag maps to Extend: anchor stays at the origin while the
        // head travels to the after-word rest position.
        let mut editor = editor_with("foo bar");
        editor.move_to_position(0, false);
        editor.run_edit_command(&EditCommand::MoveWordRight { select: true });
        assert_eq!(editor.insertion_point(), 3);
        assert_eq!(editor.get_selection(), Some((0, 3)));
    }

    // emacs forward-word completes the *current* word with no skip — the case a
    // vi-`e` verb path gets wrong. Pin the cursor-inside-word positions that the
    // word-start-only tests above can't see.

    #[test]
    fn move_word_right_from_midword_completes_current_word() {
        // `M-f` from byte 2 (between the o's of "foo") rests at 3 (after "foo"),
        // NOT 7 (which is where the vi-`e` skip would land).
        let mut editor = editor_with("foo bar");
        editor.move_to_position(2, false);
        editor.run_edit_command(&EditCommand::MoveWordRight { select: false });
        assert_eq!(editor.insertion_point(), 3);
    }

    #[test]
    fn cut_word_right_from_midword_consumes_rest_of_word() {
        // `M-d` from byte 2 in "foo bar" kills only "o" (the rest of "foo"),
        // leaving "fo bar" — a vi-`e` skip would have eaten "o bar".
        let mut editor = editor_with("foo bar");
        editor.move_to_position(2, false);
        editor.run_edit_command(&EditCommand::CutWordRight);
        assert_eq!(editor.get_buffer(), "fo bar");
        assert_eq!(editor.cut_buffer.get().0, "o");
    }

    #[test]
    fn cut_big_word_right_from_midword_consumes_rest_of_word() {
        let mut editor = editor_with("foo.bar baz");
        editor.move_to_position(2, false); // inside "foo.bar" (one big WORD)
        editor.run_edit_command(&EditCommand::CutBigWordRight);
        assert_eq!(editor.get_buffer(), "fo baz");
        assert_eq!(editor.cut_buffer.get().0, "o.bar");
    }

    // --- migration characterization -------------------------------------
    //
    // The new `MotionTarget` verbs must have the *same buffer effect* as the
    // dedicated commands they replace — the old command is the spec. These
    // assert `new == old` so they need no hand-computed vim semantics. They
    // pass on the pre-migration code, so they retroactively prove C1's `0`/`$`
    // re-lowering was behavior-preserving and *gate* C2's `f`/`t` re-lowering:
    // they must stay green after the motions emit `Cut/Move(Find)`.

    /// Run `cmd` on `buffer` from `cursor`; return (buffer, cursor, cut text).
    fn outcome(
        buffer: &str,
        cursor: usize,
        cmd: &EditCommand,
    ) -> (String, usize, Option<(usize, usize)>, String) {
        let mut editor = editor_with(buffer);
        editor.move_to_position(cursor, false);
        editor.run_edit_command(cmd);
        (
            editor.get_buffer().to_string(),
            editor.insertion_point(),
            editor.get_selection(),
            editor.cut_buffer.get().0,
        )
    }

    /// Assert two commands have identical effect from the same starting point.
    fn equivalent(buffer: &str, cursor: usize, new: &EditCommand, old: &EditCommand) {
        assert_eq!(outcome(buffer, cursor, new), outcome(buffer, cursor, old));
    }

    fn find(ch: char, direction: Direction, stop: FindStop) -> MotionTarget {
        MotionTarget::Find {
            ch,
            direction,
            stop,
        }
    }

    // C1 backfill: `0`/`$` line edges vs the dedicated line cut/copy commands.

    #[test]
    fn cut_line_edge_matches_dedicated_line_cuts() {
        // `d$` and `d0` on a single line.
        equivalent(
            "foo bar",
            2,
            &EditCommand::Cut {
                target: MotionTarget::LineEdge(Direction::Forward),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CutToLineEnd,
        );
        equivalent(
            "foo bar",
            4,
            &EditCommand::Cut {
                target: MotionTarget::LineEdge(Direction::Backward),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CutFromLineStart,
        );
    }

    #[test]
    fn copy_line_edge_matches_dedicated_line_copies() {
        equivalent(
            "foo bar",
            2,
            &EditCommand::Copy {
                target: MotionTarget::LineEdge(Direction::Forward),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CopyToLineEnd,
        );
        equivalent(
            "foo bar",
            4,
            &EditCommand::Copy {
                target: MotionTarget::LineEdge(Direction::Backward),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CopyFromLineStart,
        );
    }

    #[test]
    fn cut_line_edge_forward_stops_at_newline() {
        // The riskiest C1 claim: on a multiline buffer `d$` must cut only to the
        // `\n`, matching `CutToLineEnd` — not run to the buffer end.
        equivalent(
            "ab\ncd",
            0,
            &EditCommand::Cut {
                target: MotionTarget::LineEdge(Direction::Forward),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CutToLineEnd,
        );
        let (buffer, cursor, _selection, cut) = outcome(
            "ab\ncd",
            0,
            &EditCommand::Cut {
                target: MotionTarget::LineEdge(Direction::Forward),
                granularity: Granularity::CharWise,
            },
        );
        assert_eq!(buffer, "\ncd");
        assert_eq!(cursor, 0);
        assert_eq!(cut, "ab");
    }

    // C3 gate: `gg`/`G` (BufferEdge) vs the dedicated MoveToStart/MoveToEnd.
    // BufferEdge ignores line breaks — it goes to the buffer edge, not a line
    // edge — so these also confirm the multiline behavior.

    #[test]
    fn move_buffer_edge_matches_move_to_start_end() {
        equivalent(
            "foo bar",
            3,
            &EditCommand::Move(MotionTarget::BufferEdge(Direction::Backward)),
            &EditCommand::MoveToStart { select: false },
        );
        equivalent(
            "foo bar",
            3,
            &EditCommand::Move(MotionTarget::BufferEdge(Direction::Forward)),
            &EditCommand::MoveToEnd { select: false },
        );
    }

    #[test]
    fn extend_buffer_edge_matches_move_to_start_end_selecting() {
        // visual `gg`/`G` — the selection must match too (now compared by `outcome`)
        equivalent(
            "foo bar",
            3,
            &EditCommand::Extend(MotionTarget::BufferEdge(Direction::Backward)),
            &EditCommand::MoveToStart { select: true },
        );
        equivalent(
            "foo bar",
            3,
            &EditCommand::Extend(MotionTarget::BufferEdge(Direction::Forward)),
            &EditCommand::MoveToEnd { select: true },
        );
    }

    #[test]
    fn buffer_edge_spans_lines() {
        // from the second line, `gg` lands at buffer start (not the line start)
        // and `G` at buffer end.
        equivalent(
            "ab\ncd",
            4,
            &EditCommand::Move(MotionTarget::BufferEdge(Direction::Backward)),
            &EditCommand::MoveToStart { select: false },
        );
        equivalent(
            "ab\ncd",
            0,
            &EditCommand::Move(MotionTarget::BufferEdge(Direction::Forward)),
            &EditCommand::MoveToEnd { select: false },
        );
    }

    // C2 gate: `f`/`t`/`F`/`T` (Find) vs the dedicated char-search commands.

    #[test]
    fn cut_find_forward_on_matches_cut_right_until() {
        // df b
        equivalent(
            "foo bar baz",
            0,
            &EditCommand::Cut {
                target: find('b', Direction::Forward, FindStop::On),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CutRightUntil('b'),
        );
    }

    #[test]
    fn cut_find_forward_before_matches_cut_right_before() {
        // dt b
        equivalent(
            "foo bar baz",
            0,
            &EditCommand::Cut {
                target: find('b', Direction::Forward, FindStop::Before),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CutRightBefore('b'),
        );
    }

    #[test]
    fn cut_find_backward_on_matches_cut_left_until() {
        // dF o (cursor at end of buffer)
        equivalent(
            "foo bar baz",
            11,
            &EditCommand::Cut {
                target: find('o', Direction::Backward, FindStop::On),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CutLeftUntil('o'),
        );
    }

    #[test]
    fn cut_find_backward_before_matches_cut_left_before() {
        // dT o
        equivalent(
            "foo bar baz",
            11,
            &EditCommand::Cut {
                target: find('o', Direction::Backward, FindStop::Before),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CutLeftBefore('o'),
        );
    }

    #[test]
    fn cut_find_absent_char_is_noop() {
        equivalent(
            "foo bar",
            0,
            &EditCommand::Cut {
                target: find('z', Direction::Forward, FindStop::On),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CutRightUntil('z'),
        );
    }

    #[test]
    fn copy_find_forward_matches_copy_right_until() {
        equivalent(
            "foo bar baz",
            0,
            &EditCommand::Copy {
                target: find('b', Direction::Forward, FindStop::On),
                granularity: Granularity::CharWise,
            },
            &EditCommand::CopyRightUntil('b'),
        );
    }

    #[test]
    fn move_find_forward_matches_move_right_until() {
        // Guards the `f`-vs-`;` two-path divergence: bare `f` (which will emit
        // `Move(Find)`) must land where the replay path `;` lands — and `;`
        // keeps using `MoveRightUntil`.
        equivalent(
            "foo bar baz",
            0,
            &EditCommand::Move(find('b', Direction::Forward, FindStop::On)),
            &EditCommand::MoveRightUntil {
                c: 'b',
                select: false,
            },
        );
    }

    // The remaining three `Move` corners gate C2(b): `;`/`,` replay re-emits
    // `Move(stored Find)`, and `,` reverses the stored direction. Proving each
    // `Move(Find{..})` matches the dedicated `Move*Until`/`Move*Before` it
    // replaces means the replay migration preserves where the cursor lands —
    // including the reversed (`,`) direction.

    #[test]
    fn move_find_forward_before_matches_move_right_before() {
        // bare `;` after `t`
        equivalent(
            "foo bar baz",
            0,
            &EditCommand::Move(find('b', Direction::Forward, FindStop::Before)),
            &EditCommand::MoveRightBefore {
                c: 'b',
                select: false,
            },
        );
    }

    #[test]
    fn move_find_backward_on_matches_move_left_until() {
        // bare `;` after `F`, and the `,`-reverse of `f`
        equivalent(
            "foo bar baz",
            11,
            &EditCommand::Move(find('o', Direction::Backward, FindStop::On)),
            &EditCommand::MoveLeftUntil {
                c: 'o',
                select: false,
            },
        );
    }

    #[test]
    fn move_find_backward_before_matches_move_left_before() {
        // bare `;` after `T`, and the `,`-reverse of `t`
        equivalent(
            "foo bar baz",
            11,
            &EditCommand::Move(find('o', Direction::Backward, FindStop::Before)),
            &EditCommand::MoveLeftBefore {
                c: 'o',
                select: false,
            },
        );
    }
}
