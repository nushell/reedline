//! Collection of common functions that can be used to create menus
use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

use nu_ansi_term::{ansi::RESET, Style};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    menu::{InputMode, MenuSettings, OutputMode},
    painting::{escape_control, escape_control_keep_sgr, sgr_len, Painter},
    CompletionOrigin, CompletionResult, Editor, Partial, Span, Suggestion, Suggestions,
    UndoBehavior,
};

/// Appended to whatever `truncate_with_ansi` keeps, so callers must allow at
/// least its width.
const TRUNCATION_SUFFIX: &str = "...";

/// Index result obtained from parsing a string with an index marker
/// For example, the next string:
///     "this is an example :10"
///
/// Contains an index marker :10. This marker indicates that the user
/// may want to select the 10th element from a list
#[derive(Debug, PartialEq, Eq)]
pub struct ParseResult<'buffer> {
    /// Text before the marker
    pub remainder: &'buffer str,
    /// Parsed value from the marker
    pub index: Option<usize>,
    /// Marker representation as string
    pub marker: Option<&'buffer str>,
    /// Direction of the search based on the marker
    pub action: ParseAction,
    /// Prefix to search for
    pub prefix: Option<&'buffer str>,
}

/// Direction of the index found in the string
#[derive(Debug, PartialEq, Eq)]
pub enum ParseAction {
    /// Forward index search
    ForwardSearch,
    /// Backward index search
    BackwardSearch,
    /// Last token
    LastToken,
    /// Last executed command.
    LastCommand,
    /// Backward search for a prefix
    BackwardPrefixSearch,
}

/// Splits a string that contains a marker character
///
/// ## Example usage
/// ```
/// use reedline::menu_functions::{parse_selection_char, ParseAction, ParseResult};
///
/// let parsed = parse_selection_char("this is an example!10", '!');
///
/// assert_eq!(
///     parsed,
///     ParseResult {
///         remainder: "this is an example",
///         index: Some(10),
///         marker: Some("!10"),
///         action: ParseAction::ForwardSearch,
///         prefix: None,
///     }
/// )
///
/// ```
pub fn parse_selection_char(buffer: &str, marker: char) -> ParseResult<'_> {
    if buffer.is_empty() {
        return ParseResult {
            remainder: buffer,
            index: None,
            marker: None,
            action: ParseAction::ForwardSearch,
            prefix: None,
        };
    }

    let mut input = buffer.chars().peekable();

    let mut index = 0;
    while let Some(char) = input.next() {
        if char == marker {
            match input.peek() {
                #[cfg(feature = "bashisms")]
                Some(&x) if x == marker => {
                    return ParseResult {
                        remainder: &buffer[0..index],
                        index: Some(0),
                        marker: Some(&buffer[index..index + 2 * marker.len_utf8()]),
                        action: ParseAction::LastCommand,
                        prefix: None,
                    };
                }
                #[cfg(feature = "bashisms")]
                Some(&x) if x == '$' => {
                    return ParseResult {
                        remainder: &buffer[0..index],
                        index: Some(0),
                        marker: Some(&buffer[index..index + 2]),
                        action: ParseAction::LastToken,
                        prefix: None,
                    };
                }
                Some(&x) if x.is_ascii_digit() || x == '-' => {
                    // `None` once the number no longer fits: no entry has
                    // it, and a wrapped one would name another.
                    let mut count: Option<usize> = Some(0);
                    let mut size: usize = marker.len_utf8();
                    let action = if x == '-' {
                        size += 1;
                        let _ = input.next();
                        ParseAction::BackwardSearch
                    } else {
                        ParseAction::ForwardSearch
                    };
                    while let Some(&c) = input.peek() {
                        if let Some(c) = c.to_digit(10) {
                            let _ = input.next();
                            count = count
                                .and_then(|count| count.checked_mul(10))
                                .and_then(|count| count.checked_add(c as usize));
                            size += 1;
                        } else {
                            return ParseResult {
                                remainder: &buffer[0..index],
                                index: count,
                                marker: Some(&buffer[index..index + size]),
                                action,
                                prefix: None,
                            };
                        }
                    }
                    return ParseResult {
                        remainder: &buffer[0..index],
                        index: count,
                        marker: Some(&buffer[index..index + size]),
                        action,
                        prefix: None,
                    };
                }
                #[cfg(feature = "bashisms")]
                Some(&x) if x.is_ascii_alphabetic() => {
                    return ParseResult {
                        remainder: &buffer[0..index],
                        index: Some(0),
                        marker: Some(&buffer[index..index + marker.len_utf8()]),
                        action: ParseAction::BackwardPrefixSearch,
                        prefix: Some(&buffer[index + marker.len_utf8()..buffer.len()]),
                    };
                }
                None => {
                    return ParseResult {
                        remainder: &buffer[0..index],
                        index: Some(0),
                        marker: Some(&buffer[index..buffer.len()]),
                        action: ParseAction::ForwardSearch,
                        prefix: Some(&buffer[index..buffer.len()]),
                    };
                }
                _ => {}
            }
        }
        index += char.len_utf8();
    }

    ParseResult {
        remainder: buffer,
        index: None,
        marker: None,
        action: ParseAction::ForwardSearch,
        prefix: None,
    }
}

/// Find differing substring between two strings.
///
/// Skips the common prefix; if the rest of `old_string` is a suffix of what
/// remains, the difference is the text in between, otherwise everything after
/// the prefix. Returns the byte offset of the difference and the difference.
pub(crate) fn string_difference<'a>(new_string: &'a str, old_string: &str) -> (usize, &'a str) {
    let prefix = new_string
        .char_indices()
        .zip(old_string.chars())
        .take_while(|((_, n), o)| n == o)
        .map(|((i, c), _)| i + c.len_utf8())
        .last()
        .unwrap_or(0);

    // `prefix` is a char boundary of both strings by construction, so the
    // fallbacks are unreachable; they only keep the slicing panic-free.
    let (_, old_rest) = old_string.split_at_checked(prefix).unwrap_or_default();
    let (head, new_rest) = new_string.split_at_checked(prefix).unwrap_or_default();
    let diff = new_rest.strip_suffix(old_rest).unwrap_or(new_rest);

    (head.len(), diff)
}

/// Get the part of the line that should be given as input to the completer, as well
/// as the index of the end of that piece of text
///
/// `prev_input` is the text in the buffer when the menu was activated. Needed for `InputMode::Diff`.
pub fn completer_input(
    buffer: &str,
    insertion_point: usize,
    prev_input: Option<&str>,
    input_mode: InputMode,
) -> (String, usize) {
    match input_mode {
        InputMode::FullBuffer => (buffer.to_owned(), insertion_point),
        InputMode::CursorPrefix => {
            // TODO previously, all but the list menu replaced newlines with spaces here
            // The completers should be adapted to account for this, and tests need to be added
            (buffer[..insertion_point].to_owned(), insertion_point)
        }
        InputMode::Diff => {
            if let Some(old_string) = prev_input {
                // A common prefix can include newly typed text when it repeats the
                // start of the suffix. Prefer an insertion ending at the cursor.
                let inserted = buffer
                    .split_at_checked(insertion_point)
                    .and_then(|(head, tail)| {
                        let before = old_string.strip_suffix(tail)?;
                        head.strip_prefix(before)
                    });
                if let Some(input) = inserted {
                    return (input.to_owned(), insertion_point);
                }

                let (start, input) = string_difference(buffer, old_string);
                if !input.is_empty() {
                    (input.to_owned(), start + input.len())
                } else {
                    (String::new(), insertion_point)
                }
            } else {
                (String::new(), insertion_point)
            }
        }
    }
}

/// Stashes the buffer on first call when in `InputMode::Diff` (so later calls can diff
/// against the original), then resolves the completer input via [`completer_input`].
///
/// Centralises the input-resolution boilerplate shared by all menu `update_values` impls.
pub fn resolve_completer_input(
    editor: &Editor,
    saved_input: &mut Option<String>,
    settings: &MenuSettings,
) -> (String, usize) {
    let mode = settings.effective_input_mode();
    if mode == InputMode::Diff && saved_input.is_none() {
        *saved_input = Some(editor.get_buffer().to_string());
    }
    completer_input(
        editor.get_buffer(),
        editor.completion_point(),
        saved_input.as_deref(),
        mode,
    )
}

/// Number of lines available for the menu body once the painter has scrolled
/// to make room for it
pub(crate) fn available_lines(painter: &Painter, min_rows: u16, max_lines: u16) -> u16 {
    let lines = painter.remaining_lines_after_scroll().min(max_lines);
    if lines == 0 {
        // Handle the case where a prompt uses the entire screen.
        // Drawing the menu has priority over the drawing the prompt.
        painter.kept_menu_rows(min_rows)
    } else {
        lines
    }
}

/// Scroll a fixed window so the selected row stays inside
pub(crate) fn scroll_offset(selected: u16, current: u16, window: u16) -> u16 {
    scroll_offset_usize(selected.into(), current.into(), window.into()).min(u16::MAX.into()) as u16
}

/// The same viewport calculation for menus whose choices outnumber terminal coordinates.
pub(crate) fn scroll_offset_usize(selected: usize, current: usize, window: usize) -> usize {
    if selected <= current {
        // Selection is above the visible area, scroll up
        selected
    } else if selected >= current.saturating_add(window) {
        // Selection is below the visible area, scroll down
        selected.saturating_sub(window) + 1
    } else {
        // Selection is within the visible area
        current
    }
}

