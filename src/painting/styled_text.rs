use std::fmt::Write as _;

use nu_ansi_term::Style;

use crate::core_editor::{ensure_grapheme_boundary_next, ensure_grapheme_boundary_prev};
use crate::terminal_extensions::semantic_prompt::{PromptKind, SemanticPromptMarkers};
use crate::Prompt;

use super::frame::Span;
use super::utils::{escape_control, strip_ansi};

/// A representation of a buffer with styling, used for doing syntax highlighting
#[derive(Clone)]
pub struct StyledText {
    /// The component, styled parts of the text
    pub buffer: Vec<(Style, String)>,
}

impl Default for StyledText {
    fn default() -> Self {
        Self::new()
    }
}

impl StyledText {
    /// Construct a new `StyledText`
    pub const fn new() -> Self {
        Self { buffer: vec![] }
    }

    /// Add a new styled string to the buffer
    pub fn push(&mut self, styled_string: (Style, String)) {
        self.buffer.push(styled_string);
    }

    /// Restyle the byte range `from..to` of the whole buffer.
    ///
    /// The bounds are snapped outward to grapheme boundaries, so a range that
    /// lands inside a multi-byte character or a combining sequence styles the
    /// whole grapheme instead of splitting it. Pairs the range does not touch
    /// are kept whole; no zero-length pair is ever produced.
    pub fn style_range(&mut self, from: usize, to: usize, new_style: Style) {
        let (from, to) = (from.min(to), from.max(to));
        let mut rebuilt = Vec::with_capacity(self.buffer.len() + 2);
        let mut start = 0;
        for (style, text) in std::mem::take(&mut self.buffer) {
            let end = start + text.len();
            // Where the range meets this pair, in the pair's own byte offsets.
            let lo = ensure_grapheme_boundary_prev(&text, from.clamp(start, end) - start);
            let hi = ensure_grapheme_boundary_next(&text, to.clamp(start, end) - start);

            match (text.get(..lo), text.get(lo..hi), text.get(hi..)) {
                (Some(before), Some(styled), Some(after)) if lo < hi => {
                    let pieces = [(style, before), (new_style, styled), (style, after)];
                    rebuilt.extend(
                        pieces
                            .into_iter()
                            .filter(|(_, piece)| !piece.is_empty())
                            .map(|(style, piece)| (style, piece.to_string())),
                    );
                }
                // The range does not touch this pair, or (after snapping, which
                // makes this unreachable) a bound is not a char boundary: keep
                // the pair whole either way.
                _ => rebuilt.push((style, text)),
            }
            start = end;
        }
        self.buffer = rebuilt;
    }

