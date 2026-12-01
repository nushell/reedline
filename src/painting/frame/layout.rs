//! What one paint draws, as the painter has it, and the layout that turns
//! it into a [`Frame`].

use super::{
    builder::Builder,
    grid::{Frame, Source},
};

/// A run of the buffer in one style, as the editor holds it.
///
/// The text stays apart from the escapes that style it, so the layout can
/// tell a control character of the buffer, which it draws in caret notation,
/// from an escape sequence of the highlighter, which it keeps.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Span {
    /// The escapes that turn the style on, before each line of the run.
    /// Empty for none.
    pub(crate) prefix: String,
    /// The run itself, unescaped: control characters and line breaks as
    /// they are in the buffer.
    pub(crate) text: String,
    /// The escapes that turn the style off again, after each line.
    pub(crate) suffix: String,
    /// Whether a newline in this run shows as a blank cell at the end of
    /// its line, which is how a selection over the newline is seen. That
    /// blank is then the newline's own cell, and never a space of the
    /// buffer: a space is in `text`.
    pub(crate) newline_shows: bool,
}

/// One side of the buffer, before the cursor or after it.
#[derive(Debug, Clone, Copy)]
pub(crate) enum BufferText<'a> {
    /// Finished text: highlighted, control characters already escaped. As
    /// the history search hands its match over. Its graphemes are counted
    /// as they are drawn, so the indices are the editor's only while
    /// nothing in it was escaped.
    Drawn(&'a str),
    /// The editor's own text in styled runs, whose graphemes are the
    /// editor's whatever they are drawn as.
    Spans(&'a [Span]),
}

/// Everything [`layout`] draws, in the strings the painter already holds.
///
/// Each part but the buffer arrives finished: colored and escaped. The
/// layout places them and does not look inside beyond escapes and
/// graphemes.
pub(crate) struct LayoutInput<'a> {
    /// `Prompt::render_prompt_left`. May span rows; the buffer starts
    /// after its last one.
    pub(crate) prompt_left: &'a str,
    /// `Prompt::render_prompt_indicator`, or the history search one.
    pub(crate) indicator: &'a str,
    /// `Prompt::render_prompt_multiline_indicator`, drawn after every
    /// newline of the buffer. Never buffer text, so it takes no index.
    pub(crate) continuation: &'a str,
    /// The buffer before the cursor, without continuation prompts.
    pub(crate) before: BufferText<'a>,
    /// The buffer from the cursor on, without continuation prompts.
    pub(crate) after: BufferText<'a>,
    /// The hint after the buffer. Empty for none.
    pub(crate) hint: &'a str,
    /// Columns of the screen.
    pub(crate) width: u16,
}

/// Lay `input` out into a frame `input.width` columns wide.
pub(crate) fn layout(input: &LayoutInput<'_>) -> Frame {
    let mut builder = Builder::new(input.width.max(1));
    builder.put(input.prompt_left, Source::Prompt);
    builder.put(input.indicator, Source::Indicator);

    let prompt_rows = builder.rows_drawn();

    let mut index: usize = 0;

    put_buffer(&mut builder, input.before, input.continuation, &mut index);
    let cursor = builder.position();

    put_buffer(&mut builder, input.after, input.continuation, &mut index);
    builder.buffer_end();
    builder.put(input.hint, Source::Hint);

    builder.frame(cursor, prompt_rows)
}

/// Put buffer `text`, numbered from `index`, with `continuation` after
/// every newline.
fn put_buffer(builder: &mut Builder, text: BufferText<'_>, continuation: &str, index: &mut usize) {
    match text {
        BufferText::Drawn(text) => {
            for line in text.split_inclusive('\n') {
                builder.put_buffer(line, index);
                if line.ends_with('\n') {
                    builder.put(continuation, Source::Continuation);
                }
            }
        }
        BufferText::Spans(spans) => {
            for span in spans {
                put_span(builder, span, continuation, index);
            }
        }
    }
}

/// Put one styled run, line by line as the streaming painter draws it: the
/// style is turned on and off again around each line, so it never reaches
/// the continuation, and a newline that shows gets its blank inside the
/// style.
///
/// ```text
/// prefix  line  [blank]  suffix  \n  continuation  prefix  line ...
/// ```
///
/// The `\r` of a CRLF is the line break's own and draws nothing; the break
/// is one grapheme of the buffer either way.
fn put_span(builder: &mut Builder, span: &Span, continuation: &str, index: &mut usize) {
    for line in span.text.split_inclusive('\n') {
        let (text, terminated) = match line.strip_suffix('\n') {
            Some(text) => (text.strip_suffix('\r').unwrap_or(text), true),
            None => (line, false),
        };
        if !span.prefix.is_empty() {
            builder.escape(&span.prefix);
        }
        builder.put_raw(text, index);
        if terminated {
            builder.newline_cell(index, span.newline_shows);
        }
        if !span.suffix.is_empty() {
            builder.escape(&span.suffix);
        }
        if terminated {
            builder.newline();
            builder.put(continuation, Source::Continuation);
        }
    }
}