/// Where a menu stands between its activation and a final answer about the
/// line on screen.
///
/// One value instead of three flags (`awaiting_results`, `provisional_results`,
/// `opening`), whose invariants — pending implies provisional, and only a final
/// answer may end the opening phase — lived in the update order rather than in
/// a type that cannot express their violation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CompletionPhase {
    /// Activated with nothing asked about the line yet: no answer is
    /// outstanding and none is provisional.
    #[default]
    Unasked,
    /// Only provisional answers so far. The menu stays off screen, so one
    /// about to be closed by a lone suggestion never appears.
    Opening(AnswerKind),
    /// A final answer landed once. Later provisional answers keep the menu on
    /// screen: stale values beat blanking it on every keystroke.
    Open(AnswerKind),
}

/// How final the last answer was, as [`CompletionPhase`] remembers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnswerKind {
    /// Computed for the line on screen.
    Fresh,
    /// Cached values for another line: shown, never decided on.
    Stale,
    /// Nothing yet; the background work is still running.
    Pending,
}

impl CompletionPhase {
    /// A new activation forgets the previous line's answer entirely.
    pub(crate) fn on_activate(&mut self) {
        *self = CompletionPhase::Unasked;
    }

    /// Fold the answer to an update into the phase.
    pub(crate) fn note(&mut self, result: &CompletionResult) {
        let kind = if result.is_pending() {
            AnswerKind::Pending
        } else if result.is_provisional() {
            AnswerKind::Stale
        } else {
            AnswerKind::Fresh
        };
        *self = match (*self, kind) {
            // Once open, no later answer can put the menu back off screen.
            (CompletionPhase::Open(_), kind) => CompletionPhase::Open(kind),
            // Only a final answer ends the opening phase.
            (_, AnswerKind::Fresh) => CompletionPhase::Open(AnswerKind::Fresh),
            (_, kind) => CompletionPhase::Opening(kind),
        };
    }

    /// Whether the values on display may still be superseded.
    pub(crate) fn provisional(self) -> bool {
        match self {
            CompletionPhase::Unasked => false,
            CompletionPhase::Opening(kind) | CompletionPhase::Open(kind) => {
                kind != AnswerKind::Fresh
            }
        }
    }

    /// Whether a background answer is still outstanding, so an empty menu
    /// means "still computing" rather than "no records".
    pub(crate) fn awaiting_results(self) -> bool {
        matches!(
            self,
            CompletionPhase::Opening(AnswerKind::Pending)
                | CompletionPhase::Open(AnswerKind::Pending)
        )
    }

    /// Whether no final answer about the line on screen has landed yet.
    pub(crate) fn awaiting_first_answer(self) -> bool {
        !matches!(self, CompletionPhase::Open(_))
    }
}

/// What [`CompletionDisplay::apply_common_prefix`] did to the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CommonPrefix {
    /// Nothing was inserted: the choices are stale, or share nothing more.
    Unchanged,
    /// A prefix was inserted, and the choices no longer fit the line: the
    /// menu has to ask the completer again.
    Inserted,
    /// A prefix was inserted, and the choices were moved onto it.
    Retained,
}

/// A menu's suggestions, tied to the buffer they were computed against.
/// Spans are validated before reaching the buffer.
#[derive(Default)]
pub struct CompletionDisplay {
    /// Menu suggestions (private; spans via accept/common_prefix)
    values: Suggestions,
    /// Display widths
    pub display_widths: Vec<usize>,
    /// Shortest of the strings the suggestions are based on.
    pub shortest_base_string: String,
    /// Width of the longest suggestion in `values`.
    pub longest_suggestion: usize,
    /// Completer-supplied partial (None = use derivation)
    partial: Option<Partial>,
    /// Buffer/cursor for span validation
    computed_for: CompletionOrigin,
    /// The current spans were extended over an automatically inserted prefix.
    retained_prefix: bool,
}

impl CompletionDisplay {
    /// Build the display for a completion `result`, or `None` when there is
    /// nothing to adopt yet.
    pub fn from_result(
        result: CompletionResult,
        base_ranges: &[Range<usize>],
        editor: &Editor,
    ) -> Option<Self> {
        match result {
            CompletionResult::Pending => None,
            CompletionResult::Fresh {
                suggestions,
                partial,
            } => {
                // Stamped from live editor (Fresh result)
                let origin = CompletionOrigin::new(editor.get_buffer(), editor.insertion_point());
                Some(Self::new(suggestions, partial, base_ranges, origin))
            }
            CompletionResult::Stale {
                suggestions,
                origin,
                partial,
            } => Some(Self::new(suggestions, partial, base_ranges, origin)),
        }
    }

    /// Adopt suggestions and measure display metrics
    fn new(
        values: Suggestions,
        partial: Option<Partial>,
        base_ranges: &[Range<usize>],
        computed_for: CompletionOrigin,
    ) -> Self {
        let values = escape_suggestions(values);
        let display_widths: Vec<usize> = values
            .iter()
            .map(|suggestion| strip_ansi_escapes::strip_str(suggestion.display_value()).width())
            .collect();

        // Find the maximum width
        let longest_suggestion = display_widths.iter().copied().max().unwrap_or(0);

        // Shortest slice from stored buffer (may differ from editor if stale)
        let buffer = computed_for.buffer.as_str();
        let shortest_base_string = base_ranges
            .iter()
            .map(|range| {
                let end_index = buffer.floor_char_boundary(range.end);
                let start_index = buffer.floor_char_boundary(range.start).min(end_index);
                &buffer[start_index..end_index]
            })
            .min_by_key(|buffer_slice| buffer_slice.width())
            .map(String::from)
            .unwrap_or_default();

        Self {
            values,
            display_widths,
            shortest_base_string,
            longest_suggestion,
            partial,
            computed_for,
            retained_prefix: false,
        }
    }

    /// Read-only: values, descriptions, widths (no spans)
    pub fn suggestions(&self) -> &[Suggestion] {
        &self.values
    }

    /// Whether spans match the current editor buffer
    fn is_current(&self, editor: &Editor) -> bool {
        self.computed_for
            .matches(editor.get_buffer(), editor.insertion_point())
    }

    /// Accept suggestion at index (no-op if stale or out of range)
    pub fn accept(&self, index: usize, editor: &mut Editor, output_mode: Option<OutputMode>) {
        if self.is_current(editor) {
            replace_in_buffer(self.values.get(index).cloned(), editor, output_mode);
        }
    }

    /// Apply partial completion (completer-supplied or derived). No-op and returns false when stale or unchanged.
    ///
    /// The built-in menus go through `apply_common_prefix`, which also keeps
    /// the choices over the inserted prefix. This stays for menus outside
    /// reedline, which can build a display through [`Self::from_result`].
    pub fn common_prefix(&self, editor: &mut Editor) -> bool {
        self.partial_for(editor)
            .is_some_and(|partial| apply_partial(&partial, editor))
    }

    fn partial_for(&self, editor: &Editor) -> Option<Cow<'_, Partial>> {
        if !self.is_current(editor) {
            return None;
        }
        match &self.partial {
            Some(partial) => Some(Cow::Borrowed(partial)),
            None => derive_common_prefix(editor.get_buffer(), &self.values).map(Cow::Owned),
        }
    }

    /// Apply partial completion as [`Self::common_prefix`] does, and keep the
    /// existing choices when all of them extend one replacement span.
    ///
    /// Asking the completer again after inserting a prefix such as "a " would
    /// complete the next argument instead. A choice may be the prefix itself,
    /// and may be the only one: it is still what the line was completed from.
    pub(super) fn apply_common_prefix(&mut self, editor: &mut Editor, fresh: bool) -> CommonPrefix {
        let Some(partial) = self.partial_for(editor) else {
            return CommonPrefix::Unchanged;
        };
        let can_retain = fresh
            && !self.values.is_empty()
            && partial.span.end == editor.insertion_point()
            && editor
                .get_buffer()
                .get(partial.span.start..partial.span.end)
                .is_some_and(|base| {
                    base == self.shortest_base_string && partial.insert.len() > base.len()
                })
            && self.values.iter().all(|value| {
                value.span == partial.span && value.value.starts_with(&partial.insert)
            });
        if !apply_partial(&partial, editor) {
            return CommonPrefix::Unchanged;
        }
        if !can_retain {
            return CommonPrefix::Inserted;
        }
        let span = Span::new(partial.span.start, editor.insertion_point());
        self.shortest_base_string = partial.into_owned().insert;
        for value in Arc::make_mut(&mut self.values) {
            value.span = span;
        }
        self.computed_for = CompletionOrigin::new(editor.get_buffer(), editor.insertion_point());
        self.partial = None;
        self.retained_prefix = true;
        CommonPrefix::Retained
    }

    /// The editor is still at the prefix we inserted, so menu navigation keeps these choices.
    pub(super) fn retains_prefix_for(&self, editor: &Editor) -> bool {
        self.retained_prefix && self.is_current(editor)
    }
}

/// Escapes the control characters in what a menu shows of each suggestion,
/// keeping the SGR styling of a `display_override`, description and extra
/// (see [`escape_control_keep_sgr`]).
///
/// `value` is never touched: it is what accepting inserts, and the buffer
/// renders it escaped. Escaping shows a control character as two, so the
/// graphemes `match_indices` points at move with it (see [`shown_indices`]).
/// A clean list keeps its `Arc`.
pub(crate) fn escape_suggestions(values: Suggestions) -> Suggestions {
    let mut escaped: Option<Vec<Suggestion>> = None;
    for (i, suggestion) in values.iter().enumerate() {
        if let Some(shown) = escape_suggestion(suggestion) {
            escaped.get_or_insert_with(|| values.to_vec())[i] = shown;
        }
    }
    escaped.map_or(values, Into::into)
}