    /// Partition `self.buffer` at `insertion_point`, snapping any mid-pair
    /// byte offset to the start of the containing grapheme.
    fn split_at_insertion_point(&self, insertion_point: usize) -> BufferSplit<'_> {
        let mut current_idx = 0;
        for (idx, (style, text)) in self.buffer.iter().enumerate() {
            let end = current_idx + text.len();
            if current_idx >= insertion_point {
                return BufferSplit {
                    before: &self.buffer[..idx],
                    split: None,
                    after: &self.buffer[idx..],
                };
            }
            if end > insertion_point {
                // `insertion_point` is a public byte offset and can land inside
                // a multi-byte character or a combining sequence. Snap it to
                // the start of the containing grapheme, as `style_range` does.
                let offset = ensure_grapheme_boundary_prev(text, insertion_point - current_idx);
                let (left, right) = text.split_at(offset);
                return BufferSplit {
                    before: &self.buffer[..idx],
                    split: Some((style, left, right)),
                    after: &self.buffer[idx + 1..],
                };
            }
            current_idx = end;
        }
        BufferSplit {
            before: &self.buffer,
            split: None,
            after: &[],
        }
    }

    /// Render the styled string. We use the insertion point to render around so that
    /// we can properly write out the styled string to the screen and find the correct
    /// place to put the cursor. This assumes a logic that prints the first part of the
    /// string, saves the cursor position, prints the second half, and then restores
    /// the cursor position
    ///
    /// Also inserts the multiline continuation prompt with optional semantic markers
    pub fn render_around_insertion_point(
        &self,
        insertion_point: usize,
        prompt: &dyn Prompt,
        use_ansi_coloring: bool,
        semantic_markers: Option<&dyn SemanticPromptMarkers>,
    ) -> (String, String) {
        let split = self.split_at_insertion_point(insertion_point);
        let multiline_prompt = prompt.render_prompt_multiline_indicator();
        let prompt_style = Style::new().fg(prompt.get_prompt_multiline_color());
        let formatted_multiline_prompt =
            format_continuation(&multiline_prompt, semantic_markers, false);

        let left_string = render_runs(
            split.before_runs(),
            &prompt_style,
            &formatted_multiline_prompt,
            use_ansi_coloring,
        );
        let right_string = render_runs(
            split.after_runs(),
            &prompt_style,
            &formatted_multiline_prompt,
            use_ansi_coloring,
        );
        (left_string, right_string)
    }

    /// Render only the portion of the styled string after `insertion_point`,
    /// matching the second element of [`Self::render_around_insertion_point`].
    ///
    /// The frame layout draws from [`Self::render_buffer_around`] spans and
    /// never reads `before_cursor`; only the after-cursor text is still needed
    /// for `Painter::move_cursor_to_end` on exit. Skipping the before-cursor
    /// side avoids rendering and allocating a full ANSI string for the prefix
    /// on every paint, and does no formatting work at all when the cursor is at
    /// the end of the buffer.
    pub(crate) fn render_after_insertion_point(
        &self,
        insertion_point: usize,
        prompt: &dyn Prompt,
        use_ansi_coloring: bool,
        semantic_markers: Option<&dyn SemanticPromptMarkers>,
    ) -> String {
        let split = self.split_at_insertion_point(insertion_point);
        if split.is_after_empty() {
            return String::new();
        }

        let multiline_prompt = prompt.render_prompt_multiline_indicator();
        let prompt_style = Style::new().fg(prompt.get_prompt_multiline_color());
        let formatted_multiline_prompt =
            format_continuation(&multiline_prompt, semantic_markers, false);

        render_runs(
            split.after_runs(),
            &prompt_style,
            &formatted_multiline_prompt,
            use_ansi_coloring,
        )
    }

    /// The buffer around `insertion_point` as styled runs of its own text,
    /// split where [`StyledText::render_around_insertion_point`] splits it.
    ///
    /// For the frame layout, which draws what that render writes into the
    /// string itself: the continuation after each newline, the caret form
    /// of a control character and the blank a selected newline shows on.
    /// Left to the layout, none of them is counted as a grapheme of the
    /// buffer, and the text of a run is the editor's, byte for byte.
    ///
    /// The style reaches the layout as the escapes [`Style::paint`] would
    /// write around each line, none without `use_ansi_coloring`.
    /// [`Span::newline_shows`] is the one thing a style says besides. It
    /// holds without coloring too, as the blank is drawn without it.
    pub(crate) fn render_buffer_around(
        &self,
        insertion_point: usize,
        use_ansi_coloring: bool,
    ) -> (Vec<Span>, Vec<Span>) {
        let span = |(style, text): (&Style, &str)| {
            let (prefix, suffix) = if use_ansi_coloring {
                (style.prefix().to_string(), style.suffix().to_string())
            } else {
                (String::new(), String::new())
            };
            Span {
                prefix,
                text: text.to_string(),
                suffix,
                newline_shows: shows_on_a_blank_cell(style),
            }
        };
        let split = self.split_at_insertion_point(insertion_point);
        let before = split.before_runs().map(span).collect();
        let after = split.after_runs().map(span).collect();
        (before, after)
    }

    /// Apply the ANSI style formatting to the full string.
    pub fn render_simple(&self) -> String {
        self.buffer
            .iter()
            .map(|(style, text)| style.paint(escape_control(text)).to_string())
            .collect()
    }

    /// Get the unformatted text as a single continuous string.
    pub fn raw_string(&self) -> String {
        self.buffer.iter().map(|(_, str)| str.as_str()).collect()
    }
}

/// `StyledText::buffer` partitioned around an insertion point.
struct BufferSplit<'a> {
    before: &'a [(Style, String)],
    split: Option<(&'a Style, &'a str, &'a str)>,
    after: &'a [(Style, String)],
}

impl<'a> BufferSplit<'a> {
    fn is_after_empty(&self) -> bool {
        self.split.is_none() && self.after.is_empty()
    }

    fn before_runs(&self) -> impl Iterator<Item = (&'a Style, &'a str)> {
        self.before
            .iter()
            .map(|(style, text)| (style, text.as_str()))
            .chain(self.split.map(|(style, left, _)| (style, left)))
    }

    fn after_runs(&self) -> impl Iterator<Item = (&'a Style, &'a str)> {
        self.split
            .map(|(style, _, right)| (style, right))
            .into_iter()
            .chain(
                self.after
                    .iter()
                    .map(|(style, text)| (style, text.as_str())),
            )
    }
}

/// Whether `style` would make a blank cell look different from unstyled text.
///
/// A space has no glyph, so a foreground colour and every weight-ish attribute
/// (bold, dim, italic, blink) have nothing to act on. A background paints the
/// cell, reversed colours paint the foreground *as* the background, and a rule
/// through or under the cell is drawn regardless of what is in it.
///
/// `Style::reverse()` is the one that matters in practice: it is the natural way
/// to write a selection style and it leaves `background` at `None`, so a check
/// for a background alone silently excludes it.
fn shows_on_a_blank_cell(style: &Style) -> bool {
    style.background.is_some() || style.is_reverse || style.is_underline || style.is_strikethrough
}

/// What follows each newline of the buffer: the multiline indicator, wrapped in
/// secondary prompt markers when the terminal gets them
/// (`\n` + `A;k=s` + indicator + `B`).
///
/// `reflowed` takes [`SemanticPromptMarkers::reflowed_prompt_start`] as the
/// `A`, for text the painter draws.
fn format_continuation(
    multiline_prompt: &str,
    semantic_markers: Option<&dyn SemanticPromptMarkers>,
    reflowed: bool,
) -> String {
    match semantic_markers {
        Some(markers) => {
            let start = if reflowed {
                markers.reflowed_prompt_start(PromptKind::Secondary)
            } else {
                markers.prompt_start(PromptKind::Secondary)
            };
            format!(
                "\n{start}{multiline_prompt}{}",
                markers.command_input_start()
            )
        }
        None => format!("\n{multiline_prompt}"),
    }
}

