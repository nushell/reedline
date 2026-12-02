use crate::painting::frame::click::click_offset;
use crate::painting::frame::grid::{Hit, Source};
use pretty_assertions::assert_eq;
use rstest::rstest;

/// `aあ`, a line break, `b`: graphemes 0 to 3 on bytes 0, 1, 4 and 5.
const BUFFER: &str = "aあ\nb";

#[rstest]
#[case::the_first_grapheme(Hit::On(Source::Buffer(0)), Some(0))]
#[case::a_grapheme_after_a_wide_one(Hit::On(Source::Buffer(2)), Some(4))]
#[case::the_cell_of_the_newline(Hit::On(Source::Buffer(2)), Some(4))]
#[case::an_index_past_the_buffer(Hit::On(Source::Buffer(9)), Some(6))]
#[case::the_hint(Hit::On(Source::Hint), Some(6))]
#[case::past_the_hint(Hit::After(Source::Hint), Some(6))]
#[case::past_the_end_of_the_buffer(Hit::After(Source::BufferEnd), Some(6))]
#[case::the_prompt(Hit::On(Source::Prompt), None)]
#[case::past_the_prompt(Hit::After(Source::Prompt), None)]
#[case::the_indicator(Hit::On(Source::Indicator), None)]
#[case::the_continuation(Hit::On(Source::Continuation), None)]
#[case::the_right_prompt(Hit::On(Source::RightPrompt), None)]
#[case::a_menu(Hit::On(Source::Menu), None)]
#[case::past_a_row_of_a_menu(Hit::After(Source::Menu), None)]
fn a_hit_is_a_byte_of_the_buffer_or_nothing(#[case] hit: Hit, #[case] expected: Option<usize>) {
    assert_eq!(click_offset(hit, BUFFER), expected);
}

/// Past the end of a row the cursor goes after the row's last grapheme.
/// When that is the line break the cursor stays before it, at the end of
/// the line and not at the start of the next.
#[rstest]
#[case::a_row_that_wrapped(Hit::After(Source::Buffer(0)), 1)]
#[case::a_line_ended_by_its_newline(Hit::After(Source::Buffer(2)), 4)]
#[case::the_last_grapheme(Hit::After(Source::Buffer(3)), 6)]
#[case::an_index_past_the_buffer(Hit::After(Source::Buffer(9)), 6)]
fn past_the_end_of_a_row_the_cursor_goes_to_the_end_of_it(
    #[case] hit: Hit,
    #[case] expected: usize,
) {
    assert_eq!(click_offset(hit, BUFFER), Some(expected));
}

#[test]
fn a_crlf_is_one_line_break() {
    assert_eq!(
        click_offset(Hit::After(Source::Buffer(1)), "a\r\nb"),
        Some(1)
    );
    assert_eq!(click_offset(Hit::On(Source::Buffer(2)), "a\r\nb"), Some(3));
}