/// `suggestion` with its shown fields escaped, if any of them needed it.
fn escape_suggestion(suggestion: &Suggestion) -> Option<Suggestion> {
    fn changed(text: Cow<str>) -> Option<String> {
        match text {
            Cow::Owned(text) => Some(text),
            Cow::Borrowed(_) => None,
        }
    }
    fn escaped(text: &str) -> Option<String> {
        changed(escape_control_keep_sgr(text))
    }

    // Only a `display_override` is styled by the completer. Shown bare, `value`
    // is data, so its SGR is escaped too.
    let (shown, keep_sgr) = match &suggestion.display_override {
        Some(display) => (escaped(display), true),
        None => (changed(escape_control(&suggestion.value)), false),
    };

    let mut out: Option<Suggestion> = None;
    if let Some(shown) = shown {
        let out = out.get_or_insert_with(|| suggestion.clone());
        out.display_override = Some(shown);
        out.match_indices = suggestion.match_indices.as_deref().map(|indices| {
            shown_indices(
                suggestion.display_value(),
                indices,
                keep_sgr,
                escape_control,
            )
        });
    }
    if let Some(description) = suggestion.description.as_deref().and_then(escaped) {
        out.get_or_insert_with(|| suggestion.clone()).description = Some(description);
    }
    if let Some(extra) = &suggestion.extra {
        let shown: Vec<Cow<str>> = extra.iter().map(|e| escape_control_keep_sgr(e)).collect();
        if shown.iter().any(|e| matches!(e, Cow::Owned(_))) {
            out.get_or_insert_with(|| suggestion.clone()).extra =
                Some(shown.into_iter().map(Cow::into_owned).collect());
        }
    }
    out
}

/// `indices`, graphemes of `text` as a completer matched them, moved onto the
/// graphemes of what `text` is shown as: each of its graphemes as `show` has
/// it, and with `keep_sgr` its SGR as it is, which takes no grapheme and, as
/// when a menu styles the text, ends one. A grapheme shown is matched when any
/// part of it is: one that `show` makes two (`^G`) matches as two, and a
/// combining mark that joins the `G` after it takes its match along.
pub(crate) fn shown_indices(
    text: &str,
    indices: &[usize],
    keep_sgr: bool,
    show: impl Fn(&str) -> Cow<'_, str>,
) -> Vec<usize> {
    let mut matched = indices.to_vec();
    matched.sort_unstable();
    let mut moved = Vec::with_capacity(indices.len());
    // What the graphemes since the last SGR are shown as, the bytes of it that
    // matched, and how many graphemes were shown before.
    let (mut run, mut marks, mut before) = (String::new(), Vec::new(), 0);
    let mut rest = text;
    let mut from = 0;
    while !rest.is_empty() {
        if let Some(len) = sgr_len(rest).filter(|_| keep_sgr) {
            before += mark_run(&run, &marks, before, &mut moved);
            run.clear();
            marks.clear();
            rest = &rest[len..];
            continue;
        }
        let Some(grapheme) = rest.graphemes(true).next() else {
            break;
        };
        let start = run.len();
        run.push_str(&show(grapheme));
        if run.len() > start && matched.binary_search(&from).is_ok() {
            marks.push(start..run.len());
        }
        from += 1;
        rest = &rest[grapheme.len()..];
    }
    mark_run(&run, &marks, before, &mut moved);
    moved
}

/// Pushes onto `moved` the place of each grapheme of `run` that overlaps one of
/// the byte ranges `marks`, which are in order, counting from `first`. Returns
/// how many graphemes `run` has.
fn mark_run(run: &str, marks: &[Range<usize>], first: usize, moved: &mut Vec<usize>) -> usize {
    let mut marks = marks.iter().peekable();
    let mut count = 0;
    for (at, grapheme) in run.grapheme_indices(true) {
        while marks.next_if(|mark| mark.end <= at).is_some() {}
        if marks
            .peek()
            .is_some_and(|mark| mark.start < at + grapheme.len())
        {
            moved.push(first + count);
        }
        count += 1;
    }
    count
}

/// Longest common prefix of what the suggestions would leave on the line.
///
/// Suggestions can replace different spans, such as `README.md` for `re` and
/// `foo rebase` for `foo re`. Each one is read as the text it leaves between the
/// earliest span start and the latest span end, so the prefix keeps only what every
/// suggestion agrees on: here `foo `, which doesn't extend `foo re`.
fn derive_common_prefix(line: &str, suggestions: &[Suggestion]) -> Option<Partial> {
    // Snapped to char boundaries, so slicing `line` with them can't panic
    let bounds = |span: Span| {
        let end = line.floor_char_boundary(span.end);
        (line.floor_char_boundary(span.start).min(end), end)
    };
    let (start, end) = suggestions
        .iter()
        .map(|s| bounds(s.span))
        .reduce(|(start, end), (s_start, s_end)| (start.min(s_start), end.max(s_end)))?;
    // Lazy `char` iterators, so only the first outcome is allocated
    let mut outcomes = suggestions.iter().map(|s| {
        let (s_start, s_end) = bounds(s.span);
        line[start..s_start]
            .chars()
            .chain(s.value.chars())
            .chain(line[s_end..end].chars())
    });

    let mut insert: String = outcomes.next()?.collect();
    for mut outcome in outcomes {
        let shared = insert
            .char_indices()
            .find_map(|(i, a)| (outcome.next() != Some(a)).then_some(i))
            .unwrap_or(insert.len());
        insert.truncate(shared);
    }

    let entered = &line[start..end];

    // Ensure prefix extends (not overwrites) user input
    let extends = !insert.is_empty()
        && insert != entered
        && insert
            .as_str()
            .to_lowercase()
            .contains(&entered.to_lowercase());
    extends.then_some(Partial {
        span: Span::new(start, end),
        insert,
    })
}

/// Apply partial to buffer. No-op if buffer already matches
fn apply_partial(partial: &Partial, editor: &mut Editor) -> bool {
    let buffer = editor.get_buffer();
    let end = buffer.floor_char_boundary(partial.span.end);
    let start = buffer.floor_char_boundary(partial.span.start).min(end);
    if buffer[start..end] == partial.insert {
        return false;
    }
    commit_buffer_replacement(editor, start, end, &partial.insert);
    true
}

/// Apply string replacement to line buffer
fn commit_buffer_replacement(editor: &mut Editor, start: usize, end: usize, replacement: &str) {
    // Use cursor head, clear selection
    let mut line_buffer = std::mem::take(editor.line_buffer_mut());
    let head = line_buffer.cursor().head();

    line_buffer.replace_range(start..end, replacement);
    line_buffer.clear_selection();
    line_buffer.set_insertion_point(
        start
            .saturating_add(replacement.len())
            .saturating_add(head.saturating_sub(end)),
    );

    editor.set_line_buffer(line_buffer, UndoBehavior::CreateUndoPoint);
}

/// Helper to accept a completion suggestion and edit the buffer
pub fn replace_in_buffer(
    value: Option<Suggestion>,
    editor: &mut Editor,
    output_mode: Option<OutputMode>,
) {
    let Some(Suggestion {
        mut value,
        span,
        append_whitespace,
        ..
    }) = value
    else {
        return;
    };

    let buffer = editor.get_buffer();
    let (raw_start, raw_end) = match output_mode {
        Some(OutputMode::FullBuffer) => (0, buffer.len()),
        Some(OutputMode::ExtendToEnd) => (span.start, buffer.len()),
        Some(OutputMode::SuggestedSpan) | None => (span.start, span.end),
    };

    let end = buffer.floor_char_boundary(raw_end);
    let start = buffer.floor_char_boundary(raw_start).min(end);

    if append_whitespace {
        value.push(' ');
    }

    commit_buffer_replacement(editor, start, end, &value);
}

#[derive(Debug, PartialEq)]
struct AnsiSegment<'a> {
    /// One or more Select Graphic Rendition control sequences.
    /// Note: does NOT include the Control Sequence Introducer ('ESC [') at the beginning.
    escape: Option<&'a str>,
    text: &'a str,
}

struct AnsiEscape {
    /// Index where Control Sequence Introducer ('ESC [') starts
    csi_start: usize,
    /// Index where SGR arguments start. `None` if it ends in the reset attribute
    escape_start: Option<usize>,
    escape_end: usize,
    /// Whether the original sequence contained the reset attribute
    had_reset: bool,
}

const ANSI_SGR_START: &str = "\x1b[";