/// Gives each line a hint continues onto the multiline indicator the buffer's
/// lines get (#530), so a multi-line hint lines up with the text it completes.
///
/// The indicator goes in unstyled, inside whatever style the hinter has open
/// at the newline, so it is drawn like the hint and marks those rows as not
/// typed yet, rather than in the prompt's multiline color.
///
/// A marked indicator gets the reflowed prompt start, see
/// [`SemanticPromptMarkers::reflowed_prompt_start`].
pub(crate) fn continue_hint_lines(
    hint: String,
    prompt: &dyn Prompt,
    use_ansi_coloring: bool,
    semantic_markers: Option<&dyn SemanticPromptMarkers>,
) -> String {
    if !hint.contains('\n') {
        return hint;
    }

    // Stripped, since a reset in a styled indicator would end the hint's style
    // for the rest of the row.
    let continuation = format_continuation(
        &strip_ansi(&prompt.render_prompt_multiline_indicator()),
        semantic_markers,
        true,
    );
    // Without coloring the buffer drops its markers too, see
    // `render_around_insertion_point`.
    let continuation = if use_ansi_coloring {
        continuation
    } else {
        strip_ansi(&continuation)
    };
    hint.replace('\n', &continuation)
}

#[cfg(test)]
fn render_as_string(
    renderable: &(Style, String),
    prompt_style: &Style,
    multiline_prompt: &str,
    semantic_markers: Option<&dyn SemanticPromptMarkers>,
) -> String {
    let mut rendered = String::new();
    let formatted_multiline_prompt = format_continuation(multiline_prompt, semantic_markers, false);
    push_rendered_text(
        &mut rendered,
        &renderable.0,
        &renderable.1,
        prompt_style,
        &formatted_multiline_prompt,
    );
    rendered
}

fn render_runs<'a>(
    runs: impl IntoIterator<Item = (&'a Style, &'a str)>,
    prompt_style: &Style,
    formatted_multiline_prompt: &str,
    use_ansi_coloring: bool,
) -> String {
    let mut rendered = String::new();
    for (style, text) in runs {
        push_rendered_text(
            &mut rendered,
            style,
            text,
            prompt_style,
            formatted_multiline_prompt,
        );
    }
    if use_ansi_coloring {
        rendered
    } else {
        strip_ansi(&rendered)
    }
}

fn push_rendered_text(
    rendered: &mut String,
    style: &Style,
    text: &str,
    prompt_style: &Style,
    formatted_multiline_prompt: &str,
) {
    // `split` consumes the `\n`, so a terminator has no glyph left to carry the
    // style and a selection covering it paints nothing. Every piece but the last
    // had one consumed after it: give those a cell, and the `\n` itself comes
    // back with the multiline prompt.
    //
    // Only when the style would actually show on a blank cell, or a highlighter
    // that emits the buffer as one plain chunk would gain a stray space per line
    // in every mode. The `\r` of a CRLF is the terminator's own, thus the cell
    // replaces it; a trailing `\r` on the *last* piece is buffer content, and
    // shows as `^M` with every other control character.
    //
    // The cell is a real column, so `required_lines` and `cursor_pos` count it.
    // That shows up only on a selected line which exactly fills the terminal.
    let mut lines = text.split('\n').peekable();
    while let Some(line) = lines.next() {
        let terminated = lines.peek().is_some();
        let line = if terminated {
            line.strip_suffix('\r').unwrap_or(line)
        } else {
            line
        };
        let line = escape_control(line);

        // One `paint` for line and cell together: two would wrap each in its own
        // escape pair, and the rendered string is asserted verbatim.
        if terminated && shows_on_a_blank_cell(style) {
            let _ = write!(rendered, "{}", style.paint(format!("{line} ")));
        } else {
            let _ = write!(rendered, "{}", style.paint(line));
        }

        if terminated {
            let _ = write!(
                rendered,
                "{}",
                prompt_style.paint(formatted_multiline_prompt)
            );
        }
    }
}

#[cfg(test)]
mod test {
    use nu_ansi_term::{Color, Style};

    use super::strip_ansi;
    use crate::StyledText;
    use rstest::rstest;

