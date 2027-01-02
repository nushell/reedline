use super::command::{parse_command, Command};
use super::motion::{parse_motion, Motion};
use crate::{
    core_editor::MAX_COUNT,
    edit_mode::{push_count_digit, vi::ViMode},
    EditCommand, ReedlineEvent, Vi,
};
use std::iter::Peekable;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ReedlineOption {
    Event(ReedlineEvent),
    Edit(EditCommand),
    Incomplete,
}

impl ReedlineOption {
    pub(super) fn into_reedline_event(self) -> Option<ReedlineEvent> {
        match self {
            ReedlineOption::Event(event) => Some(event),
            ReedlineOption::Edit(edit) => Some(ReedlineEvent::Edit(vec![edit])),
            ReedlineOption::Incomplete => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ParseResult<T> {
    Valid(T),
    Incomplete,
    Invalid,
}

impl<T> ParseResult<T> {
    fn is_invalid(&self) -> bool {
        match self {
            ParseResult::Valid(_) => false,
            ParseResult::Incomplete => false,
            ParseResult::Invalid => true,
        }
    }
}

/// The register a `"x` prefix names for the command after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Register {
    /// No prefix: the cut buffer, vim's unnamed register.
    Unnamed,
    /// `"+` or `"*`: the system clipboard.
    ///
    /// Vim tells the two apart on X11 only, where `"*` is the primary
    /// selection. Reedline's clipboard backend has the clipboard alone, so
    /// both name it, as they do in vim everywhere else.
    #[cfg(feature = "system_clipboard")]
    System,
    /// Any other name: a register reedline does not have.
    ///
    /// The command it prefixes is parsed to its end and then dropped. Running
    /// it on the cut buffer instead would do what the prefix was typed to
    /// prevent: `"_dd` exists to delete without touching the cut buffer.
    #[cfg(feature = "system_clipboard")]
    Unsupported,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ParsedViSequence {
    multiplier: Option<usize>,
    register: ParseResult<Register>,
    command: Option<Command>,
    count: Option<usize>,
    motion: ParseResult<Motion>,
}

impl ParsedViSequence {
    pub(super) fn is_valid(&self) -> bool {
        !self.motion.is_invalid() && !self.register.is_invalid()
    }

    pub(super) fn is_complete(&self, mode: ViMode) -> bool {
        assert!(mode == ViMode::Normal || mode == ViMode::Visual);
        if self.register == ParseResult::Incomplete {
            return false;
        }
        match (&self.command, &self.motion) {
            (None, ParseResult::Valid(_)) => true,
            (Some(Command::Incomplete), _) => false,
            (Some(cmd), ParseResult::Incomplete)
                if !cmd.requires_motion() || mode == ViMode::Visual =>
            {
                true
            }
            (Some(_), ParseResult::Valid(_)) => true,
            (Some(cmd), ParseResult::Incomplete) if cmd.requires_motion() => false,
            _ => false,
        }
    }

    /// Combine `multiplier` and `count` as vim only considers the product
    ///
    /// Default return value: 1
    ///
    /// ### Note:
    ///
    /// <https://github.com/vim/vim/blob/140f6d0eda7921f2f0b057ec38ed501240903fc3/runtime/doc/motion.txt#L64-L70>
    fn total_multiplier(&self) -> usize {
        self.multiplier
            .unwrap_or(1)
            .saturating_mul(self.count.unwrap_or(1))
            .min(MAX_COUNT)
    }

    /// Whether the sequence named a register reedline does not have, and is
    /// dropped once complete.
    fn is_dropped(&self) -> bool {
        #[cfg(feature = "system_clipboard")]
        {
            self.register == ParseResult::Valid(Register::Unsupported)
        }
        #[cfg(not(feature = "system_clipboard"))]
        {
            false
        }
    }

    pub(super) fn changes_mode(&self, mode: ViMode) -> Option<ViMode> {
        if self.is_dropped() {
            return None;
        }
        match (&self.command, &self.motion) {
            (Some(Command::EnterViInsert), ParseResult::Incomplete)
            | (Some(Command::EnterViAppend), ParseResult::Incomplete)
            | (Some(Command::NewlineAbove), ParseResult::Incomplete)
            | (Some(Command::NewlineBelow), ParseResult::Incomplete)
            | (Some(Command::ChangeToLineEnd), ParseResult::Incomplete)
            | (Some(Command::AppendToEnd), ParseResult::Incomplete)
            | (Some(Command::PrependToStart), ParseResult::Incomplete)
            | (Some(Command::RewriteCurrentLine), ParseResult::Incomplete)
            | (Some(Command::SubstituteCharWithInsert), ParseResult::Incomplete)
            | (Some(Command::HistorySearch), ParseResult::Incomplete)
            | (Some(Command::Change), ParseResult::Valid(_)) => Some(ViMode::Insert),
            (Some(Command::Change), ParseResult::Incomplete) if mode == ViMode::Visual => {
                Some(ViMode::Insert)
            }
            (Some(Command::Delete), ParseResult::Incomplete)
            | (Some(Command::Lowercase), ParseResult::Incomplete)
            | (Some(Command::Uppercase), ParseResult::Incomplete)
            | (Some(Command::Switchcase), ParseResult::Incomplete)
                if mode == ViMode::Visual =>
            {
                Some(ViMode::Normal)
            }
            // `r<char>` in Visual replaces and returns to Normal; without this it
            // would fall through to `None` and leave the editor stuck in Visual.
            (Some(Command::ReplaceChar(_)), _) if mode == ViMode::Visual => Some(ViMode::Normal),
            (Some(Command::ChangeTextObject { .. }), _) => Some(ViMode::Insert),
            (Some(Command::Delete), ParseResult::Incomplete)
            | (Some(Command::DeleteChar), ParseResult::Incomplete)
            | (Some(Command::DeleteToEnd), ParseResult::Incomplete)
            | (Some(Command::DeleteCharBackward), ParseResult::Incomplete)
            | (Some(Command::Delete), ParseResult::Valid(_))
            | (Some(Command::DeleteChar), ParseResult::Valid(_))
            | (Some(Command::DeleteToEnd), ParseResult::Valid(_))
            | (Some(Command::Yank), ParseResult::Valid(_))
            | (Some(Command::Yank), ParseResult::Incomplete)
            | (Some(Command::DeleteTextObject { .. }), _)
            | (Some(Command::YankTextObject { .. }), _) => Some(ViMode::Normal),
            _ => None,
        }
    }

    /// Whether the sequence runs its command against the system clipboard.
    fn names_system_register(&self) -> bool {
        match self.register {
            #[cfg(feature = "system_clipboard")]
            ParseResult::Valid(Register::System) => true,
            _ => false,
        }
    }

    /// Lower a command to the events it runs, and record it for `.` unless
    /// there is nothing to repeat.
    fn run_change(&self, vi_state: &mut Vi, raw_events: Vec<ReedlineOption>) -> ReedlineEvent {
        let change = Change {
            raw_events,
            count: self.total_multiplier(),
            system_register: self.names_system_register(),
        };
        let events = change.lower();
        if events != ReedlineEvent::None {
            vi_state.previous = Some(change);
        }
        events
    }

    /// Run the last change again for `.`.
    ///
    /// As in vim, a count takes the place of the one the change had, and the
    /// next `.` keeps it, as it does a register. The two are never multiplied: `99999x` then `99999.`
    /// would be billions of cuts.
    fn repeat_change(&self, vi_state: &mut Vi) -> ReedlineEvent {
        let Some(previous) = vi_state.previous.as_mut() else {
            return ReedlineEvent::None;
        };
        if self.multiplier.is_some() {
            previous.count = self.total_multiplier();
        }
        previous.system_register |= self.names_system_register();
        previous.lower()
    }

    pub(super) fn to_reedline_event(&self, vi_state: &mut Vi) -> ReedlineEvent {
        if self.is_dropped() {
            return ReedlineEvent::None;
        }
        match (&self.multiplier, &self.command, &self.count, &self.motion) {
            (_, Some(Command::RepeatLastAction), None, ParseResult::Incomplete) => {
                self.repeat_change(vi_state)
            }
            (_, Some(command), None, ParseResult::Incomplete) => {
                let raw_events = command.to_reedline(vi_state);
                self.run_change(vi_state, raw_events)
            }
            // This case handles all combinations of commands and motions that could exist
            (_, Some(command), _, ParseResult::Valid(motion)) => {
                match command.to_reedline_with_motion(motion, vi_state) {
                    Some(raw_events) => self.run_change(vi_state, raw_events),
                    None => ReedlineEvent::None,
                }
            }
            // A bare motion has nothing to do with a register, and vim ignores
            // the prefix there too.
            (_, None, _, ParseResult::Valid(motion)) => {
                repeat_events(motion.to_reedline(vi_state), self.total_multiplier())
            }
            _ => ReedlineEvent::None,
        }
    }
}

/// `raw_events` run `count` times over.
fn repeat_events(raw_events: Vec<ReedlineOption>, count: usize) -> ReedlineEvent {
    let events = raw_events
        .into_iter()
        .filter_map(ReedlineOption::into_reedline_event)
        .collect::<Vec<ReedlineEvent>>();

    if events.is_empty() || events.contains(&ReedlineEvent::None) {
        // TODO: Clarify if the `contains(ReedlineEvent::None)` path is relevant
        ReedlineEvent::None
    } else {
        ReedlineEvent::Multiple(events).repeated(count)
    }
}

/// A command as it was typed, before its count is applied.
///
/// This is what `.` keeps, and not the events the command ran: those have the
/// count worked in, so a new count could only multiply them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Change {
    raw_events: Vec<ReedlineOption>,
    count: usize,
    system_register: bool,
}

impl Change {
    /// Lower the raw events with their count and their register.
    ///
    /// A counted cut is one cut in vim, thus an edit command that cuts comes
    /// out once, carrying the count in an [`EditCommand::Repeat`]: three
    /// separate cuts for `3x` would each replace the cut buffer with their own
    /// character. On the system clipboard every edit command is lowered that
    /// way. Anything else, such as `2p`, is repeated as it is.
    fn lower(&self) -> ReedlineEvent {
        let count = self.count;
        let in_a_repeat = |event: &ReedlineOption| match event {
            ReedlineOption::Edit(command) => self.system_register || carries_count(command),
            _ => false,
        };
        let events = if count > 1 && self.raw_events.iter().any(in_a_repeat) {
            let events = self
                .raw_events
                .iter()
                .cloned()
                .filter_map(|event| match event {
                    ReedlineOption::Edit(command) => {
                        Some(ReedlineEvent::Edit(vec![EditCommand::Repeat {
                            count,
                            command: Box::new(command),
                        }]))
                    }
                    other => other.into_reedline_event(),
                })
                .collect();
            ReedlineEvent::Multiple(events)
        } else {
            repeat_events(self.raw_events.clone(), count)
        };
        #[cfg(feature = "system_clipboard")]
        if self.system_register {
            return on_system_clipboard(events);
        }
        events
    }
}

pub(super) fn parse_number<'iter, I>(input: &mut Peekable<I>) -> Option<usize>
where
    I: Iterator<Item = &'iter char>,
{
    match input.peek() {
        Some('0') => None,
        Some(x) if x.is_ascii_digit() => {
            let mut count = None;
            while let Some(&c) = input.peek() {
                if let Some(d) = c.to_digit(10) {
                    let _ = input.next();
                    count = Some(push_count_digit(count, d));
                } else {
                    break;
                }
            }
            count
        }
        _ => None,
    }
}

/// Parse a `"x` register prefix.
///
/// Only the system clipboard registers exist, so without `system_clipboard`
/// the `"` is left for the rest of the parse to reject, rather than held as a
/// prefix that could only swallow the next key. Any other register name
/// takes its command with it, see [`Register::Unsupported`].
fn parse_register<'iter, I>(input: &mut Peekable<I>) -> ParseResult<Register>
where
    I: Iterator<Item = &'iter char>,
{
    #[cfg(feature = "system_clipboard")]
    if input.next_if(|c| **c == '"').is_some() {
        return match input.next() {
            Some('+' | '*') => ParseResult::Valid(Register::System),
            Some(_) => ParseResult::Valid(Register::Unsupported),
            None => ParseResult::Incomplete,
        };
    }
    #[cfg(not(feature = "system_clipboard"))]
    let _ = input;
    ParseResult::Valid(Register::Unnamed)
}

/// Whether a count on `command` makes it one longer command, and not several.
fn carries_count(command: &EditCommand) -> bool {
    command.takes_count()
        || matches!(
            command,
            EditCommand::CutFromLineNonBlankStart
                | EditCommand::CutSelection { .. }
                | EditCommand::CutTextObject { .. }
        )
}

/// Wrap every edit command in `event` in [`EditCommand::OnSystemClipboard`].
///
/// A command that is wrapped already stays as it is: `".` replays a
/// sequence that named the register itself.
#[cfg(feature = "system_clipboard")]
fn on_system_clipboard(event: ReedlineEvent) -> ReedlineEvent {
    match event {
        ReedlineEvent::Edit(commands) => ReedlineEvent::Edit(
            commands
                .into_iter()
                .map(|command| match command {
                    EditCommand::OnSystemClipboard(_) => command,
                    command => EditCommand::OnSystemClipboard(Box::new(command)),
                })
                .collect(),
        ),
        ReedlineEvent::Multiple(events) => {
            ReedlineEvent::Multiple(events.into_iter().map(on_system_clipboard).collect())
        }
        other => other,
    }
}

pub(super) fn parse<'iter, I>(mode: ViMode, input: &mut Peekable<I>) -> ParsedViSequence
where
    I: Iterator<Item = &'iter char>,
{
    let before_register = parse_number(input);
    let register = parse_register(input);
    // Vim takes a count on either side of the register and multiplies them
    // (`nv_regname` keeps the first as `opcount`). Without a register the
    // second parse finds no digits left.
    let multiplier = match (before_register, parse_number(input)) {
        (None, None) => None,
        (before, after) => Some(before.unwrap_or(1).saturating_mul(after.unwrap_or(1))),
    };
    let command = parse_command(mode, input);
    let count = parse_number(input);
    let motion = parse_motion(input, command.as_ref().and_then(Command::whole_line_char));

    ParsedViSequence {
        multiplier,
        register,
        command,
        count,
        motion,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Direction, FindStop, Granularity, MotionTarget, TextObject, TextObjectBracket,
        TextObjectQuote, TextObjectScope, TextObjectType, WordEdge, WordKind,
    };
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    fn vi_parse(input: &[char]) -> ParsedViSequence {
        parse(ViMode::Normal, &mut input.iter().peekable())
    }

    /// A `Word` motion target, for the parameterized verb cases below.
    fn word(kind: WordKind, edge: WordEdge, direction: Direction) -> MotionTarget {
        MotionTarget::Word {
            kind,
            edge,
            direction,
        }
    }

    /// A `Find` motion target (`f`/`t`/`F`/`T`), for the verb cases below.
    fn find(ch: char, direction: Direction, stop: FindStop) -> MotionTarget {
        MotionTarget::Find {
            ch,
            direction,
            stop,
        }
    }

    /// The one edit event a counted cut lowers to.
    fn repeat(count: usize, command: EditCommand) -> ReedlineEvent {
        ReedlineEvent::Edit(vec![EditCommand::Repeat {
            count,
            command: Box::new(command),
        }])
    }

    /// The event a motion or command with a count of 2 comes out as.
    fn twice(event: ReedlineEvent) -> ReedlineEvent {
        ReedlineEvent::Repeat {
            count: 2,
            event: Box::new(ReedlineEvent::Multiple(vec![event])),
        }
    }

    /// The text object a `<verb>i<char>` / `<verb>a<char>` sequence builds.
    /// The vi path always searches forward when nothing surrounds the cursor.
    fn text_object(scope: TextObjectScope, object_type: TextObjectType) -> TextObject {
        TextObject {
            scope,
            object_type,
            check_next: true,
        }
    }

    #[test]
    fn test_delete_char_backward() {
        let input = ['X'];
        let output = vi_parse(&input);
        assert_eq!(
            output,
            ParsedViSequence {
                multiplier: None,
                register: ParseResult::Valid(Register::Unnamed),
                command: Some(Command::DeleteCharBackward),
                count: None,
                motion: ParseResult::Incomplete,
            }
        );
    }

    #[test]
    fn test_two_delete_char_backward() {
        let input = ['2', 'X'];
        let output = vi_parse(&input);
        assert_eq!(
            output,
            ParsedViSequence {
                multiplier: Some(2),
                register: ParseResult::Valid(Register::Unnamed),
                command: Some(Command::DeleteCharBackward),
                count: None,
                motion: ParseResult::Incomplete,
            }
        );
    }

    #[test]
    fn oversized_count_saturates_instead_of_overflowing() {
        // 20 digits overflow usize; the count clamps like helix does.
        let mut input: Vec<char> = "99999999999999999999".chars().collect();
        input.push('x');
        let output = vi_parse(&input);
        assert_eq!(output.multiplier, Some(u16::MAX as usize));
        assert_eq!(output.command, Some(Command::DeleteChar));
    }

    #[test]
    fn count_product_is_capped() {
        let input: Vec<char> = "99999d99999w".chars().collect();
        let output = vi_parse(&input);
        assert_eq!(output.total_multiplier(), u16::MAX as usize);
    }

    #[test]
    fn oversized_count_product_does_not_blow_up_dispatch() {
        let input: Vec<char> = "99999d99999w".chars().collect();
        let output = vi_parse(&input);
        match output.to_reedline_event(&mut Vi::default()) {
            ReedlineEvent::Multiple(events) => assert!(events.len() <= u16::MAX as usize),
            other => panic!("expected a bounded Multiple, got {other:?}"),
        }
    }

    #[test]
    fn test_delete_without_motion() {
        let input = ['d'];
        let output = vi_parse(&input);

        assert_eq!(
            output,
            ParsedViSequence {
                multiplier: None,
                register: ParseResult::Valid(Register::Unnamed),
                command: Some(Command::Delete),
                count: None,
                motion: ParseResult::Incomplete,
            }
        );
        assert_eq!(output.is_valid(), true);
        assert_eq!(output.is_complete(ViMode::Normal), false);
        assert_eq!(output.is_complete(ViMode::Visual), true);
    }

    #[test]
    fn replace_char_in_visual_returns_to_normal() {
        // Regression: `r<char>` in Visual had no `changes_mode` arm, so it fell
        // through to `None` and left the editor stuck in Visual forever.
        let output = vi_parse(&['r', 'k']);
        assert_eq!(output.command, Some(Command::ReplaceChar('k')));
        assert_eq!(output.changes_mode(ViMode::Visual), Some(ViMode::Normal));
        // Normal-mode `r` does not change mode.
        assert_eq!(output.changes_mode(ViMode::Normal), None);
    }

    #[test]
    fn test_delete_word() {
        let input = ['d', 'w'];
        let output = vi_parse(&input);

        assert_eq!(
            output,
            ParsedViSequence {
                multiplier: None,
                register: ParseResult::Valid(Register::Unnamed),
                command: Some(Command::Delete),
                count: None,
                motion: ParseResult::Valid(Motion::NextWord),
            }
        );
        assert_eq!(output.is_valid(), true);
        assert_eq!(output.is_complete(ViMode::Normal), true);
        assert_eq!(output.is_complete(ViMode::Visual), true);
    }

    #[test]
    fn test_two_delete_without_motion() {
        let input = ['2', 'd'];
        let output = vi_parse(&input);

        assert_eq!(
            output,
            ParsedViSequence {
                multiplier: Some(2),
                register: ParseResult::Valid(Register::Unnamed),
                command: Some(Command::Delete),
                count: None,
                motion: ParseResult::Incomplete,
            }
        );
        assert_eq!(output.is_valid(), true);
        // in visual mode vim ignores the multiplier,
        // so we can accept this as valid even there
        assert_eq!(output.is_complete(ViMode::Normal), false);
        assert_eq!(output.is_complete(ViMode::Visual), true);
    }

    #[test]
    fn test_two_delete_word() {
        let input = ['2', 'd', 'w'];
        let output = vi_parse(&input);

        assert_eq!(
            output,
            ParsedViSequence {
                multiplier: Some(2),
                register: ParseResult::Valid(Register::Unnamed),
                command: Some(Command::Delete),
                count: None,
                motion: ParseResult::Valid(Motion::NextWord),
            }
        );
        assert_eq!(output.is_valid(), true);
        assert_eq!(output.is_complete(ViMode::Normal), true);
        assert_eq!(output.is_complete(ViMode::Visual), true);
    }

    #[test]
    fn test_two_delete_two_word() {
        let input = ['2', 'd', '2', 'w'];
        let output = vi_parse(&input);

        assert_eq!(
            output,
            ParsedViSequence {
                multiplier: Some(2),
                register: ParseResult::Valid(Register::Unnamed),
                command: Some(Command::Delete),
                count: Some(2),
                motion: ParseResult::Valid(Motion::NextWord),
            }
        );
        assert_eq!(output.is_valid(), true);
        assert_eq!(output.is_complete(ViMode::Normal), true);
        assert_eq!(output.is_complete(ViMode::Visual), true);
    }

    #[test]
    fn test_two_delete_twenty_word() {
        let input = ['2', 'd', '2', '0', 'w'];
        let output = vi_parse(&input);

        assert_eq!(
            output,
            ParsedViSequence {
                multiplier: Some(2),
                register: ParseResult::Valid(Register::Unnamed),
                command: Some(Command::Delete),
                count: Some(20),
                motion: ParseResult::Valid(Motion::NextWord),
            }
        );
        assert_eq!(output.is_valid(), true);
        assert_eq!(output.is_complete(ViMode::Normal), true);
        assert_eq!(output.is_complete(ViMode::Visual), true);
    }

    #[test]
    fn test_two_delete_two_lines() {
        let input = ['2', 'd', 'd'];
        let output = vi_parse(&input);

        assert_eq!(
            output,
            ParsedViSequence {
                multiplier: Some(2),
                register: ParseResult::Valid(Register::Unnamed),
                command: Some(Command::Delete),
                count: None,
                motion: ParseResult::Valid(Motion::Line),
            }
        );
        assert_eq!(output.is_valid(), true);
        assert_eq!(output.is_complete(ViMode::Normal), true);
        assert_eq!(output.is_complete(ViMode::Visual), true);
    }

    #[test]
    fn test_find_action() {
        let input = ['d', 't', 'd'];
        let output = vi_parse(&input);

        assert_eq!(
            output,
            ParsedViSequence {
                multiplier: None,
                register: ParseResult::Valid(Register::Unnamed),
                command: Some(Command::Delete),
                count: None,
                motion: ParseResult::Valid(Motion::RightBefore('d')),
            }
        );
        assert_eq!(output.is_valid(), true);
        assert_eq!(output.is_complete(ViMode::Normal), true);
        assert_eq!(output.is_complete(ViMode::Visual), true);
    }

    #[test]
    fn test_has_garbage() {
        let input = ['2', 'd', 'm'];
        let output = vi_parse(&input);

        assert_eq!(
            output,
            ParsedViSequence {
                multiplier: Some(2),
                register: ParseResult::Valid(Register::Unnamed),
                command: Some(Command::Delete),
                count: None,
                motion: ParseResult::Invalid,
            }
        );
        assert_eq!(output.is_valid(), false);
    }

    /// Only `$` gets through as a custom pair on the vi side. Any other
    /// character that `TextObjectType::from_char` would turn into a `Pair`
    /// yields no command, so the sequence produces nothing.
    #[rstest]
    #[case(&['d', 'i', '#'])]
    #[case(&['c', 'a', '#'])]
    #[case(&['y', 'i', '#'])]
    fn test_text_object_rejects_custom_pair(#[case] input: &[char]) {
        let output = vi_parse(input);

        assert_eq!(output.command, None);
        assert_eq!(
            output.to_reedline_event(&mut Vi::default()),
            ReedlineEvent::None
        );
    }

    #[test]
    fn test_partial_action() {
        let input = ['r'];
        let output = vi_parse(&input);

        assert_eq!(
            output,
            ParsedViSequence {
                multiplier: None,
                register: ParseResult::Valid(Register::Unnamed),
                command: Some(Command::Incomplete),
                count: None,
                motion: ParseResult::Incomplete,
            }
        );

        assert_eq!(output.is_valid(), true);
        assert_eq!(output.is_complete(ViMode::Normal), false);
        assert_eq!(output.is_complete(ViMode::Visual), false);
    }

    #[test]
    fn test_partial_motion() {
        let input = ['f'];
        let output = vi_parse(&input);

        assert_eq!(
            output,
            ParsedViSequence {
                multiplier: None,
                register: ParseResult::Valid(Register::Unnamed),
                command: None,
                count: None,
                motion: ParseResult::Incomplete,
            }
        );
        assert_eq!(output.is_valid(), true);
        assert_eq!(output.is_complete(ViMode::Normal), false);
        assert_eq!(output.is_complete(ViMode::Visual), false);
    }

    #[test]
    fn test_two_char_action_replace() {
        let input = ['r', 'k'];
        let output = vi_parse(&input);

        assert_eq!(
            output,
            ParsedViSequence {
                multiplier: None,
                register: ParseResult::Valid(Register::Unnamed),
                command: Some(Command::ReplaceChar('k')),
                count: None,
                motion: ParseResult::Incomplete,
            }
        );

        assert_eq!(output.is_valid(), true);
        assert_eq!(output.is_complete(ViMode::Normal), true);
        assert_eq!(output.is_complete(ViMode::Visual), true);
    }

    #[test]
    fn test_find_motion() {
        let input = ['2', 'f', 'f'];
        let output = vi_parse(&input);

        assert_eq!(
            output,
            ParsedViSequence {
                multiplier: Some(2),
                register: ParseResult::Valid(Register::Unnamed),
                command: None,
                count: None,
                motion: ParseResult::Valid(Motion::RightUntil('f')),
            }
        );
        assert_eq!(output.is_valid(), true);
        assert_eq!(output.is_complete(ViMode::Normal), true);
        assert_eq!(output.is_complete(ViMode::Visual), true);
    }

    #[test]
    fn test_two_up() {
        let input = ['2', 'k'];
        let output = vi_parse(&input);

        assert_eq!(
            output,
            ParsedViSequence {
                multiplier: Some(2),
                register: ParseResult::Valid(Register::Unnamed),
                command: None,
                count: None,
                motion: ParseResult::Valid(Motion::Up),
            }
        );
        assert_eq!(output.is_valid(), true);
        assert_eq!(output.is_complete(ViMode::Normal), true);
        assert_eq!(output.is_complete(ViMode::Visual), true);
    }

    #[rstest]
    #[case(&['2', 'k'], twice(ReedlineEvent::UntilFound(vec![ ReedlineEvent::MenuUp, ReedlineEvent::Up, ])))]
    #[case(&['k'], ReedlineEvent::Multiple(vec![ReedlineEvent::UntilFound(vec![
                ReedlineEvent::MenuUp,
                ReedlineEvent::Up,
            ])]))]
    #[case(&['w'],
        ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Move(MotionTarget::Word { kind: WordKind::Word, edge: WordEdge::Start, direction: Direction::Forward })])]))]
    #[case(&['W'],
        ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Move(MotionTarget::Word { kind: WordKind::LongWord, edge: WordEdge::Start, direction: Direction::Forward })])]))]
    #[case(&['2', 'l'], twice(ReedlineEvent::UntilFound(vec![ ReedlineEvent::HistoryHintComplete, ReedlineEvent::MenuRight, ReedlineEvent::Edit(vec![EditCommand::MoveRight{select:false}]), ])))]
    #[case(&['l'], ReedlineEvent::Multiple(vec![ReedlineEvent::UntilFound(vec![
                ReedlineEvent::HistoryHintComplete,
                ReedlineEvent::MenuRight,
                ReedlineEvent::Edit(vec![EditCommand::MoveRight{select:false}]),
            ])]))]
    #[case(&['e'], ReedlineEvent::Multiple(vec![ReedlineEvent::UntilFound(vec![
                ReedlineEvent::HistoryHintWordComplete,
                ReedlineEvent::Edit(vec![EditCommand::Move(word(WordKind::Word, WordEdge::End, Direction::Forward))]),
            ])]))]
    #[case(&['E'], ReedlineEvent::Multiple(vec![ReedlineEvent::UntilFound(vec![
                ReedlineEvent::HistoryHintWordComplete,
                ReedlineEvent::Edit(vec![EditCommand::Move(word(WordKind::LongWord, WordEdge::End, Direction::Forward))]),
            ])]))]
    #[case(&['0'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Move(MotionTarget::LineEdge(Direction::Backward))])]))]
    #[case(&['$'], ReedlineEvent::Multiple(vec![ReedlineEvent::UntilFound(vec![
                ReedlineEvent::HistoryHintComplete,
                ReedlineEvent::Edit(vec![EditCommand::Move(MotionTarget::LineEdge(Direction::Forward))]),
            ])]))]
    #[case(&['g', 'g'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Move(MotionTarget::BufferEdge(Direction::Backward))])]))]
    #[case(&['g', 'e'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Move(word(WordKind::Word, WordEdge::End, Direction::Backward))])]))]
    #[case(&['g', 'E'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Move(word(WordKind::LongWord, WordEdge::End, Direction::Backward))])]))]
    #[case(&['2', 'g', 'e'], twice(ReedlineEvent::Edit(vec![EditCommand::Move(word(WordKind::Word, WordEdge::End, Direction::Backward))])))]
    #[case(&['G'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Move(MotionTarget::BufferEdge(Direction::Forward))])]))]
    #[case(&['i'], ReedlineEvent::Multiple(vec![ReedlineEvent::Repaint]))]
    #[case(&['a'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::MoveRight{select:false}])]))]
    #[case(&['A'], ReedlineEvent::Multiple(vec![ReedlineEvent::UntilFound(vec![
                ReedlineEvent::HistoryHintComplete,
                ReedlineEvent::Edit(vec![EditCommand::MoveToLineEnd{select:false}]),
            ])]))]
    #[case(&['I'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::MoveToLineStart{select:false}])]))]
    #[case(&['p'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::PasteCutBufferAfter])]))]
    #[case(&['2', 'p'], twice(ReedlineEvent::Edit(vec![EditCommand::PasteCutBufferAfter])))]
    #[case(&['u'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Undo])]))]
    #[case(&['2', 'u'], twice(ReedlineEvent::Edit(vec![EditCommand::Undo])))]
    #[case(&['d', 'd'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: MotionTarget::LineEdge(Direction::Forward), granularity: Granularity::LineWise }])]))]
    #[case(&['d', 'w'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: word(WordKind::Word, WordEdge::Start, Direction::Forward), granularity: Granularity::CharWise }])]))]
    #[case(&['d', 'W'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: word(WordKind::LongWord, WordEdge::Start, Direction::Forward), granularity: Granularity::CharWise }])]))]
    #[case(&['d', 'e'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: word(WordKind::Word, WordEdge::End, Direction::Forward), granularity: Granularity::CharWise }])]))]
    #[case(&['d', 'b'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: word(WordKind::Word, WordEdge::Start, Direction::Backward), granularity: Granularity::CharWise }])]))]
    #[case(&['d', 'B'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: word(WordKind::LongWord, WordEdge::Start, Direction::Backward), granularity: Granularity::CharWise }])]))]
    #[case(&['d', 'g', 'e'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: word(WordKind::Word, WordEdge::End, Direction::Backward), granularity: Granularity::CharWise }])]))]
    #[case(&['d', 'g', 'E'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: word(WordKind::LongWord, WordEdge::End, Direction::Backward), granularity: Granularity::CharWise }])]))]
    #[case(&['2', 'd', 'g', 'e'], ReedlineEvent::Multiple(vec![repeat(2, EditCommand::Cut { target: word(WordKind::Word, WordEdge::End, Direction::Backward), granularity: Granularity::CharWise })]))]
    #[case(&['d', '2', 'g', 'e'], ReedlineEvent::Multiple(vec![repeat(2, EditCommand::Cut { target: word(WordKind::Word, WordEdge::End, Direction::Backward), granularity: Granularity::CharWise })]))]
    #[case(&['2', 'd', '3', 'g', 'E'], ReedlineEvent::Multiple(vec![repeat(6, EditCommand::Cut { target: word(WordKind::LongWord, WordEdge::End, Direction::Backward), granularity: Granularity::CharWise })]))]
    #[case(&['c', 'c'], ReedlineEvent::Multiple(vec![
        ReedlineEvent::Edit(vec![EditCommand::Change { target: MotionTarget::LineEdge(Direction::Forward), granularity: Granularity::LineWise }]),
        ReedlineEvent::Repaint,
    ]))]
    #[case(&['c', 'w'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: word(WordKind::Word, WordEdge::End, Direction::Forward), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['c', 'W'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: word(WordKind::LongWord, WordEdge::End, Direction::Forward), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['c', 'e'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: word(WordKind::Word, WordEdge::End, Direction::Forward), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['c', 'b'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: word(WordKind::Word, WordEdge::Start, Direction::Backward), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['c', 'B'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: word(WordKind::LongWord, WordEdge::Start, Direction::Backward), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['c', 'g', 'e'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: word(WordKind::Word, WordEdge::End, Direction::Backward), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['c', 'g', 'E'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: word(WordKind::LongWord, WordEdge::End, Direction::Backward), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['2', 'c', 'g', 'e'], ReedlineEvent::Multiple(vec![repeat(2, EditCommand::Cut { target: word(WordKind::Word, WordEdge::End, Direction::Backward), granularity: Granularity::CharWise }), ReedlineEvent::Repaint]))]
    #[case(&['d', 'h'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Erase(MotionTarget::Grapheme(Direction::Backward))])]))]
    #[case(&['d', 'l'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Erase(MotionTarget::Grapheme(Direction::Forward))])]))]
    #[case(&['2', 'd', 'd'], ReedlineEvent::Multiple(vec![repeat(2, EditCommand::Cut { target: MotionTarget::LineEdge(Direction::Forward), granularity: Granularity::LineWise })]))]
    #[case(&['3', 'x'], ReedlineEvent::Multiple(vec![repeat(3, EditCommand::CutChar)]))]
    #[case(&['2', 'd', '3', 'w'], ReedlineEvent::Multiple(vec![repeat(6, EditCommand::Cut { target: word(WordKind::Word, WordEdge::Start, Direction::Forward), granularity: Granularity::CharWise })]))]
    #[case(&['2', 'c', 'w'], ReedlineEvent::Multiple(vec![repeat(2, EditCommand::Cut { target: word(WordKind::Word, WordEdge::End, Direction::Forward), granularity: Granularity::CharWise }), ReedlineEvent::Repaint]))]
    // `dl` does not cut, so its count stays a run of separate deletes.
    #[case(&['2', 'd', 'l'], ReedlineEvent::Multiple(vec![repeat(2, EditCommand::Erase(MotionTarget::Grapheme(Direction::Forward)))]))]
    #[case(&['d', 'j'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: MotionTarget::Line(Direction::Forward), granularity: Granularity::LineWise }])]))]
    #[case(&['d', 'k'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: MotionTarget::Line(Direction::Backward), granularity: Granularity::LineWise }])]))]
    #[case(&['d', 'E'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: word(WordKind::LongWord, WordEdge::End, Direction::Forward), granularity: Granularity::CharWise }])]))]
    #[case(&['d', '0'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: MotionTarget::LineEdge(Direction::Backward), granularity: Granularity::CharWise }])]))]
    #[case(&['d', '^'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::CutFromLineNonBlankStart])]))]
    #[case(&['d', '$'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: MotionTarget::LineEdge(Direction::Forward), granularity: Granularity::CharWise }])]))]
    #[case(&['d', 'f', 'a'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Forward, FindStop::On), granularity: Granularity::CharWise }])]))]
    #[case(&['d', 't', 'a'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Forward, FindStop::Before), granularity: Granularity::CharWise }])]))]
    #[case(&['d', 'F', 'a'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Backward, FindStop::On), granularity: Granularity::CharWise }])]))]
    #[case(&['d', 'T', 'a'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Backward, FindStop::Before), granularity: Granularity::CharWise }])]))]
    #[case(&['d', 'g', 'g'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: MotionTarget::BufferEdge(Direction::Backward), granularity: Granularity::LineWise }])]))]
    #[case(&['d', 'G'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: MotionTarget::BufferEdge(Direction::Forward), granularity: Granularity::LineWise }])]))]
    #[case(&['c', 'E'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: word(WordKind::LongWord, WordEdge::End, Direction::Forward), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['c', '0'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: MotionTarget::LineEdge(Direction::Backward), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['c', '^'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::CutFromLineNonBlankStart]), ReedlineEvent::Repaint]))]
    #[case(&['c', '$'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: MotionTarget::LineEdge(Direction::Forward), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['c', 'f', 'a'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Forward, FindStop::On), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['c', 't', 'a'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Forward, FindStop::Before), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['c', 'F', 'a'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Backward, FindStop::On), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['c', 'T', 'a'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Backward, FindStop::Before), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['c', 'g', 'g'], ReedlineEvent::Multiple(vec![
        ReedlineEvent::Edit(vec![EditCommand::Change { target: MotionTarget::BufferEdge(Direction::Backward), granularity: Granularity::LineWise }]),
        ReedlineEvent::Repaint,
    ]))]
    #[case(&['c', 'G'], ReedlineEvent::Multiple(vec![
        ReedlineEvent::Edit(vec![EditCommand::Change { target: MotionTarget::BufferEdge(Direction::Forward), granularity: Granularity::LineWise }]),
        ReedlineEvent::Repaint,
    ]))]
    #[case(&['c', 'j'], ReedlineEvent::Multiple(vec![
        ReedlineEvent::Edit(vec![EditCommand::Change { target: MotionTarget::Line(Direction::Forward), granularity: Granularity::LineWise }]),
        ReedlineEvent::Repaint,
    ]))]
    #[case(&['c', 'k'], ReedlineEvent::Multiple(vec![
        ReedlineEvent::Edit(vec![EditCommand::Change { target: MotionTarget::Line(Direction::Backward), granularity: Granularity::LineWise }]),
        ReedlineEvent::Repaint,
    ]))]
    #[case(&['y', 'j'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Copy { target: MotionTarget::Line(Direction::Forward), granularity: Granularity::LineWise }])]))]
    #[case(&['y', 'k'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Copy { target: MotionTarget::Line(Direction::Backward), granularity: Granularity::LineWise }])]))]
    #[case(&['y', '^'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::CopyFromLineNonBlankStart])]))]
    #[case(&['y', 'g', 'e'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Copy { target: word(WordKind::Word, WordEdge::End, Direction::Backward), granularity: Granularity::CharWise }])]))]
    #[case(&['y', 'g', 'E'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Copy { target: word(WordKind::LongWord, WordEdge::End, Direction::Backward), granularity: Granularity::CharWise }])]))]
    #[case(&['2', 'y', 'g', 'e'], ReedlineEvent::Multiple(vec![repeat(2, EditCommand::Copy { target: word(WordKind::Word, WordEdge::End, Direction::Backward), granularity: Granularity::CharWise })]))]
    #[case(&['y', '2', 'g', 'e'], ReedlineEvent::Multiple(vec![repeat(2, EditCommand::Copy { target: word(WordKind::Word, WordEdge::End, Direction::Backward), granularity: Granularity::CharWise })]))]
    #[case(&['2', 'y', 'g', 'E'], ReedlineEvent::Multiple(vec![repeat(2, EditCommand::Copy { target: word(WordKind::LongWord, WordEdge::End, Direction::Backward), granularity: Granularity::CharWise })]))]
    #[case(&['y', '2', 'g', 'E'], ReedlineEvent::Multiple(vec![repeat(2, EditCommand::Copy { target: word(WordKind::LongWord, WordEdge::End, Direction::Backward), granularity: Granularity::CharWise })]))]
    #[case(&['2', 'y', '3', 'g', 'E'], ReedlineEvent::Multiple(vec![repeat(6, EditCommand::Copy { target: word(WordKind::LongWord, WordEdge::End, Direction::Backward), granularity: Granularity::CharWise })]))]
    #[case(&['y', 'g', 'g'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Copy { target: MotionTarget::BufferEdge(Direction::Backward), granularity: Granularity::LineWise }])]))]
    #[case(&['y', 'G'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Copy { target: MotionTarget::BufferEdge(Direction::Forward), granularity: Granularity::LineWise }])]))]
    // Text objects. `$` is the one custom pair the vi parser lets through,
    // see `char_to_text_object` in `command.rs`.
    #[case(&['d', 'i', '$'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::CutTextObject { text_object: text_object(TextObjectScope::Inner, TextObjectType::Pair { left: '$', right: '$' }) }])]))]
    #[case(&['y', 'i', '$'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::CopyTextObject { text_object: text_object(TextObjectScope::Inner, TextObjectType::Pair { left: '$', right: '$' }) }])]))]
    #[case(&['d', 'i', '('], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::CutTextObject { text_object: text_object(TextObjectScope::Inner, TextObjectType::Brackets(TextObjectBracket::Parenthesis)) }])]))]
    #[case(&['d', 'a', ')'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::CutTextObject { text_object: text_object(TextObjectScope::Around, TextObjectType::Brackets(TextObjectBracket::Parenthesis)) }])]))]
    #[case(&['d', 'i', 'b'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::CutTextObject { text_object: text_object(TextObjectScope::Inner, TextObjectType::Brackets(TextObjectBracket::All)) }])]))]
    #[case(&['y', 'a', 'q'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::CopyTextObject { text_object: text_object(TextObjectScope::Around, TextObjectType::Quotes(TextObjectQuote::All)) }])]))]
    // `c` on a text object switches to Insert through `changes_mode` but,
    // unlike `c` with a motion, appends no `Repaint`. Same as `ChangeInsidePair` before it.
    #[case(&['c', 'a', '"'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::CutTextObject { text_object: text_object(TextObjectScope::Around, TextObjectType::Quotes(TextObjectQuote::DoubleQuote)) }])]))]
    #[case(&['c', 'i', 'w'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::CutTextObject { text_object: text_object(TextObjectScope::Inner, TextObjectType::Word) }])]))]
    fn test_reedline_move(#[case] input: &[char], #[case] expected: ReedlineEvent) {
        let mut vi = Vi::default();
        let res = vi_parse(input);
        let output = res.to_reedline_event(&mut vi);

        assert_eq!(output, expected);
    }

    #[test]
    fn test_g_prefix_motions() {
        let bare_g = vi_parse(&['g']);
        assert!(bare_g.is_valid());
        assert!(!bare_g.is_complete(ViMode::Normal));
        assert!(!bare_g.is_complete(ViMode::Visual));

        let op_g = vi_parse(&['d', 'g']);
        assert!(op_g.is_valid());
        assert!(!op_g.is_complete(ViMode::Normal));

        assert!(!vi_parse(&['g', 'x']).is_valid());
        assert!(!vi_parse(&['d', 'g', 'x']).is_valid());

        let ge = vi_parse(&['g', 'e']);
        assert_eq!(ge.motion, ParseResult::Valid(Motion::PreviousWordEnd));
        assert!(ge.is_valid());
        assert!(ge.is_complete(ViMode::Normal));
        assert!(ge.is_complete(ViMode::Visual));

        let g_big_e = vi_parse(&['g', 'E']);
        assert_eq!(
            g_big_e.motion,
            ParseResult::Valid(Motion::PreviousBigWordEnd)
        );
        assert!(g_big_e.is_valid());
        assert!(g_big_e.is_complete(ViMode::Normal));
        assert!(g_big_e.is_complete(ViMode::Visual));

        let gg = vi_parse(&['g', 'g']);
        assert_eq!(gg.motion, ParseResult::Valid(Motion::FirstLine));

        assert_eq!(
            vi_parse(&['c', 'g', 'e']).changes_mode(ViMode::Normal),
            Some(ViMode::Insert)
        );
        assert_eq!(
            vi_parse(&['d', 'g', 'e']).changes_mode(ViMode::Normal),
            Some(ViMode::Normal)
        );
        assert_eq!(
            vi_parse(&['y', 'g', 'e']).changes_mode(ViMode::Normal),
            Some(ViMode::Normal)
        );
    }

    #[rstest]
    #[case(&['f', 'a'], &[';'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Move(find('a', Direction::Forward, FindStop::On))])]))]
    #[case(&['f', 'a'], &[','], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Move(find('a', Direction::Backward, FindStop::On))])]))]
    #[case(&['F', 'a'], &[','], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Move(find('a', Direction::Forward, FindStop::On))])]))]
    #[case(&['F', 'a'], &[';'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Move(find('a', Direction::Backward, FindStop::On))])]))]
    #[case(&['f', 'a'], &['d', ';'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Forward, FindStop::On), granularity: Granularity::CharWise }])]))]
    #[case(&['f', 'a'], &['d', ','], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Backward, FindStop::On), granularity: Granularity::CharWise }])]))]
    #[case(&['F', 'a'], &['d', ','], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Forward, FindStop::On), granularity: Granularity::CharWise }])]))]
    #[case(&['F', 'a'], &['d', ';'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Backward, FindStop::On), granularity: Granularity::CharWise }])]))]
    #[case(&['f', 'a'], &['c', ';'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Forward, FindStop::On), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['f', 'a'], &['c', ','], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Backward, FindStop::On), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['F', 'a'], &['c', ','], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Forward, FindStop::On), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['F', 'a'], &['c', ';'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Backward, FindStop::On), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    // `t`/`T` replays must keep the `Before` stop while `;`/`,` flip only the
    // direction (vim: `,` after `t` behaves like `T`).
    #[case(&['t', 'a'], &[';'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Move(find('a', Direction::Forward, FindStop::Before))])]))]
    #[case(&['t', 'a'], &[','], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Move(find('a', Direction::Backward, FindStop::Before))])]))]
    #[case(&['T', 'a'], &[';'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Move(find('a', Direction::Backward, FindStop::Before))])]))]
    #[case(&['T', 'a'], &[','], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Move(find('a', Direction::Forward, FindStop::Before))])]))]
    #[case(&['t', 'a'], &['d', ';'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Forward, FindStop::Before), granularity: Granularity::CharWise }])]))]
    #[case(&['T', 'a'], &['c', ','], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Cut { target: find('a', Direction::Forward, FindStop::Before), granularity: Granularity::CharWise }]), ReedlineEvent::Repaint]))]
    #[case(&['f', 'a'], &['y', ';'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Copy { target: find('a', Direction::Forward, FindStop::On), granularity: Granularity::CharWise }])]))]
    #[case(&['t', 'a'], &['y', ','], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Copy { target: find('a', Direction::Backward, FindStop::Before), granularity: Granularity::CharWise }])]))]
    fn test_reedline_memory_move(
        #[case] before: &[char],
        #[case] now: &[char],
        #[case] expected: ReedlineEvent,
    ) {
        let mut vi = Vi::default();
        let _ = vi_parse(before).to_reedline_event(&mut vi);
        let output = vi_parse(now).to_reedline_event(&mut vi);

        assert_eq!(output, expected);
    }

    #[rstest]
    #[case(&['c', 'w'], &['c', 'e'])]
    #[case(&['c', 'W'], &['c', 'E'])]
    fn test_reedline_move_synonm(#[case] synonym: &[char], #[case] original: &[char]) {
        let mut vi = Vi::default();
        let output = vi_parse(synonym).to_reedline_event(&mut vi);
        let expected = vi_parse(original).to_reedline_event(&mut vi);

        assert_eq!(output, expected);
    }

    #[rstest]
    #[case(&['2', 'k'], twice(ReedlineEvent::Edit(vec![ EditCommand::MoveLineUp { select: true }, ])))]
    #[case(&['k'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::MoveLineUp { select: true }])]))]
    #[case(&['w'],
        ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Extend(MotionTarget::Word { kind: WordKind::Word, edge: WordEdge::Start, direction: Direction::Forward })])]))]
    #[case(&['W'],
        ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Extend(MotionTarget::Word { kind: WordKind::LongWord, edge: WordEdge::Start, direction: Direction::Forward })])]))]
    // `h`/`l` only extend in visual, like `j`/`k`: accepting a hint would
    // insert text under a held selection, and a menu has no claim on them.
    #[case(&['2', 'l'], twice(ReedlineEvent::Edit(vec![EditCommand::MoveRight{select:true}])))]
    #[case(&['l'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::MoveRight{select:true}])]))]
    #[case(&['h'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::MoveLeft{select:true}])]))]
    #[case(&['e'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Extend(word(WordKind::Word, WordEdge::End, Direction::Forward))])]))]
    #[case(&['E'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Extend(word(WordKind::LongWord, WordEdge::End, Direction::Forward))])]))]
    #[case(&['0'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Extend(MotionTarget::LineEdge(Direction::Backward))])]))]
    #[case(&['$'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Extend(MotionTarget::LineEdge(Direction::Forward))])]))]
    #[case(&['g', 'g'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Extend(MotionTarget::BufferEdge(Direction::Backward))])]))]
    #[case(&['g', 'e'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Extend(word(WordKind::Word, WordEdge::End, Direction::Backward))])]))]
    #[case(&['g', 'E'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Extend(word(WordKind::LongWord, WordEdge::End, Direction::Backward))])]))]
    #[case(&['G'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Extend(MotionTarget::BufferEdge(Direction::Forward))])]))]
    #[case(&['i'], ReedlineEvent::Multiple(vec![ReedlineEvent::Repaint]))]
    #[case(&['A'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::MoveToLineEnd { select: false }])]))]
    #[case(&['p'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::PasteCutBufferAfter])]))]
    #[case(&['2', 'p'], twice(ReedlineEvent::Edit(vec![EditCommand::PasteCutBufferAfter])))]
    #[case(&['u'], ReedlineEvent::Multiple(vec![ReedlineEvent::Edit(vec![EditCommand::Undo])]))]
    #[case(&['2', 'u'], twice(ReedlineEvent::Edit(vec![EditCommand::Undo])))]
    #[case(&['d'], ReedlineEvent::Multiple(vec![
        ReedlineEvent::Edit(vec![EditCommand::CutSelection { granularity: Granularity::CharWise }]),]))]
    fn test_reedline_move_in_visual_mode(#[case] input: &[char], #[case] expected: ReedlineEvent) {
        let mut vi = Vi {
            mode: ViMode::Visual,
            ..Default::default()
        };
        let res = vi_parse(input);
        let output = res.to_reedline_event(&mut vi);

        assert_eq!(output, expected);
    }

    /// The `"+`/`"*` register prefix.
    #[cfg(feature = "system_clipboard")]
    mod system_register {
        use super::*;
        use pretty_assertions::assert_eq;

        /// One edit event running `command` against the system clipboard.
        fn on_system(command: EditCommand) -> ReedlineEvent {
            ReedlineEvent::Edit(vec![EditCommand::OnSystemClipboard(Box::new(command))])
        }

        fn yank_line() -> EditCommand {
            EditCommand::Copy {
                target: MotionTarget::LineEdge(Direction::Forward),
                granularity: Granularity::LineWise,
            }
        }

        /// `count` cuts of one character gathered into a single cut.
        fn cut_chars(count: usize) -> EditCommand {
            EditCommand::Repeat {
                count,
                command: Box::new(EditCommand::CutChar),
            }
        }

        #[rstest]
        #[case::yank_line(&['"', '+', 'y', 'y'], vec![on_system(yank_line())])]
        #[case::star_is_the_clipboard_too(&['"', '*', 'y', 'y'], vec![on_system(yank_line())])]
        #[case::paste_after(&['"', '+', 'p'], vec![on_system(EditCommand::PasteCutBufferAfter)])]
        #[case::paste_before(&['"', '+', 'P'], vec![on_system(EditCommand::PasteCutBufferBefore)])]
        #[case::delete_char(&['"', '+', 'x'], vec![on_system(EditCommand::CutChar)])]
        // One command carries the count, so the clipboard gets one cut.
        #[case::count_after(&['"', '+', '2', 'x'], vec![on_system(cut_chars(2))])]
        #[case::count_before(&['2', '"', '+', 'x'], vec![on_system(cut_chars(2))])]
        // `nv_regname` keeps the first count and multiplies it with the second.
        #[case::counts_multiply(&['2', '"', '+', '3', 'x'], vec![on_system(cut_chars(6))])]
        // The count on the motion is part of the product.
        #[case::count_on_the_motion(
            &['"', '+', 'd', '2', 'l'],
            vec![on_system(EditCommand::Repeat { count: 2, command: Box::new(EditCommand::Erase(MotionTarget::Grapheme(Direction::Forward))) })]
        )]
        // The repaint of a change is not a command to repeat.
        #[case::change(
            &['"', '+', '2', 'c', 'l'],
            vec![
                on_system(EditCommand::Repeat { count: 2, command: Box::new(EditCommand::Erase(MotionTarget::Grapheme(Direction::Forward))) }),
                ReedlineEvent::Repaint,
            ]
        )]
        fn register_prefix_redirects_the_command(
            #[case] input: &[char],
            #[case] expected: Vec<ReedlineEvent>,
        ) {
            let res = vi_parse(input);
            assert!(res.is_complete(ViMode::Normal));
            assert_eq!(
                res.to_reedline_event(&mut Vi::default()),
                ReedlineEvent::Multiple(expected)
            );
        }

        #[rstest]
        #[case::quote_alone(&['"'])]
        #[case::register_alone(&['"', '+'])]
        #[case::count_after_register(&['"', '+', '2'])]
        #[case::pending_operator(&['"', '+', 'd'])]
        fn register_prefix_waits_for_its_command(#[case] input: &[char]) {
            let res = vi_parse(input);
            assert!(res.is_valid());
            assert!(!res.is_complete(ViMode::Normal));
        }

        /// Vim cancels a pending operator on `"`, the register goes first.
        #[test]
        fn a_register_after_the_operator_drops_the_sequence() {
            assert!(!vi_parse(&['d', '"', '+', 'w']).is_valid());
        }

        /// A register reedline does not have waits for its command like any
        /// other, so the command's keys are not left over to run on their own.
        #[rstest]
        #[case::black_hole(&['"', '_'])]
        #[case::named(&['"', 'a'])]
        #[case::unnamed(&['"', '"'])]
        #[case::pending_operator(&['"', '_', 'd'])]
        fn an_unsupported_register_waits_for_its_command(#[case] input: &[char]) {
            let res = vi_parse(input);
            assert!(res.is_valid());
            assert!(!res.is_complete(ViMode::Normal));
        }

        /// `"_dd` deletes without touching the cut buffer in vim. Running the
        /// `dd` as a plain cut would overwrite it, so the command is dropped.
        #[rstest]
        #[case::black_hole_delete(&['"', '_', 'd', 'd'])]
        #[case::named_delete(&['"', 'a', 'd', 'w'])]
        #[case::named_paste(&['"', 'a', 'p'])]
        #[case::counted(&['2', '"', 'a', '3', 'x'])]
        #[case::change(&['"', '_', 'c', 'w'])]
        #[case::bare_motion(&['"', 'a', 'w'])]
        fn an_unsupported_register_drops_its_command(#[case] input: &[char]) {
            let mut vi = Vi::default();
            let res = vi_parse(input);
            assert!(res.is_complete(ViMode::Normal));
            assert_eq!(res.to_reedline_event(&mut vi), ReedlineEvent::None);
            assert_eq!(res.changes_mode(ViMode::Normal), None, "`c` stays normal");
            assert_eq!(vi.previous, None, "nothing for `.` to repeat");
        }

        #[test]
        fn a_bare_motion_ignores_the_register() {
            assert_eq!(
                vi_parse(&['"', '+', 'w']).to_reedline_event(&mut Vi::default()),
                vi_parse(&['w']).to_reedline_event(&mut Vi::default())
            );
        }

        #[test]
        fn dot_repeats_into_the_same_register() {
            let mut vi = Vi::default();
            let first = vi_parse(&['"', '+', 'x']).to_reedline_event(&mut vi);
            assert_eq!(vi_parse(&['.']).to_reedline_event(&mut vi), first);
            // Naming the register again must not wrap the replay twice.
            assert_eq!(vi_parse(&['"', '+', '.']).to_reedline_event(&mut vi), first);
        }

        #[test]
        fn dot_keeps_a_register_it_was_given() {
            let mut vi = Vi::default();
            vi_parse(&['x']).to_reedline_event(&mut vi);
            let into_register =
                vi_parse(&['"', '+', '2', 'x']).to_reedline_event(&mut Vi::default());
            assert_eq!(
                vi_parse(&['"', '+', '2', '.']).to_reedline_event(&mut vi),
                into_register
            );
            assert_eq!(vi_parse(&['.']).to_reedline_event(&mut vi), into_register);
        }

        #[test]
        fn visual_yank_goes_to_the_register() {
            let mut vi = Vi {
                mode: ViMode::Visual,
                ..Default::default()
            };
            let res = parse(ViMode::Visual, &mut ['"', '+', 'y'].iter().peekable());
            assert!(res.is_complete(ViMode::Visual));
            assert_eq!(
                res.to_reedline_event(&mut vi),
                ReedlineEvent::Multiple(vec![on_system(EditCommand::CopySelection)])
            );
        }
    }

    /// Without the feature there is no register to name, and `"` must not
    /// linger as a prefix.
    #[cfg(not(feature = "system_clipboard"))]
    #[test]
    fn quote_is_rejected_without_the_system_clipboard() {
        assert!(!vi_parse(&['"']).is_valid());
    }
}