/// Parse ANSI sequences for setting display attributes in the given string.
///
/// Notes:
/// * The resulting `AnsiSegment`s don't include resets. A reset is implied before every segment.
/// * A single `AnsiSegment` can contain multiple consecutive control sequences.
///
/// Only parses Select Graphic Rendition control sequences, ignoring other ANSI sequencse.
/// Essentially just looks for 'ESC [' followed by /[0-9;]*m/.
fn parse_ansi<'a>(s: &'a str) -> Vec<AnsiSegment<'a>> {
    let mut segments = Vec::new();

    let find_escape_end = |sgr_args_start: usize| {
        let csi_start = sgr_args_start - ANSI_SGR_START.len();
        // `sgr_len` decides what counts as SGR, so the escaping that keeps
        // these sequences and the parsing here cannot disagree.
        let escape_end = csi_start + sgr_len(&s[csi_start..])?;
        let mut escape_start = sgr_args_start;
        let mut contains_reset = false;
        // Whether all digits of the current argument have been 0 so far (this
        // is true for empty arguments too). A 0 (or empty argument) represents
        // the reset attribute.
        let mut all_zeroes = true;
        for (i, c) in s[sgr_args_start..escape_end - 1].char_indices() {
            match c {
                '0' => {}
                ';' => {
                    if all_zeroes {
                        contains_reset = true;
                        escape_start = sgr_args_start + i + 1;
                    }
                    all_zeroes = true;
                }
                // `1` to `9`: `sgr_len` let nothing else through.
                _ => all_zeroes = false,
            }
        }
        Some(if all_zeroes {
            AnsiEscape {
                csi_start,
                escape_start: None,
                escape_end,
                had_reset: true,
            }
        } else {
            AnsiEscape {
                csi_start,
                escape_start: Some(escape_start),
                escape_end,
                had_reset: contains_reset,
            }
        })
    };

    let find_escape = |mut search_start: usize| {
        while let Some(i) = s[search_start..].find(ANSI_SGR_START) {
            if let Some(res) = find_escape_end(search_start + i + ANSI_SGR_START.len()) {
                return Some(res);
            } else {
                search_start = search_start + i + ANSI_SGR_START.len();
            }
        }
        None
    };

    let Some(AnsiEscape {
        csi_start,
        mut escape_start,
        mut escape_end,
        had_reset: _,
    }) = find_escape(0)
    else {
        return vec![AnsiSegment {
            escape: None,
            text: s,
        }];
    };
    // The unformatted text at the start, without any ANSI escapes before it
    segments.push(AnsiSegment {
        escape: None,
        text: &s[..csi_start],
    });

    loop {
        while s[escape_end..].starts_with(ANSI_SGR_START) {
            if let Some(AnsiEscape {
                csi_start: _,
                escape_start: next_start,
                escape_end: next_end,
                had_reset,
            }) = find_escape_end(escape_end + ANSI_SGR_START.len())
            {
                if had_reset || escape_start.is_none() {
                    escape_start = next_start;
                }
                escape_end = next_end;
            } else {
                break;
            }
        }

        let escape = escape_start.map(|start| &s[start..escape_end]);
        if let Some(AnsiEscape {
            csi_start,
            escape_start: new_start,
            escape_end: new_end,
            had_reset: _,
        }) = find_escape(escape_end)
        {
            segments.push(AnsiSegment {
                escape,
                text: &s[escape_end..csi_start],
            });
            escape_start = new_start;
            escape_end = new_end;
        } else {
            segments.push(AnsiSegment {
                escape,
                text: &s[escape_end..s.len()],
            });
            break;
        }
    }

    segments
}

/// Style a suggestion to be shown in a completer menu
///
/// * `match_indices` - Indices of graphemes (NOT bytes or chars) that matched the typed text
/// * `match_style` - Style to use for matched characters
pub fn style_suggestion(
    suggestion: &str,
    match_indices: &[usize],
    text_style: &Style,
    match_style: &Style,
    selected_style: Option<&Style>,
) -> String {
    let text_style_prefix = text_style.prefix().to_string();
    let match_style_prefix = match_style.prefix().to_string();
    let selected_prefix = selected_style
        .map(|s| s.prefix().to_string())
        .unwrap_or_default();
    let mut res = String::new();
    let mut offset = 0;
    let ansi_segments = parse_ansi(suggestion);
    for AnsiSegment { escape, text } in ansi_segments {
        if text.is_empty() {
            continue;
        }

        let graphemes = text.graphemes(true).collect::<Vec<_>>();
        let mut prev_matched = false;

        res.push_str(RESET);
        res.push_str(&text_style_prefix);
        res.push_str(&selected_prefix);
        if let Some(escape) = escape {
            res.push_str(ANSI_SGR_START);
            res.push_str(escape);
        }
        for (i, grapheme) in graphemes.iter().enumerate() {
            let is_match = match_indices.contains(&(i + offset));

            if is_match && !prev_matched {
                res.push_str(RESET);
                res.push_str(&text_style_prefix);
                res.push_str(&match_style_prefix);
                if let Some(escape) = escape {
                    res.push_str(ANSI_SGR_START);
                    res.push_str(escape);
                }
            } else if !is_match && prev_matched && i != 0 {
                res.push_str(RESET);
                res.push_str(&text_style_prefix);
                res.push_str(&selected_prefix);
                if let Some(escape) = escape {
                    res.push_str(ANSI_SGR_START);
                    res.push_str(escape);
                }
            }
            res.push_str(grapheme);
            prev_matched = is_match;
        }

        if prev_matched {
            res.push_str(RESET);
        }

        offset += graphemes.len();
    }

    res
}

/// If `match_indices` is given, then returns that. Otherwise, tries to find `typed_text`
/// inside `value`, then returns the indices of the original graphemes that overlap
/// that case-insensitive substring match.
pub fn get_match_indices<'a>(
    value: &str,
    match_indices: &'a Option<Vec<usize>>,
    typed_text: &str,
) -> Cow<'a, Vec<usize>> {
    if let Some(inds) = match_indices {
        Cow::Borrowed(inds)
    } else {
        let typed_text = typed_text.to_lowercase();
        if typed_text.is_empty() {
            return Cow::Owned(vec![]);
        }
        let Some(match_start) = value.to_lowercase().find(&typed_text) else {
            // Don't highlight anything if no match.
            return Cow::Owned(vec![]);
        };
        let match_end = match_start + typed_text.len();
        let mut folded_end = 0;
        let mut indices = Vec::new();
        // Search offsets are bytes in the lowercased string, but the menu styles
        // graphemes in the original string. Lowercasing can change byte lengths
        // (for example, İ becomes i plus a combining dot), so map overlapping
        // lowercased byte ranges back to the original graphemes.
        for (index, grapheme) in value.graphemes(true).enumerate() {
            let folded_start = folded_end;
            folded_end += grapheme
                .chars()
                .flat_map(char::to_lowercase)
                .map(char::len_utf8)
                .sum::<usize>();
            if folded_start >= match_end {
                break;
            }
            if folded_end > match_start {
                indices.push(index);
            }
        }
        Cow::Owned(indices)
    }
}

/// Where `truncate_with_ansi` cuts: segments before `segment` are kept whole,
/// then the first `byte` bytes of `segment`, then the suffix.
struct Cut {
    segment: usize,
    /// Always a grapheme boundary within that segment's text.
    byte: usize,
}

/// How one segment sits against the width budget once everything before it
/// has been laid out.
enum Fit {
    /// The segment fits, and the suffix would still fit after it.
    WithDots,
    /// The segment fits, but the suffix after it would not: if anything later
    /// overflows, the cut has to land inside this segment.
    WithoutDots,
    /// The segment itself does not fit.
    Overflows,
}

fn fit(current_width: usize, segment_width: usize, suffix_width: usize, max_width: usize) -> Fit {
    let end = current_width + segment_width;
    if end > max_width {
        Fit::Overflows
    } else if end + suffix_width > max_width {
        Fit::WithoutDots
    } else {
        Fit::WithDots
    }
}

/// Byte length of the longest prefix of `text` whose display width is at most `budget`.
///
/// Walks graphemes so a wide or combining character is never split; a
/// grapheme that would overshoot the budget stops the walk.
fn prefix_len_within_width(text: &str, budget: usize) -> usize {
    let mut remaining = budget;
    let mut end = 0;
    for (start, grapheme) in text.grapheme_indices(true) {
        let width = grapheme.width();
        if width > remaining {
            break;
        }
        end = start + grapheme.len();
        remaining -= width;
    }
    end
}