    fn get_styled_text_template() -> (super::StyledText, Style, Style) {
        let before_style = Style::new().on(Color::Black);
        let after_style = Style::new().on(Color::Red);
        (
            super::StyledText {
                buffer: vec![
                    (before_style, "aaa".into()),
                    (before_style, "bbb".into()),
                    (before_style, "ccc".into()),
                ],
            },
            before_style,
            after_style,
        )
    }
    #[test]
    fn style_range_partial_update_one_part() {
        let (styled_text_template, before_style, after_style) = get_styled_text_template();
        let mut styled_text = styled_text_template.clone();
        styled_text.style_range(0, 1, after_style);
        assert_eq!(styled_text.buffer[0], (after_style, "a".into()));
        assert_eq!(styled_text.buffer[1], (before_style, "aa".into()));
        assert_eq!(styled_text.buffer[2], (before_style, "bbb".into()));
        assert_eq!(styled_text.buffer[3], (before_style, "ccc".into()));
    }
    #[test]
    fn style_range_complete_update_one_part() {
        let (styled_text_template, before_style, after_style) = get_styled_text_template();
        let mut styled_text = styled_text_template.clone();
        styled_text.style_range(0, 3, after_style);
        assert_eq!(styled_text.buffer[0], (after_style, "aaa".into()));
        assert_eq!(styled_text.buffer[1], (before_style, "bbb".into()));
        assert_eq!(styled_text.buffer[2], (before_style, "ccc".into()));
        assert_eq!(styled_text.buffer.len(), 3);
    }
    #[test]
    fn style_range_update_over_boundary() {
        let (styled_text_template, before_style, after_style) = get_styled_text_template();
        let mut styled_text = styled_text_template;
        styled_text.style_range(0, 5, after_style);
        assert_eq!(styled_text.buffer[0], (after_style, "aaa".into()));
        assert_eq!(styled_text.buffer[1], (after_style, "bb".into()));
        assert_eq!(styled_text.buffer[2], (before_style, "b".into()));
        assert_eq!(styled_text.buffer[3], (before_style, "ccc".into()));
    }
    #[test]
    fn style_range_update_over_part() {
        let (styled_text_template, before_style, after_style) = get_styled_text_template();
        let mut styled_text = styled_text_template;
        styled_text.style_range(1, 7, after_style);
        assert_eq!(styled_text.buffer[0], (before_style, "a".into()));
        assert_eq!(styled_text.buffer[1], (after_style, "aa".into()));
        assert_eq!(styled_text.buffer[2], (after_style, "bbb".into()));
        assert_eq!(styled_text.buffer[3], (after_style, "c".into()));
        assert_eq!(styled_text.buffer[4], (before_style, "cc".into()));
    }
    #[test]
    fn style_range_last_letter() {
        let (_, before_style, after_style) = get_styled_text_template();
        let mut styled_text = StyledText {
            buffer: vec![(before_style, "asdf".into())],
        };
        styled_text.style_range(3, 4, after_style);
        assert_eq!(styled_text.buffer[0], (before_style, "asd".into()));
        assert_eq!(styled_text.buffer[1], (after_style, "f".into()));
    }
    #[test]
    fn style_range_from_second_to_last() {
        let (_, before_style, after_style) = get_styled_text_template();
        let mut styled_text = StyledText {
            buffer: vec![(before_style, "asdf".into())],
        };
        styled_text.style_range(2, 3, after_style);
        assert_eq!(styled_text.buffer[0], (before_style, "as".into()));
        assert_eq!(styled_text.buffer[1], (after_style, "d".into()));
        assert_eq!(styled_text.buffer[2], (before_style, "f".into()));
    }
    /// The styled flag and text of each pair, so a case can state the whole
    /// segmentation on one line.
    fn segments(text: &StyledText, styled: Style) -> Vec<(bool, &str)> {
        text.buffer
            .iter()
            .map(|(style, s)| (*style == styled, s.as_str()))
            .collect()
    }

    // Byte offsets `from`/`to` against the "aaa" "bbb" "ccc" template. Cases
    // where the range starts or ends on a pair boundary produce no
    // zero-length pairs; the split-and-insert version used to leave them.
    #[rstest]
    #[case::empty_range_mid_pair(4, 4, &[(false, "aaa"), (false, "bbb"), (false, "ccc")])]
    #[case::empty_range_on_boundary(3, 3, &[(false, "aaa"), (false, "bbb"), (false, "ccc")])]
    #[case::empty_range_at_zero(0, 0, &[(false, "aaa"), (false, "bbb"), (false, "ccc")])]
    #[case::starts_on_boundary(3, 5, &[(false, "aaa"), (true, "bb"), (false, "b"), (false, "ccc")])]
    #[case::ends_on_boundary(1, 6, &[(false, "a"), (true, "aa"), (true, "bbb"), (false, "ccc")])]
    #[case::exactly_one_pair(3, 6, &[(false, "aaa"), (true, "bbb"), (false, "ccc")])]
    #[case::whole_buffer(0, 9, &[(true, "aaa"), (true, "bbb"), (true, "ccc")])]
    #[case::runs_past_the_end(7, 20, &[(false, "aaa"), (false, "bbb"), (false, "c"), (true, "cc")])]
    #[case::entirely_past_the_end(12, 20, &[(false, "aaa"), (false, "bbb"), (false, "ccc")])]
    #[case::spans_all_three(1, 8, &[(false, "a"), (true, "aa"), (true, "bbb"), (true, "cc"), (false, "c")])]
    #[case::reversed_bounds_are_swapped(8, 1, &[(false, "a"), (true, "aa"), (true, "bbb"), (true, "cc"), (false, "c")])]
    fn style_range_segmentation(
        #[case] from: usize,
        #[case] to: usize,
        #[case] expected: &[(bool, &str)],
    ) {
        let (mut text, _, after_style) = get_styled_text_template();
        text.style_range(from, to, after_style);
        assert_eq!(segments(&text, after_style), expected);
    }

