mod cwd_aware;
mod default;
pub use cwd_aware::CwdAwareHinter;
pub use default::DefaultHinter;

use unicode_segmentation::UnicodeSegmentation;

pub(crate) fn is_whitespace_str(s: &str) -> bool {
    s.chars().all(char::is_whitespace)
}

pub(crate) fn get_first_token(string: &str) -> String {
    let mut result = String::new();
    let mut pending = String::new();
    let mut reached_content = false;
    for word in string.split_word_bounds() {
        if is_whitespace_str(word) {
            if reached_content {
                break;
            }
            result.push_str(word);
        } else if word.chars().any(char::is_alphanumeric) {
            // Word boundaries separate leading punctuation (the dashes of
            // "-la" or "--amend") from the word it introduces, so keep both.
            result.push_str(&pending);
            result.push_str(word);
            return result;
        } else if reached_content {
            pending.push_str(word);
        } else {
            reached_content = true;
            // A token made only of punctuation keeps its first segment.
            result.push_str(word);
        }
    }
    result
}

use crate::History;
/// A trait that's responsible for returning the hint for the current line and position
/// Hints are often shown in-line as part of the buffer, showing the user text they can accept or ignore
pub trait Hinter: Send {
    /// Handle the hinting duty by using the line, position, and current history
    ///
    /// Returns the formatted output to show the user
    fn handle(
        &mut self,
        line: &str,
        pos: usize,
        history: &dyn History,
        use_ansi_coloring: bool,
        cwd: &str,
    ) -> String;

    /// Return the current hint unformatted to perform the completion of the full hint
    fn complete_hint(&self) -> String;

    /// Return the first semantic token of the hint
    /// for incremental completion
    fn next_hint_token(&self) -> String;

    /// Whether the hint continues the text before the cursor, so that it can
    /// stand in for the auto-pair closers right after the cursor.
    ///
    /// When this returns `true` and only closers of the configured
    /// [`AutoPairs`](crate::AutoPairs) follow the cursor, as in `f(gs|)`,
    /// [`handle`](Self::handle) receives just the text before the cursor, with
    /// `pos` at its end. The hint is shown and inserted at the cursor in place
    /// of the closers, provided the [`Highlighter`](crate::Highlighter) can
    /// tell how the hint closes them. See
    /// [`Highlighter::hint_closer_offsets`](crate::Highlighter::hint_closer_offsets).
    ///
    /// The default returns `false`: `handle` always receives the whole buffer
    /// and the cursor, the hint is drawn after the end of the buffer, and it
    /// can only be accepted with the cursor there.
    fn continues_text_before_cursor(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::get_first_token;
    use rstest::rstest;

    #[rstest]
    #[case::short_flag(" -la", " -la")]
    #[case::long_flag("--amend", "--amend")]
    #[case::plain_word("commit", "commit")]
    #[case::leading_whitespace(" commit", " commit")]
    #[case::word_then_punctuation("tat).branch", "tat")]
    #[case::punctuation_only(") | lines", ")")]
    fn first_token_of_the_hint(#[case] hint: &str, #[case] token: &str) {
        assert_eq!(get_first_token(hint), token);
    }
}