/// Truncate a string with ANSI escapes to the given max width, which must be >=3.
///
/// If `s` is longer than `max_width`, the resulting string will end in "..."
/// and have width at most `max_width`.
pub(crate) fn truncate_with_ansi(s: &str, max_width: usize) -> Cow<'_, str> {
    let suffix_width = TRUNCATION_SUFFIX.width();
    let segments = parse_ansi(s);

    // The cut lands at the first place the suffix stops fitting: inside the
    // first `WithoutDots` segment after a clean boundary, or failing that
    // inside the segment that overflows. `pending` holds the former until we
    // know whether anything overflows at all; a `WithDots` segment resets it
    // since the suffix fits cleanly after that one again.
    let mut current_width = 0;
    let mut pending: Option<Cut> = None;
    let mut cut: Option<Cut> = None;
    for (i, segment) in segments.iter().enumerate() {
        let segment_width = segment.text.width();
        let budget = max_width
            .saturating_sub(current_width)
            .saturating_sub(suffix_width);
        match fit(current_width, segment_width, suffix_width, max_width) {
            Fit::WithDots => pending = None,
            Fit::WithoutDots => {
                if pending.is_none() {
                    pending = Some(Cut {
                        segment: i,
                        byte: prefix_len_within_width(segment.text, budget),
                    })
                }
            }
            Fit::Overflows => {
                cut = Some(pending.take().unwrap_or_else(|| Cut {
                    segment: i,
                    byte: prefix_len_within_width(segment.text, budget),
                }));
                break;
            }
        }
        current_width += segment_width;
    }

    let Some(Cut { segment, byte }) = cut else {
        return Cow::Borrowed(s);
    };
    // `segment` is an index the loop above produced, so both lookups hold; if
    // they ever did not, an untruncated string beats a panic while painting.
    let Some((keep, rest)) = segments.split_at_checked(segment) else {
        return Cow::Borrowed(s);
    };
    let Some(last) = rest.first() else {
        return Cow::Borrowed(s);
    };

    let mut res = String::new();
    for (i, segment) in keep.iter().enumerate() {
        if let Some(escape) = segment.escape {
            res.push_str(ANSI_SGR_START);
            res.push_str(escape);
        } else if i > 0 {
            // No need to put a RESET at the beginning of the string
            res.push_str(RESET);
        }
        res.push_str(segment.text);
    }
    // The cut segment's escape is emitted even when none of its text survives,
    // so the suffix carries its style.
    if let Some(escape) = last.escape {
        res.push_str(ANSI_SGR_START);
        res.push_str(escape);
    } else if segment > 0 {
        res.push_str(RESET);
    }
    res.push_str(last.text.get(..byte).unwrap_or(""));
    res.push_str(TRUNCATION_SUFFIX);
    Cow::Owned(res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PromptHelixMode;
    use crate::{
        core_editor::LineBuffer, Completer, DefaultCompleter, EditCommand, PromptEditMode,
        PromptViMode,
    };
    use nu_ansi_term::Color;
    use rstest::rstest;

    #[test]
    fn suggestions_show_escape_sequences_but_keep_their_value() {
        let poisoned = Suggestion {
            value: "foo\x1b[2Kbar".into(),
            description: Some("\x1b]52;c;aGk=\x07".into()),
            extra: Some(vec!["\x1b[Gx".into()]),
            match_indices: Some(vec![0, 1, 2]),
            ..Default::default()
        };
        // nushell styles `display_override` with SGR; that has to survive.
        let styled = Suggestion {
            value: "sirlancelot".into(),
            display_override: Some("sir\x1b[1mlancelot".into()),
            match_indices: Some(vec![0]),
            ..Default::default()
        };
        // A bare `value` is data, a file name or a history entry: its SGR could
        // hide part of the entry, so it is shown escaped like any other control.
        let concealed = Suggestion {
            value: "\x1b[8mevil\x1b[0mfoo".into(),
            ..Default::default()
        };
        let values: Suggestions = vec![poisoned.clone(), styled.clone(), concealed.clone()].into();

        let escaped = escape_suggestions(values);

        assert_eq!(escaped[0].value, poisoned.value);
        assert_eq!(escaped[0].display_value(), "foo^[[2Kbar");
        assert_eq!(escaped[0].description.as_deref(), Some("^[]52;c;aGk=^G"));
        assert_eq!(escaped[0].extra, Some(vec!["^[[Gx".to_string()]));
        // `foo` matched, and comes before what was escaped.
        assert_eq!(escaped[0].match_indices, Some(vec![0, 1, 2]));
        assert_eq!(escaped[1], styled);
        assert_eq!(escaped[2].value, concealed.value);
        assert_eq!(escaped[2].display_value(), "^[[8mevil^[[0mfoo");
    }

    #[test]
    fn clean_suggestions_keep_their_allocation() {
        let values: Suggestions = vec![Suggestion {
            value: "plain".into(),
            ..Default::default()
        }]
        .into();
        let escaped = escape_suggestions(values.clone());
        assert!(std::sync::Arc::ptr_eq(&values, &escaped));
    }

    #[rstest]
    #[case::ascii("foobar", "ob", vec![2, 3])]
    #[case::accented_prefix("numéro.txt", "ro", vec![4, 5])]
    #[case::cjk_prefix("\u{65e5}\u{672c}\u{8a9e}.txt", "txt", vec![4, 5, 6])]
    #[case::emoji_prefix("\u{1f469}\u{200d}\u{1f4bb}report", "re", vec![1, 2])]
    #[case::combining_prefix("e\u{301}report", "re", vec![1, 2])]
    #[case::combining_match("e\u{301}report", "\u{301}", vec![0])]
    #[case::crlf_prefix("a\r\nb", "b", vec![2])]
    #[case::lowercase_expansion_prefix("İx", "x", vec![1])]
    #[case::lowercase_expansion_match("İx", "i", vec![0])]
    #[case::lowercase_expansion_suffix("İx", "\u{307}x", vec![0, 1])]
    #[case::lowercase_contraction("Kx", "X", vec![1])]
    #[case::contextual_lowercase("ΟΣ", "ς", vec![1])]
    #[case::multi_grapheme("aé\u{4e2d}b", "É\u{4e2d}", vec![1, 2])]
    #[case::no_match("numéro", "z", vec![])]
    #[case::empty_query("numéro", "", vec![])]
    #[case::empty_value("", "a", vec![])]
    fn fallback_match_indices_are_original_graphemes(
        #[case] value: &str,
        #[case] typed: &str,
        #[case] expected: Vec<usize>,
    ) {
        assert_eq!(*get_match_indices(value, &None, typed), expected);
    }

    #[test]
    fn fallback_highlighting_underlines_the_matching_graphemes() {
        let indices = get_match_indices("numéro.txt", &None, "ro");
        let rendered = style_suggestion(
            "numéro.txt",
            &indices,
            &Style::new(),
            &Style::new().underline(),
            None,
        );
        assert_eq!(rendered, "\x1b[0mnumé\x1b[0m\x1b[4mro\x1b[0m.txt");
    }

    #[test]
    fn provided_match_indices_are_borrowed_unchanged() {
        let provided = Some(vec![1, 3]);
        let result = get_match_indices("numéro", &provided, "not a substring");
        assert!(matches!(result, Cow::Borrowed(_)));
        assert_eq!(*result, vec![1, 3]);
    }

    /// A caret cursor rests on the last grapheme of the word, so completion must
    /// count that grapheme as part of the word instead of stranding it after the
    /// replacement (`foo` + `foobar` used to yield `foobaro`).
    #[rstest]
    #[case::helix_normal(PromptEditMode::Helix(PromptHelixMode::Normal), "foo", "foobar")]
    #[case::vi_normal(PromptEditMode::Vi(PromptViMode::Normal), "foo", "foobar")]
    // The covered grapheme is multi-byte: stepping by bytes would split it.
    #[case::multibyte(PromptEditMode::Helix(PromptHelixMode::Normal), "café", "cafétería")]
    fn completion_covers_the_caret_grapheme(
        #[case] mode: PromptEditMode,
        #[case] buffer: &str,
        #[case] expected: &str,
    ) {
        use crate::{menu::MenuSettings, Completer, DefaultCompleter};

        let mut completer = DefaultCompleter::default();
        completer.insert(vec![expected.to_string()]);

        let mut editor = Editor::default();
        let mut lb = LineBuffer::new();
        lb.set_buffer(buffer.to_string());
        editor.set_line_buffer(lb, UndoBehavior::CreateUndoPoint);
        editor.set_edit_mode(mode);

        let mut saved = None;
        let (input, pos) = resolve_completer_input(&editor, &mut saved, &MenuSettings::default());
        let suggestions = completer.complete(&input, pos);
        replace_in_buffer(
            suggestions.suggestions().first().cloned(),
            &mut editor,
            None,
        );

        assert_eq!(editor.get_buffer(), expected);
    }

    /// Insert mode has no caret widening, so it must keep the plain insertion
    /// point — the guard against the fix leaking into bar-cursor modes.
    #[test]
    fn completion_point_is_untouched_for_bar_cursors() {
        let mut editor = Editor::default();
        let mut lb = LineBuffer::new();
        lb.set_buffer("foo".to_string());
        editor.set_line_buffer(lb, UndoBehavior::CreateUndoPoint);
        editor.set_edit_mode(PromptEditMode::Vi(PromptViMode::Insert));

        assert_eq!(editor.completion_point(), editor.insertion_point());
    }

    #[test]
    fn parse_row_test() {
        let input = "search:6";
        let res = parse_selection_char(input, ':');

        assert_eq!(res.remainder, "search");
        assert_eq!(res.index, Some(6));
        assert_eq!(res.marker, Some(":6"));
    }

    #[cfg(feature = "bashisms")]
    #[test]
    fn handles_multi_byte_char_as_marker_and_number() {
        let buffer = "searchは6";
        let parse_result = parse_selection_char(buffer, 'は');

        assert_eq!(parse_result.remainder, "search");
        assert_eq!(parse_result.index, Some(6));
        assert_eq!(parse_result.marker, Some("は6"));
    }

    #[cfg(feature = "bashisms")]
    #[test]
    fn handles_multi_byte_char_as_double_marker() {
        let buffer = "Testはは";
        let parse_result = parse_selection_char(buffer, 'は');

        assert_eq!(parse_result.remainder, "Test");
        assert_eq!(parse_result.index, Some(0));
        assert_eq!(parse_result.marker, Some("はは"));
        assert!(matches!(parse_result.action, ParseAction::LastCommand));
    }

    #[cfg(feature = "bashisms")]
    #[test]
    fn handles_multi_byte_char_as_remainder() {
        let buffer = "Testは!!";
        let parse_result = parse_selection_char(buffer, '!');

        assert_eq!(parse_result.remainder, "Testは");
        assert_eq!(parse_result.index, Some(0));
        assert_eq!(parse_result.marker, Some("!!"));
        assert!(matches!(parse_result.action, ParseAction::LastCommand));
    }

    #[cfg(feature = "bashisms")]
    #[test]
    fn parse_double_char() {
        let input = "search!!";
        let res = parse_selection_char(input, '!');

        assert_eq!(res.remainder, "search");
        assert_eq!(res.index, Some(0));
        assert_eq!(res.marker, Some("!!"));
        assert!(matches!(res.action, ParseAction::LastCommand));
    }

    #[cfg(feature = "bashisms")]
    #[test]
    fn parse_last_token() {
        let input = "!$";
        let res = parse_selection_char(input, '!');

        assert_eq!(res.remainder, "");
        assert_eq!(res.index, Some(0));
        assert_eq!(res.marker, Some("!$"));
        assert!(matches!(res.action, ParseAction::LastToken));
    }

    #[test]
    fn parse_row_other_marker_test() {
        let input = "search?9";
        let res = parse_selection_char(input, '?');

        assert_eq!(res.remainder, "search");
        assert_eq!(res.index, Some(9));
        assert_eq!(res.marker, Some("?9"));
    }

    #[test]
    fn parse_row_double_test() {
        let input = "ls | where:16";
        let res = parse_selection_char(input, ':');

        assert_eq!(res.remainder, "ls | where");
        assert_eq!(res.index, Some(16));
        assert_eq!(res.marker, Some(":16"));
    }

    #[test]
    fn parse_row_empty_test() {
        let input = ":10";
        let res = parse_selection_char(input, ':');

        assert_eq!(res.remainder, "");
        assert_eq!(res.index, Some(10));
        assert_eq!(res.marker, Some(":10"));
    }

    #[test]
    fn parse_row_fake_indicator_test() {
        let input = "let a: another :10";
        let res = parse_selection_char(input, ':');

        assert_eq!(res.remainder, "let a: another ");
        assert_eq!(res.index, Some(10));
        assert_eq!(res.marker, Some(":10"));
    }

    #[test]
    fn parse_row_no_number_test() {
        let input = "let a: another:";
        let res = parse_selection_char(input, ':');

        assert_eq!(res.remainder, "let a: another");
        assert_eq!(res.index, Some(0));
        assert_eq!(res.marker, Some(":"));
    }

    #[test]
    fn parse_empty_buffer_test() {
        let input = "";
        let res = parse_selection_char(input, ':');

        assert_eq!(res.remainder, "");
        assert_eq!(res.index, None);
        assert_eq!(res.marker, None);
    }

    #[test]
    fn parse_negative_direction() {
        let input = "!-2";
        let res = parse_selection_char(input, '!');

        assert_eq!(res.remainder, "");
        assert_eq!(res.index, Some(2));
        assert_eq!(res.marker, Some("!-2"));
        assert!(matches!(res.action, ParseAction::BackwardSearch));
    }

    // A number past `usize` has no index, rather than one wrapped around to
    // a small number that names something else.
    #[rstest]
    #[case::ending_the_input("!99999999999999999999", "!99999999999999999999")]
    #[case::before_more_text("!18446744073709551617 x", "!18446744073709551617")]
    #[case::counting_back("!-99999999999999999999", "!-99999999999999999999")]
    fn parse_number_too_large_has_no_index(#[case] input: &str, #[case] marker: &str) {
        let res = parse_selection_char(input, '!');

        assert_eq!(res.remainder, "");
        assert_eq!(res.index, None);
        assert_eq!(res.marker, Some(marker));
    }

    #[rstest]
    #[case::inserted_word("this is a new string", "this is a string", 10, "new ")]
    #[case::appended("this is a new string", "this is", 7, " a new string")]
    #[case::new_shorter("this is the", "this is the original", 11, "")]
    #[case::inserted_inside_parens("let a = (insert) | ", "let a = () | ", 9, "insert")]
    #[case::tail_differs("this is a new another", "this is a string", 10, "new another")]
    #[case::inserted_words(
        "this is a new something string",
        "this is a string",
        10,
        "new something "
    )]
    #[case::empty_old("this new another", "", 0, "this new another")]
    #[case::nothing_shared("this new another", "complete different string", 0, "this new another")]
    #[case::equal("this new another", "this new another", 16, "")]
    #[case::multibyte_diff("ｎｕｓｈｅｌｌ", "ｎｕｌｌ", 6, "ｓｈｅ")]
    #[case::multibyte_prefix("héllo wörld", "héllo", 6, " wörld")]
    #[case::repeat("ee", "e", 1, "e")]
    #[case::repeat_twice("eee", "e", 1, "ee")]
    #[case::old_is_prefix_and_reappears("abcb", "ab", 2, "cb")]
    fn string_difference_is_the_text_typed_after_the_prefix(
        #[case] new: &str,
        #[case] old: &str,
        #[case] start: usize,
        #[case] diff: &str,
    ) {
        assert_eq!(string_difference(new, old), (start, diff));
    }

    #[rstest]
    #[case::ascii(vec!["nushell", "null"], 2)]
    #[case::non_ascii(vec!["ｎｕｓｈｅｌｌ", "ｎｕｌｌ"], 6)]
    // https://github.com/nushell/nushell/pull/16765#issuecomment-3384411809
    #[case::unsorted(vec!["a", "b", "ab"], 0)]
    #[case::should_be_case_sensitive(vec!["a", "A"], 0)]
    #[case::first_suggestion_longest(vec!["foobar", "foo"], 3)]
    fn test_derive_common_prefix(#[case] input: Vec<&str>, #[case] expected: usize) {
        let input: Vec<_> = input
            .into_iter()
            .map(|s| Suggestion {
                value: s.into(),
                ..Default::default()
            })
            .collect();
        // Shared default span, empty buffer: gate reduces to "non-empty prefix?"
        let partial = derive_common_prefix("", &input);

        match expected {
            0 => assert!(partial.is_none()),
            len => assert_eq!(partial.unwrap().insert.len(), len),
        }
    }

    /// Editor holding `line`, with the cursor at its end
    fn editor_with(line: &str) -> Editor {
        let mut editor = Editor::default();
        editor.set_buffer(line.to_string(), UndoBehavior::CreateUndoPoint);
        editor
    }

    /// Fresh display for `values`, without a completer-supplied partial
    fn display_for(editor: &Editor, values: Vec<Suggestion>) -> CompletionDisplay {
        CompletionDisplay::from_result(CompletionResult::fresh(values), &[], editor)
            .expect("a fresh result always has a display")
    }

    /// Suggestions of `value` over `range` each
    fn suggestions(values: &[(&str, Range<usize>)]) -> Vec<Suggestion> {
        values
            .iter()
            .map(|(value, range)| Suggestion {
                value: value.to_string(),
                span: Span::new(range.start, range.end),
                ..Default::default()
            })
            .collect()
    }

    /// Whether Tab inserted a common prefix, as the menus apply it to fresh
    /// results
    fn applied(display: &mut CompletionDisplay, editor: &mut Editor) -> bool {
        display.apply_common_prefix(editor, true) != CommonPrefix::Unchanged
    }

    /// Values that all extend one span ending at the cursor stay the choices
    /// over the prefix they share, the one equal to the prefix and a lone one
    /// alike, and their spans move onto it. Provisional results are asked
    /// for again instead.
    #[rstest]
    #[case::two_values(&["a b", "a c"], "foo a ")]
    #[case::one_is_the_prefix(&["a b", "a b c"], "foo a b")]
    #[case::a_lone_value(&["a b"], "foo a b")]
    fn a_common_prefix_keeps_the_choices_that_extend_it(
        #[case] values: &[&str],
        #[case] expected: &str,
        #[values(true, false)] fresh: bool,
    ) {
        let mut editor = editor_with("foo ");
        let values = values
            .iter()
            .map(|value| (*value, 4..4))
            .collect::<Vec<_>>();
        let mut display = display_for(&editor, suggestions(&values));

        let outcome = display.apply_common_prefix(&mut editor, fresh);

        assert_eq!(editor.get_buffer(), expected);
        if !fresh {
            assert_eq!(outcome, CommonPrefix::Inserted);
            assert!(!display.retains_prefix_for(&editor));
            return;
        }
        assert_eq!(outcome, CommonPrefix::Retained);
        assert!(display.retains_prefix_for(&editor));
        let last = values.len() - 1;
        display.accept(last, &mut editor, None);
        assert_eq!(editor.get_buffer(), format!("foo {}", values[last].0));
    }

    /// A prefix the values do not all extend from the cursor is inserted,
    /// and the menu has to ask for new choices: when their spans differ, and
    /// when the cursor stands before the end of their span.
    #[rstest]
    #[case::spans_differ("x ab", 4, &[("abc1", 2..4), ("x abc2", 0..4)], "x abc")]
    #[case::cursor_before_the_span_end("ab cd", 1, &[("abx1", 0..2), ("abx2", 0..2)], "abx cd")]
    fn a_common_prefix_the_choices_cannot_keep_asks_again(
        #[case] line: &str,
        #[case] cursor: usize,
        #[case] values: &[(&str, Range<usize>)],
        #[case] expected: &str,
    ) {
        let mut editor = editor_with(line);
        editor.line_buffer_mut().set_insertion_point(cursor);
        let mut display = display_for(&editor, suggestions(values));

        assert_eq!(
            display.apply_common_prefix(&mut editor, true),
            CommonPrefix::Inserted
        );
        assert_eq!(editor.get_buffer(), expected);
        assert!(!display.retains_prefix_for(&editor));
    }

    /// Tab on `line` with suggestions that replace different spans: only text that
    /// every suggestion would leave on the line is inserted.
    #[rstest]
    // nushell `foo re`: a file replaces `re`, subcommands replace `foo re`
    #[case::file_first(
        "foo re",
        &[("README.md", 4..6), ("foo rebase", 0..6), ("foo rebuild", 0..6)],
        "foo re"
    )]
    #[case::subcommands_first(
        "foo re",
        &[("foo rebase", 0..6), ("foo rebuild", 0..6), ("README.md", 4..6)],
        "foo re"
    )]
    #[case::spans_agree_in_part("foo re", &[("rebase", 4..6), ("foo rebuild", 0..6)], "foo reb")]
    #[case::spans_agree("x ab", &[("abc1", 2..4), ("abc2", 2..4), ("x abc3", 0..4)], "x abc")]
    // `abcb` (`a` replaced, `b` kept) and `abcd` share `abc`
    #[case::ends_differ("ab", &[("abc", 0..1), ("abcd", 0..2)], "abc")]
    fn common_prefix_keeps_what_every_span_agrees_on(
        #[case] line: &str,
        #[case] values: &[(&str, Range<usize>)],
        #[case] expected: &str,
    ) {
        let mut editor = editor_with(line);
        let values = values
            .iter()
            .map(|(value, range)| Suggestion {
                value: value.to_string(),
                span: Span::new(range.start, range.end),
                ..Default::default()
            })
            .collect();
        let mut display = display_for(&editor, values);

        assert_eq!(applied(&mut display, &mut editor), line != expected);
        assert_eq!(editor.get_buffer(), expected);
    }

    /// Mirrors demo example: `DefaultCompleter` suggests entries for the last word
    /// (replacing `th` or `he`) and for the whole line (replacing all of it).
    #[rstest]
    // `this is the reedline crate` over `th` would repeat `this is `
    #[case::disagree("this is th", "this is th")]
    // `hello world` for the last word, `hello word` for the line
    #[case::agree_in_part(
        "hello another very large option for hello w",
        "hello another very large option for hello wor"
    )]
    #[case::agree(
        "hello another very large option for he",
        "hello another very large option for hello "
    )]
    fn common_prefix_over_default_completer_word_groups(
        #[case] line: &str,
        #[case] expected: &str,
    ) {
        let mut completer = DefaultCompleter::new_with_wordlen(
            vec![
                "test".into(),
                "hello world".into(),
                "hello another very large option for hello word that will force one column".into(),
                "this is the reedline crate".into(),
            ],
            2,
        );
        let mut editor = editor_with(line);
        let mut display =
            CompletionDisplay::from_result(completer.complete(line, line.len()), &[], &editor)
                .expect("a fresh result always has a display");

        assert_eq!(applied(&mut display, &mut editor), line != expected);
        assert_eq!(editor.get_buffer(), expected);
    }

    /// Verifies fallback to built-in derivation without completer-supplied Partial
    #[test]
    fn common_prefix_falls_back_to_derivation_without_a_completer_supplied_partial() {
        let mut editor = editor_with("ab");

        // Mirrors demo example: "ab" + Tab -> longest prefix "abaaa"
        let values = ["abaaacas", "abaaac", "abaaaxyc", "abaaarabc"]
            .into_iter()
            .map(|value| Suggestion {
                value: value.to_string(),
                span: Span::new(0, 2),
                ..Default::default()
            })
            .collect();
        let mut display = display_for(&editor, values);

        assert!(applied(&mut display, &mut editor));
        assert_eq!(editor.get_buffer(), "abaaa");
    }

    #[rstest]
    #[case("foobar", 6, None, InputMode::CursorPrefix, "foobar", 6)]
    #[case("foo\r\nbar", 5, None, InputMode::CursorPrefix, "foo\r\n", 5)]
    #[case("foo\nbar", 4, None, InputMode::CursorPrefix, "foo\n", 4)]
    #[case("foobar", 6, None, InputMode::Diff, "", 6)]
    #[case("foobar", 3, Some("foobar"), InputMode::Diff, "", 3)]
    #[case("foobar", 6, Some("foo"), InputMode::Diff, "bar", 6)]
    #[case("zzoo", 1, Some("zoo"), InputMode::Diff, "z", 1)]
    #[case("ls zzoo", 4, Some("ls zoo"), InputMode::Diff, "z", 4)]
    #[case("é 猫猫", 6, Some("é 猫"), InputMode::Diff, "猫", 6)]
    #[case("abax", 2, Some("ax"), InputMode::Diff, "ab", 2)]
    #[case("foo", 3, Some("foobar"), InputMode::Diff, "", 3)]
    #[case("", 0, Some("foo"), InputMode::Diff, "", 0)]
    #[case("foobar", 6, Some("for"), InputMode::Diff, "oba", 5)]
    #[case("foobar baz", 3, None, InputMode::FullBuffer, "foobar baz", 3)]
    fn test_completer_input(
        #[case] buffer: String,
        #[case] insertion_point: usize,
        #[case] prev_input: Option<&str>,
        #[case] input_mode: InputMode,
        #[case] output: String,
        #[case] pos: usize,
    ) {
        assert_eq!(
            (output, pos),
            completer_input(&buffer, insertion_point, prev_input, input_mode)
        )
    }

    #[rstest]
    #[case("foobar baz", 6, "foobleh baz", 7, "bleh", 3, 6)]
    #[case("foobar baz", 6, "foo baz", 3, "", 3, 6)]
    #[case("foobar baz", 10, "foobleh", 7, "bleh", 3, 1000)]
    #[case::cursor_inside_span("whoam", 3, "whoami", 6, "whoami", 0, 5)]
    #[case::cursor_at_span_start("whoam", 0, "whoami", 6, "whoami", 0, 5)]
    #[case::cursor_inside_span_multibyte_replacement("whoam", 4, "🇯🇵", 8, "🇯🇵", 0, 5)]
    #[case::cursor_after_span("foobar baz", 8, "foobleh baz", 9, "bleh", 3, 6)]
    fn test_replace_in_buffer(
        #[case] orig_buffer: &str,
        #[case] orig_insertion_point: usize,
        #[case] new_buffer: &str,
        #[case] new_insertion_point: usize,
        #[case] value: String,
        #[case] start: usize,
        #[case] end: usize,
    ) {
        let mut editor = Editor::default();
        let mut line_buffer = LineBuffer::new();
        line_buffer.set_buffer(orig_buffer.to_owned());
        line_buffer.set_insertion_point(orig_insertion_point);
        editor.set_line_buffer(line_buffer, UndoBehavior::CreateUndoPoint);
        replace_in_buffer(
            Some(Suggestion {
                value,
                span: Span::new(start, end),
                ..Default::default()
            }),
            &mut editor,
            None,
        );
        assert_eq!(new_buffer, editor.get_buffer());
        assert_eq!(new_insertion_point, editor.insertion_point());

        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(orig_buffer, editor.get_buffer());
        assert_eq!(orig_insertion_point, editor.insertion_point());
    }

    #[rstest]
    #[case::full_buffer(
        "old content",
        11,
        "new",
        3,
        "new",
        Span::new(0, 0),
        OutputMode::FullBuffer
    )]
    #[case::full_buffer_cursor_mid(
        "whoam",
        3,
        "whoami",
        6,
        "whoami",
        Span::new(0, 0),
        OutputMode::FullBuffer
    )]
    #[case::full_buffer_cursor_start(
        "whoam",
        0,
        "whoami",
        6,
        "whoami",
        Span::new(0, 0),
        OutputMode::FullBuffer
    )]
    #[case::extend_to_end(
        "hello world",
        11,
        "hello rust",
        10,
        "rust",
        Span::new(6, 8),
        OutputMode::ExtendToEnd
    )]
    #[case::extend_to_end_cursor_inside(
        "hello world",
        7,
        "hello rust",
        10,
        "rust",
        Span::new(6, 8),
        OutputMode::ExtendToEnd
    )]
    fn test_replace_in_buffer_with_output_mode(
        #[case] orig_buffer: &str,
        #[case] orig_insertion_point: usize,
        #[case] new_buffer: &str,
        #[case] new_insertion_point: usize,
        #[case] value: String,
        #[case] span: Span,
        #[case] output_mode: OutputMode,
    ) {
        let mut editor = Editor::default();
        let mut line_buffer = LineBuffer::new();
        line_buffer.set_buffer(orig_buffer.to_owned());
        line_buffer.set_insertion_point(orig_insertion_point);
        editor.set_line_buffer(line_buffer, UndoBehavior::CreateUndoPoint);
        replace_in_buffer(
            Some(Suggestion {
                value,
                span,
                ..Default::default()
            }),
            &mut editor,
            Some(output_mode),
        );
        assert_eq!(new_buffer, editor.get_buffer());
        assert_eq!(new_insertion_point, editor.insertion_point());

        editor.run_edit_command(&EditCommand::Undo);
        assert_eq!(orig_buffer, editor.get_buffer());
        assert_eq!(orig_insertion_point, editor.insertion_point());
    }

    #[rstest]
    #[case::plain("Foo", vec![AnsiSegment { escape: None, text: "Foo" }])]
    #[case::unterminated("\x1b[", vec![AnsiSegment { escape: None, text: "\x1b[" }])]
    #[case::invalid(
        "\x1b[\x1b[mFoo",
        vec![
            AnsiSegment { escape: None, text: "\x1b[" },
            AnsiSegment { escape: None, text: "Foo" },
        ]
    )]
    #[case::no_args_reset(
        "\x1b[3m\x1b[m\x1b[2mFoo",
        vec![
            AnsiSegment { escape: None, text: "" },
            AnsiSegment { escape: Some("2m"), text: "Foo" },
        ]
    )]
    #[case::empty_reset_with_args_afterwards(
        "\x1b[3m\x1b[1;;20mFoo",
        vec![
            AnsiSegment { escape: None, text: "" },
            AnsiSegment { escape: Some("20m"), text: "Foo" },
        ]
    )]
    #[case::empty_reset_without_args_afterwards(
        "\x1b[3m\x1b[1;mFoo",
        vec![
            AnsiSegment { escape: None, text: "" },
            AnsiSegment { escape: None, text: "Foo" },
        ]
    )]
    #[case::zero_reset_without_args_afterwards(
        "\x1b[3m\x1b[10;0mFoo",
        vec![
            AnsiSegment { escape: None, text: "" },
            AnsiSegment { escape: None, text: "Foo" },
        ]
    )]
    #[case::multiple(
        "Foo\x1b[1;0;2m\x1b[2;3m\x1b[Bar\x1b[1;2m\x1b[2;3mBaz",
        vec![
            AnsiSegment { escape: None, text: "Foo" },
            AnsiSegment { escape: Some("2m\x1b[2;3m"), text: "\x1b[Bar" },
            AnsiSegment { escape: Some("1;2m\x1b[2;3m"), text: "Baz" },
        ]
    )]
    fn test_parse_ansi(#[case] s: &str, #[case] expected: Vec<AnsiSegment>) {
        assert_eq!(parse_ansi(s), expected);
    }

    #[test]
    fn style_fuzzy_suggestion() {
        let text_style = Style::new().fg(Color::Red);
        let match_style = Style::new().underline();
        let selected_style = Style::new().underline();
        let style1 = Style::new().on(Color::Blue);
        let style2 = Style::new().on(Color::Green);

        let expected = format!(
            "{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}",
            RESET,
            text_style.prefix(),
            selected_style.prefix(),
            style1.prefix(),
            "ab",
            RESET,
            text_style.prefix(),
            match_style.prefix(),
            style1.prefix(),
            "汉",
            RESET,
            text_style.prefix(),
            selected_style.prefix(),
            style1.prefix(),
            "d",
            RESET,
            text_style.prefix(),
            selected_style.prefix(),
            style2.prefix(),
            RESET,
            text_style.prefix(),
            match_style.prefix(),
            style2.prefix(),
            "y̆👩🏾",
            RESET,
            text_style.prefix(),
            selected_style.prefix(),
            style2.prefix(),
            "e",
            RESET,
            text_style.prefix(),
            selected_style.prefix(),
            "b@",
            RESET,
            text_style.prefix(),
            match_style.prefix(),
            "r",
            RESET,
        );
        let match_indices = &[
            2, // 汉
            4, 5, // y̆👩🏾
            9, // r
        ];
        assert_eq!(
            expected,
            style_suggestion(
                &format!("{}{}{}", style1.paint("ab汉d"), style2.paint("y̆👩🏾e"), "b@r"),
                match_indices,
                &text_style,
                &match_style,
                Some(&selected_style),
            )
        );
    }

    #[test]
    fn style_fuzzy_suggestion_out_of_bounds() {
        let text_style = Style::new().on(Color::Blue).bold();
        let match_style = Style::new().underline();

        let expected = format!(
            "{}{}{}{}{}{}{}{}",
            RESET,
            text_style.prefix(),
            "go",
            RESET,
            text_style.prefix(),
            match_style.prefix(),
            "o",
            RESET,
        );
        assert_eq!(
            expected,
            style_suggestion("goo", &[2, 3, 4, 6], &text_style, &match_style, None)
        );
    }

    #[rstest]
    #[case::no_ansi_shorter("asdf", 5, "asdf")]
    #[case::with_ansi_shorter(
        "\x1b[1;2;3;ma\x1b[1;15;ms\x1b[1;md\x1b[1;mf",
        5,
        "\x1b[1;2;3;ma\x1b[1;15;ms\x1b[1;md\x1b[1;mf"
    )]
    // Ｈ has width 2
    #[case::no_ansi_one_longer("asdfＨ", 5, "as...")]
    #[case::no_ansi_result_thinner_than_max("aＨＨＨ", 5, "a...")]
    #[case::with_ansi_exact_width("\x1b[2masd\x1b[2;3;mＨ", 5, "\x1b[2masd\x1b[2;3;mＨ")]
    #[case::no_ansi_nothing_left("foobar", 3, "...")]
    #[case::trunc_with_short_segments("foobar\x1b[1;ma\x1b[2;mb\x1b[3;mc", 8, "fooba...")]
    #[case::trunc_with_long_segment("foo\x1b[1;mBarbaz\x1b[2;mExtra", 8, "foo\x1b[0mBa...")]
    // The cases below pin which segment the cut lands in and where inside it,
    // with well-formed SGR escapes (no trailing `;`, which the parser reads as a reset).
    #[case::style_survives_the_cut("\x1b[1mabcdef", 4, "\x1b[1ma...")]
    #[case::cut_on_a_segment_boundary_keeps_its_escape("ab\x1b[1mcd\x1b[2mef", 5, "ab\x1b[1m...")]
    #[case::earlier_segment_fits_only_without_dots(
        "ab\x1b[1mcd\x1b[2mefgh",
        7,
        "ab\x1b[1mcd\x1b[2m..."
    )]
    #[case::cut_lands_in_the_first_of_two_without_dots(
        "ab\x1b[1mcd\x1b[2me\x1b[3mfghij",
        6,
        "ab\x1b[1mc..."
    )]
    #[case::overflow_segment_has_no_room_left(
        "abc\x1b[1mde\x1b[2mfghij",
        8,
        "abc\x1b[1mde\x1b[2m..."
    )]
    #[case::wide_grapheme_starts_the_overflow_segment(
        "ab\x1b[1m\u{ff28}\u{ff28}\x1b[2mcd",
        5,
        "ab\x1b[1m..."
    )]
    #[case::empty_text_segment_between_escapes("a\x1b[1m\x1b[2mbcdefg", 5, "a\x1b[1m\x1b[2mb...")]
    #[case::reset_inside_the_kept_part("\x1b[1mab\x1b[0mcdef", 5, "\x1b[1mab\x1b[0m...")]
    #[case::reset_after_the_cut("\x1b[1mab\x1b[0mcdef", 4, "\x1b[1ma...")]
    #[case::max_width_below_the_suffix("abcdef", 2, "...")]
    #[case::max_width_zero("abcdef", 0, "...")]
    fn test_truncate_with_ansi(
        #[case] value: &str,
        #[case] max_width: usize,
        #[case] expected: &str,
    ) {
        assert_eq!(expected, truncate_with_ansi(value, max_width));
    }

    /// A completer's match indices count the graphemes of what it gave. They
    /// used to be dropped once escaping changed the text, so a fuzzy match lost
    /// its highlighting to a search for the typed text. They move with the
    /// escape instead.
    #[rstest]
    #[case::after_a_control(None, "a\x07bc", vec![2, 3], vec![3, 4])]
    #[case::the_control_itself(None, "a\x07b", vec![1], vec![1, 2])]
    #[case::sgr_escaped_in_a_value(None, "\x1b[1mx", vec![4], vec![5])]
    #[case::sgr_kept_in_a_display(Some("\x1b[1mx\x1b[0m\x01y"), "xy", vec![2], vec![3])]
    fn match_indices_move_with_the_escape(
        #[case] display: Option<&str>,
        #[case] value: &str,
        #[case] indices: Vec<usize>,
        #[case] moved: Vec<usize>,
    ) {
        let suggestion = Suggestion {
            value: value.to_string(),
            display_override: display.map(str::to_string),
            match_indices: Some(indices),
            ..Default::default()
        };
        let escaped = escape_suggestions(vec![suggestion].into());
        assert_eq!(escaped[0].match_indices, Some(moved));
    }

    #[test]
    fn moved_indices_highlight_what_matched() {
        let suggestion = Suggestion {
            value: "a\x07bc".to_string(),
            match_indices: Some(vec![2, 3]),
            ..Default::default()
        };
        let escaped = escape_suggestions(vec![suggestion].into());
        let shown = escaped[0].display_value();
        let indices = get_match_indices(shown, &escaped[0].match_indices, "zz");
        let rendered = style_suggestion(
            shown,
            &indices,
            &Style::new(),
            &Style::new().underline(),
            None,
        );
        assert!(rendered.ends_with("\x1b[4mbc\x1b[0m"), "{rendered:?}");
    }

    /// A completer's indices need not be in order, nor given once each.
    #[test]
    fn shown_indices_take_indices_in_any_order() {
        let shown = |indices: &[usize]| shown_indices("a\x07bc", indices, false, escape_control);
        assert_eq!(shown(&[3, 2, 3]), vec![3, 4]);
        assert_eq!(shown(&[2, 3]), vec![3, 4]);
    }

    #[test]
    fn escaped_indices_stay_aligned_when_combining_mark_follows_escaped_control() {
        let suggestion = Suggestion {
            value: "\x07\u{301}b".into(),
            match_indices: Some(vec![2]),
            ..Default::default()
        };
        let escaped = escape_suggestions(vec![suggestion].into());
        assert_eq!(escaped[0].display_value(), "^G\u{301}b");
        assert_eq!(escaped[0].match_indices, Some(vec![2]));
    }
}