    /// `from`/`to` are byte offsets; a highlighter that derives them from
    /// chars or graphemes can land inside a multi-byte character. That must
    /// not panic the paint path.
    #[rstest]
    #[case::end_inside_a_char("café", 0, 4)]
    #[case::start_inside_a_char("café", 4, 5)]
    #[case::both_inside_chars("ééé", 1, 3)]
    fn style_range_inside_a_multibyte_char_does_not_panic(
        #[case] text: &str,
        #[case] from: usize,
        #[case] to: usize,
    ) {
        let (_, before_style, after_style) = get_styled_text_template();
        let mut styled = StyledText {
            buffer: vec![(before_style, text.into())],
        };
        styled.style_range(from, to, after_style);
        // Whatever the split policy, the text itself must survive intact.
        assert_eq!(styled.raw_string(), text);
    }

    /// `insertion_point` is a byte offset from a caller of the public API; one
    /// derived from chars or graphemes can land inside a multi-byte character
    /// or combining/ZWJ grapheme cluster. All paint paths must snap to a
    /// grapheme boundary without panicking or losing text.
    #[rstest]
    #[case::inside_a_char("é", 1, "", "é")]
    #[case::inside_a_combining_sequence("e\u{301}x", 1, "", "e\u{301}x")]
    #[case::inside_a_zwj_grapheme("👨\u{200d}👩x", 4, "", "👨\u{200d}👩x")]
    #[case::after_combining_sequence("e\u{301}x", 3, "e\u{301}", "x")]
    fn insertion_point_snaps_to_a_grapheme_boundary(
        #[case] text: &str,
        #[case] insertion_point: usize,
        #[case] expected_left: &str,
        #[case] expected_right: &str,
    ) {
        let mut styled = StyledText::new();
        styled.push((Style::new(), text.into()));
        let prompt = crate::DefaultPrompt::default();

        let (left, right) =
            styled.render_around_insertion_point(insertion_point, &prompt, false, None);
        assert_eq!(strip_ansi(&left), expected_left);
        assert_eq!(strip_ansi(&right), expected_right);

        let after_only = styled.render_after_insertion_point(insertion_point, &prompt, false, None);
        assert_eq!(strip_ansi(&after_only), expected_right);

        let (before, after) = styled.render_buffer_around(insertion_point, false);
        let before_joined: String = before.iter().map(|span| span.text.as_str()).collect();
        let after_joined: String = after.iter().map(|span| span.text.as_str()).collect();
        assert_eq!(before_joined, expected_left);
        assert_eq!(after_joined, expected_right);
    }

    #[test]
    fn regression_style_range_cargo_run() {
        let (_, before_style, after_style) = get_styled_text_template();
        let mut styled_text = StyledText {
            buffer: vec![
                (before_style, "cargo".into()),
                (before_style, " ".into()),
                (before_style, "run".into()),
            ],
        };
        styled_text.style_range(8, 7, after_style);
        assert_eq!(styled_text.buffer[0], (before_style, "cargo".into()));
        assert_eq!(styled_text.buffer[1], (before_style, " ".into()));
        assert_eq!(styled_text.buffer[2], (before_style, "r".into()));
        assert_eq!(styled_text.buffer[3], (after_style, "u".into()));
        assert_eq!(styled_text.buffer[4], (before_style, "n".into()));
    }

    #[test]
    fn test_render_multiline_without_semantic_markers() {
        let style = Style::new();
        let renderable = (style, "line1\nline2".to_string());
        let prompt_style = Style::new();
        let multiline_prompt = "::: ";

        // Without semantic markers, just get newline + multiline prompt
        let result = super::render_as_string(&renderable, &prompt_style, multiline_prompt, None);
        assert!(result.contains("\n::: "));
        assert!(!result.contains("\x1b]133;A;k=s"));
    }

    #[test]
    fn test_render_multiline_with_semantic_markers() {
        use crate::terminal_extensions::semantic_prompt::Osc133Markers;
        let style = Style::new();
        let renderable = (style, "line1\nline2".to_string());
        let prompt_style = Style::new();
        let multiline_prompt = "::: ";
        let markers = Osc133Markers;

        // With semantic markers, should wrap multiline prompt with A;k=s and B
        let result =
            super::render_as_string(&renderable, &prompt_style, multiline_prompt, Some(&markers));
        // The result should contain the secondary prompt marker before ::: and B after
        assert!(result.contains("\x1b]133;A;k=s\x1b\\"));
        assert!(result.contains("\x1b]133;B\x1b\\"));
    }

    #[test]
    fn test_render_single_line_no_markers_emitted() {
        use crate::terminal_extensions::semantic_prompt::Osc133Markers;
        let style = Style::new();
        let renderable = (style, "single line".to_string());
        let prompt_style = Style::new();
        let multiline_prompt = "::: ";
        let markers = Osc133Markers;

        // Single line should not emit any markers
        let result =
            super::render_as_string(&renderable, &prompt_style, multiline_prompt, Some(&markers));
        assert!(!result.contains("\x1b]133;A;k=s"));
        assert!(!result.contains("\x1b]133;B"));
    }

    // --- the terminator cell (helix block cursor on a `\n`) ---

