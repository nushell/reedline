//! Markers that pick from a list or from the history, as in `!3`, `!-2`, `!!`, `!$` and
//! `!git`.
//!
//! The editor reads bash-style history designators with these, and the list menu picks a row
//! with them; neither owns the parser.

/// Where an entry is, by the number a listing shows for it or counted back from the last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// The entry a listing numbers so (`!3`): a list's row, counted from `0`, or a
    /// history's item ID.
    Numbered(usize),
    /// The entry this many from the last, which is `1` (`!-2`).
    FromLast(usize),
}

/// What a marker picks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick<'buffer> {
    /// The first entry: a marker that ends the text (`!`).
    First,
    /// The entry at a place (`!3`, `!-2`). A number past any there is picks nothing.
    At(Place),
    /// The last entry (`!!`).
    Last,
    /// The last word of the last entry (`!$`).
    LastWord,
    /// The latest entry that begins with this text (`!git`).
    Prefixed(&'buffer str),
}

/// A text, and the marker in it that picks something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection<'buffer> {
    /// The text before the marker, which is all of it where there is no marker.
    pub remainder: &'buffer str,
    /// The marker as it is written, and what it picks.
    pub marked: Option<(&'buffer str, Pick<'buffer>)>,
}

impl Pick<'_> {
    /// Where the pick is in a list: the first row for a bare marker, and none for one that says
    /// no place (`!!`, `!$`, `!git`).
    pub fn place(self) -> Option<Place> {
        match self {
            Pick::First => Some(Place::Numbered(0)),
            Pick::At(place) => Some(place),
            Pick::Last | Pick::LastWord | Pick::Prefixed(_) => None,
        }
    }
}

/// Finds the first `marker` in `buffer` that picks something: one followed by a place (`3`,
/// `-2`), by nothing, or with the `bashisms` feature by another marker, a `$` or a word.
///
/// ```
/// use reedline::menu_functions::{parse_selection_char, Pick, Place, Selection};
///
/// assert_eq!(
///     parse_selection_char("this is an example!10", '!'),
///     Selection {
///         remainder: "this is an example",
///         marked: Some(("!10", Pick::At(Place::Numbered(10)))),
///     }
/// );
/// ```
pub fn parse_selection_char(buffer: &str, marker: char) -> Selection<'_> {
    first_marked(buffer, marker, |_, _| true)
}

/// Finds the first `marker` in `buffer` that picks a row of a list: one followed by a place
/// (`3`, `-2`) or by nothing. Any other is text to search for, whatever it picks from a history,
/// and so is a doubled one.
///
/// ```
/// use reedline::menu_functions::{parse_row_selection, Pick, Place, Selection};
///
/// assert_eq!(
///     parse_row_selection("echo hi!there !2", '!'),
///     Selection {
///         remainder: "echo hi!there ",
///         marked: Some(("!2", Pick::At(Place::Numbered(2)))),
///     }
/// );
/// ```
pub fn parse_row_selection(buffer: &str, marker: char) -> Selection<'_> {
    first_marked(buffer, marker, |before, pick| {
        pick.place().is_some() && !before.ends_with(marker)
    })
}

/// Finds the first `marker` in `buffer` that is `wanted`, by the text before it and its pick.
fn first_marked(buffer: &str, marker: char, wanted: impl Fn(&str, Pick) -> bool) -> Selection<'_> {
    buffer
        .match_indices(marker)
        .find_map(|(at, _)| {
            let after = at + marker.len_utf8();
            let (len, pick) = pick_after(&buffer[after..], marker)
                .filter(|(_, pick)| wanted(&buffer[..at], *pick))?;
            Some(Selection {
                remainder: &buffer[..at],
                marked: Some((&buffer[at..after + len], pick)),
            })
        })
        .unwrap_or(Selection {
            remainder: buffer,
            marked: None,
        })
}