    #[test]
    fn lone_terminator_chunk_gets_a_painted_cell() {
        let style = Style::new().on(Color::LightGray);
        for text in ["\n", "\r\n"] {
            let result =
                super::render_as_string(&(style, text.to_string()), &Style::new(), "::: ", None);
            assert!(
                strip_ansi(&result).starts_with(' '),
                "{text:?} rendered {result:?}"
            );
            assert_eq!(
                result,
                format!("{}\n::: {}", style.paint(" "), style.paint(""))
            );
        }
    }

    /// What the frame layout gets: the editor's own text, with nothing drawn
    /// into it. The continuation, the caret form of the `^A` and the blank
    /// of the selected newline are the layout's to draw, so none of them
    /// can be taken for a grapheme of the buffer.
    #[test]
    fn the_runs_for_the_frame_hold_the_buffer_as_the_editor_has_it() {
        let sel = Style::new().reverse();
        let mut styled = StyledText {
            buffer: vec![(Style::new(), "a\x01 \r\nb".into())],
        };
        styled.style_range(2, 5, sel);

        let (before, after) = styled.render_buffer_around(3, true);

        let texts = |spans: &[super::Span]| -> Vec<String> {
            spans.iter().map(|span| span.text.clone()).collect()
        };
        assert_eq!(texts(&before), ["a\x01", " "]);
        assert_eq!(texts(&after), ["\r\n", "b"]);
        // Only the selected run shows its newline, and it brings the escapes
        // `paint` would write.
        assert!(before[1].newline_shows && after[0].newline_shows);
        assert!(!before[0].newline_shows && !after[1].newline_shows);
        assert_eq!(
            format!("{}x{}", after[0].prefix, after[0].suffix),
            sel.paint("x").to_string()
        );
        assert_eq!(before[0].prefix, "");
    }

    #[test]
    fn without_coloring_the_runs_bring_no_escapes_but_still_show_a_newline() {
        let styled = StyledText {
            buffer: vec![(Style::new().reverse(), "a\nb".into())],
        };

        let (before, after) = styled.render_buffer_around(3, false);

        assert!(after.is_empty());
        assert_eq!(before[0].prefix, "");
        assert_eq!(before[0].suffix, "");
        assert!(before[0].newline_shows);
    }

    #[test]
    fn the_cell_survives_the_split_at_the_caret() {
        // The real path. Helix rests the caret at the *start* of the covered
        // grapheme, so the insertion point lands exactly on the chunk boundary
        // and the terminator stays whole rather than being split in half.
        let sel = Style::new().on(Color::LightGray);
        let mut styled = StyledText {
            buffer: vec![(Style::new(), "ab\ncd".into())],
        };
        styled.style_range(2, 3, sel);
        let (left, right) =
            styled.render_around_insertion_point(2, &crate::DefaultPrompt::default(), false, None);
        assert_eq!(left, "ab");
        assert!(right.starts_with(' '), "right was {right:?}");
    }

    #[rstest]
    #[case::reverse(Style::new().reverse(), true)]
    #[case::background(Style::new().on(Color::LightGray), true)]
    #[case::underline(Style::new().underline(), true)]
    #[case::strikethrough(Style::new().strikethrough(), true)]
    #[case::foreground(Style::new().fg(Color::Green), false)]
    #[case::bold(Style::new().bold(), false)]
    #[case::plain(Style::new(), false)]
    fn only_a_style_that_shows_on_a_blank_cell_gets_one(
        #[case] style: Style,
        #[case] expected: bool,
    ) {
        // `examples/helix.rs` styles its selection with `Style::new().reverse()`,
        // which leaves `background` at `None` — a background-only check paints
        // nothing there, which is the whole selection invisible on a terminator.
        // A foreground or a weight has no glyph to act on in a space, so those
        // still get no cell.
        let mut styled = StyledText {
            buffer: vec![(Style::new(), "ab\ncd".into())],
        };
        styled.style_range(1, 4, style);
        let rendered: String = styled
            .buffer
            .iter()
            .map(|p| super::render_as_string(p, &Style::new(), "> ", None))
            .collect();
        let expected = if expected { "ab \n> cd" } else { "ab\n> cd" };
        assert_eq!(strip_ansi(&rendered), expected);
    }

    #[test]
    fn a_terminator_inside_a_wider_chunk_gets_a_cell_too() {
        // A word motion or any multi-grapheme selection crossing a line hands
        // the terminator over *inside* a wider chunk, which is the common case:
        // the terminator-only chunk above only happens stepping onto a `\n` from
        // an empty line. Every piece but the last had a `\n` consumed after it.
        let style = Style::new().on(Color::LightGray);
        let result =
            super::render_as_string(&(style, "a\nb".to_string()), &Style::new(), "::: ", None);
        assert_eq!(strip_ansi(&result), "a \n::: b");
    }

    #[test]
    fn a_trailing_terminator_in_a_wider_chunk_gets_a_cell() {
        // The shape a selection through the end of a line produces: content and
        // terminator in one chunk, nothing after it.
        let style = Style::new().on(Color::LightGray);
        for text in ["bar\n", "o bar\n"] {
            let result =
                super::render_as_string(&(style, text.to_string()), &Style::new(), "::: ", None);
            let first = strip_ansi(&result);
            let first = first.split('\n').next().unwrap().to_string();
            assert!(
                first.ends_with(' '),
                "{text:?} rendered first line {first:?}"
            );
        }
    }

    #[test]
    fn a_crlf_terminator_paints_a_cell_and_drops_the_carriage_return() {
        // `split('\n')` leaves the `\r` on the piece, so painting it raw emits a
        // real carriage return mid-line and snaps the terminal to column 0. The
        // `\r` belongs to the terminator, thus the cell replaces it.
        //
        // Asserted on the *raw* string: `strip_ansi` discards `\r` as a control
        // character, so a stripped assertion here would hold either way.
        let style = Style::new().on(Color::LightGray);
        let result =
            super::render_as_string(&(style, "bar\r\n".to_string()), &Style::new(), "::: ", None);
        assert!(!result.contains('\r'), "leaked a CR: {result:?}");
        assert_eq!(strip_ansi(&result).split('\n').next().unwrap(), "bar ");
    }

    #[test]
    fn a_trailing_carriage_return_is_not_a_terminator() {
        // The contrast with the case above: with no `\n` after it the `\r` is
        // buffer content on the last piece, so it is shown and gains no cell.
        // Shown as `^M`, not sent: a raw one would snap to column 0.
        let style = Style::new().on(Color::LightGray);
        let result =
            super::render_as_string(&(style, "bar\r".to_string()), &Style::new(), "::: ", None);
        assert!(!result.contains('\r'), "leaked a CR: {result:?}");
        assert_eq!(strip_ansi(&result), "bar^M");
    }

    #[test]
    fn escape_sequences_in_the_buffer_are_shown_not_sent() {
        // A pasted or completed line that erases itself and prints `ls` over
        // the top would show one command and run another.
        let buffer = "rm -rf ~ #\x1b[2K\x1b[Gls";
        let result = super::render_as_string(
            &(Style::new().fg(Color::Red), buffer.to_string()),
            &Style::new(),
            "::: ",
            None,
        );
        assert_eq!(strip_ansi(&result), "rm -rf ~ #^[[2K^[[Gls");
        assert!(!result.contains("\x1b[2K"), "sent an erase: {result:?}");
    }

    #[test]
    fn an_unstyled_wider_terminator_chunk_gains_nothing() {
        // The guard `008df78` cared about, at the generalized predicate: a
        // highlighter emitting the whole buffer as one unstyled chunk must not
        // gain a space on every line in every mode.
        let result = super::render_as_string(
            &(Style::new(), "a\nb\nc".to_string()),
            &Style::new(),
            "::: ",
            None,
        );
        assert_eq!(strip_ansi(&result), "a\n::: b\n::: c");
    }

    #[test]
    fn an_unstyled_terminator_chunk_gains_nothing() {
        // The non-helix exposure: a highlighter that pushes the whole buffer as
        // one chunk emits a bare `"\n"` for a newline-only buffer, with no
        // `style_range` involved. Every mode would gain a stray space.
        use crate::{Highlighter, SimpleMatchHighlighter};
        let styled = SimpleMatchHighlighter::default().highlight("\n", 0);
        assert_eq!(styled.buffer[0].0.background, None, "premise of this test");
        let (left, right) =
            styled.render_around_insertion_point(0, &crate::DefaultPrompt::default(), false, None);
        assert_eq!((left.as_str(), right.starts_with(' ')), ("", false));

        // A foreground-only style is the same case: nothing to show on a blank
        // cell, so no cell.
        let fg = Style::new().fg(Color::Green);
        let out = super::render_as_string(&(fg, "\n".to_string()), &Style::new(), "> ", None);
        assert_eq!(strip_ansi(&out), "\n> ");
    }

    #[test]
    fn an_empty_chunk_is_not_given_a_cell() {
        // `render_around_insertion_point` splits pairs and can hand us an empty
        // string; that must not gain a stray space.
        let style = Style::new().on(Color::LightGray);
        let result = super::render_as_string(&(style, String::new()), &Style::new(), "::: ", None);
        assert_eq!(strip_ansi(&result), "");
    }

    #[test]
    fn selecting_only_the_newline_paints_a_cell_end_to_end() {
        let sel = Style::new().on(Color::LightGray);
        let mut styled = StyledText {
            buffer: vec![(Style::new(), "ab\ncd".into())],
        };
        styled.style_range(2, 3, sel);
        assert_eq!(styled.buffer[1], (sel, "\n".into()));

        let rendered: String = styled
            .buffer
            .iter()
            .map(|p| super::render_as_string(p, &Style::new(), "> ", None))
            .collect();
        assert_eq!(strip_ansi(&rendered), "ab \n> cd");
    }