/// What a `marker` followed by `after` picks, and how many bytes of `after` say so: none for a
/// marker that ends the text. `None` where the marker picks nothing.
#[cfg_attr(not(feature = "bashisms"), allow(unused_variables))]
pub(crate) fn pick_after(after: &str, marker: char) -> Option<(usize, Pick<'_>)> {
    match after.chars().next() {
        None => Some((0, Pick::First)),
        #[cfg(feature = "bashisms")]
        Some(next) if next == marker => Some((next.len_utf8(), Pick::Last)),
        #[cfg(feature = "bashisms")]
        Some('$') => Some((1, Pick::LastWord)),
        #[cfg(feature = "bashisms")]
        Some(next) if next.is_ascii_alphabetic() => Some((after.len(), Pick::Prefixed(after))),
        Some(next) if next.is_ascii_digit() || next == '-' => {
            let backward = usize::from(next == '-');
            let digits = &after[backward..];
            let digits = &digits[..digits.bytes().take_while(u8::is_ascii_digit).count()];
            // A place past any there is picks nothing, however it is written.
            let place = digits.bytes().fold(0usize, |place, digit| {
                place
                    .saturating_mul(10)
                    .saturating_add(usize::from(digit - b'0'))
            });
            let place = match backward {
                1 => Place::FromLast(place),
                _ => Place::Numbered(place),
            };
            Some((backward + digits.len(), Pick::At(place)))
        }
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    const fn numbered(number: usize) -> Pick<'static> {
        Pick::At(Place::Numbered(number))
    }

    #[rstest]
    #[case::a_row("search:6", ':', "search", Some((":6", numbered(6))))]
    #[case::another_marker("search?9", '?', "search", Some(("?9", numbered(9))))]
    #[case::after_a_pipe("ls | where:16", ':', "ls | where", Some((":16", numbered(16))))]
    #[case::alone(":10", ':', "", Some((":10", numbered(10))))]
    #[case::after_one_that_picks_nothing("let a: another :10", ':', "let a: another ", Some((":10", numbered(10))))]
    #[case::at_the_end("let a: another:", ':', "let a: another", Some((":", Pick::First)))]
    #[case::from_the_last("!-2", '!', "", Some(("!-2", Pick::At(Place::FromLast(2)))))]
    #[case::past_any_place("!99999999999999999999999999", '!', "", Some(("!99999999999999999999999999", numbered(usize::MAX))))]
    #[case::past_any_place_before_more_text("!18446744073709551617 x", '!', "", Some(("!18446744073709551617", numbered(usize::MAX))))]
    #[case::past_any_place_from_the_last("!-99999999999999999999", '!', "", Some(("!-99999999999999999999", Pick::At(Place::FromLast(usize::MAX)))))]
    #[case::nothing("", ':', "", None)]
    #[case::no_marker("search", ':', "search", None)]
    #[cfg_attr(feature = "bashisms", case::the_last("search!!", '!', "search", Some(("!!", Pick::Last))))]
    #[cfg_attr(feature = "bashisms", case::the_last_word("!$", '!', "", Some(("!$", Pick::LastWord))))]
    #[cfg_attr(feature = "bashisms", case::by_its_start("ls !git st", '!', "ls ", Some(("!git st", Pick::Prefixed("git st")))))]
    #[cfg_attr(feature = "bashisms", case::a_marker_of_several_bytes("searchは6", 'は', "search", Some(("は6", numbered(6)))))]
    #[cfg_attr(feature = "bashisms", case::a_double_marker_of_several_bytes("Testはは", 'は', "Test", Some(("はは", Pick::Last))))]
    #[cfg_attr(feature = "bashisms", case::the_last_word_after_a_marker_of_several_bytes("Testは$", 'は', "Test", Some(("は$", Pick::LastWord))))]
    #[cfg_attr(feature = "bashisms", case::after_text_of_several_bytes("Testは!!", '!', "Testは", Some(("!!", Pick::Last))))]
    #[rustfmt::skip]
    fn a_marker_picks(
        #[case] buffer: &str,
        #[case] marker: char,
        #[case] remainder: &str,
        #[case] marked: Option<(&str, Pick)>,
    ) {
        assert_eq!(parse_selection_char(buffer, marker), Selection { remainder, marked });
    }
}