    #[test]
    fn render_after_insertion_point_matches_render_around_insertion_point() {
        use crate::terminal_extensions::semantic_prompt::{Osc133Markers, SemanticPromptMarkers};

        let prompt = crate::DefaultPrompt::default();
        let markers = Osc133Markers;

        let mut complex = StyledText {
            buffer: vec![
                (Style::new().fg(Color::Green), "ab\ncd\r\n".into()),
                (Style::new().on(Color::Red), "e\u{0301}日本\x01\n".into()),
                (Style::new().reverse(), "xy\r".into()),
                (Style::new().fg(Color::Yellow), String::new()),
            ],
        };
        complex.style_range(2, 3, Style::new().reverse());

        let cases = [StyledText::new(), complex];

        for styled in &cases {
            let len = styled.raw_string().len();
            for insertion_point in 0..=len + 2 {
                for use_ansi_coloring in [false, true] {
                    for semantic_markers in [None, Some(&markers as &dyn SemanticPromptMarkers)] {
                        let (_, expected) = styled.render_around_insertion_point(
                            insertion_point,
                            &prompt,
                            use_ansi_coloring,
                            semantic_markers,
                        );
                        let actual = styled.render_after_insertion_point(
                            insertion_point,
                            &prompt,
                            use_ansi_coloring,
                            semantic_markers,
                        );
                        assert_eq!(
                            actual, expected,
                            "mismatch at insertion_point={insertion_point}, ansi={use_ansi_coloring}, markers={}",
                            semantic_markers.is_some()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn render_after_insertion_point_skips_prompt_when_nothing_follows_cursor() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingPrompt(AtomicUsize);
        impl crate::Prompt for CountingPrompt {
            fn render_prompt_left(&self) -> std::borrow::Cow<'_, str> {
                "".into()
            }
            fn render_prompt_right(&self) -> std::borrow::Cow<'_, str> {
                "".into()
            }
            fn render_prompt_indicator(
                &self,
                _: crate::PromptEditMode,
            ) -> std::borrow::Cow<'_, str> {
                "".into()
            }
            fn render_prompt_multiline_indicator(&self) -> std::borrow::Cow<'_, str> {
                self.0.fetch_add(1, Ordering::Relaxed);
                "::: ".into()
            }
            fn render_prompt_history_search_indicator(
                &self,
                _: crate::PromptHistorySearch,
            ) -> std::borrow::Cow<'_, str> {
                "".into()
            }
        }

        let styled = StyledText {
            buffer: vec![
                (Style::new().fg(Color::Green), "echo ".into()),
                (Style::new(), "hello\nworld".into()),
            ],
        };
        let len = styled.raw_string().len();
        let prompt = CountingPrompt(AtomicUsize::new(0));

        assert_eq!(
            styled.render_after_insertion_point(len, &prompt, true, None),
            ""
        );
        assert_eq!(
            styled.render_after_insertion_point(len + 5, &prompt, false, None),
            ""
        );
        assert_eq!(
            StyledText::new().render_after_insertion_point(0, &prompt, true, None),
            ""
        );
        assert_eq!(prompt.0.load(Ordering::Relaxed), 0);

        let tail = styled.render_after_insertion_point(5, &prompt, false, None);
        assert_eq!(tail, "hello\n::: world");
        assert_eq!(prompt.0.load(Ordering::Relaxed), 1);
    }

    mod continue_hint_lines {
        use pretty_assertions::assert_eq;

        use crate::painting::continue_hint_lines;
        use crate::DefaultPrompt;

        #[test]
        fn each_hint_line_gets_the_indicator() {
            let hint = continue_hint_lines(
                "\n  foo: S,\n}".into(),
                &DefaultPrompt::default(),
                false,
                None,
            );
            assert_eq!(hint, "\n:::   foo: S,\n::: }");
        }

        #[test]
        fn a_single_line_hint_is_left_alone() {
            let hint = "\x1b[2mfoo\x1b[0m";
            assert_eq!(
                continue_hint_lines(hint.into(), &DefaultPrompt::default(), true, None),
                hint
            );
        }

        #[test]
        fn the_indicator_takes_the_hint_style() {
            let hint = continue_hint_lines(
                "\x1b[2;37mab\ncd\x1b[0m".into(),
                &DefaultPrompt::default(),
                true,
                None,
            );
            assert_eq!(hint, "\x1b[2;37mab\n::: cd\x1b[0m");
        }

        /// A prompt whose multiline indicator carries its own SGR, as a nushell
        /// user can configure.
        struct StyledIndicator;

        impl crate::Prompt for StyledIndicator {
            fn render_prompt_left(&self) -> std::borrow::Cow<'_, str> {
                "".into()
            }
            fn render_prompt_right(&self) -> std::borrow::Cow<'_, str> {
                "".into()
            }
            fn render_prompt_indicator(
                &self,
                _: crate::PromptEditMode,
            ) -> std::borrow::Cow<'_, str> {
                "".into()
            }
            fn render_prompt_multiline_indicator(&self) -> std::borrow::Cow<'_, str> {
                "\x1b[31m::: \x1b[0m".into()
            }
            fn render_prompt_history_search_indicator(
                &self,
                _: crate::PromptHistorySearch,
            ) -> std::borrow::Cow<'_, str> {
                "".into()
            }
        }

        #[test]
        fn a_styled_indicator_does_not_end_the_hint_style() {
            let hint =
                continue_hint_lines("\x1b[2mab\ncd\x1b[0m".into(), &StyledIndicator, true, None);
            assert_eq!(hint, "\x1b[2mab\n::: cd\x1b[0m");
        }
    }
}
