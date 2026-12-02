//! The style tracker and the change from one style to the next, on the
//! sequences alone: no frame is laid out here.

use crate::painting::frame::style::{CellStyle, StyleTracker};
use pretty_assertions::assert_eq;
use rstest::rstest;

/// The style after `sequences`, each a whole escape sequence.
fn after(sequences: &[&str]) -> CellStyle {
    let mut tracker = StyleTracker::default();
    for seq in sequences {
        assert!(tracker.apply(seq), "{seq:?} was not taken for a style");
    }
    tracker.style()
}

/// What a terminal is sent to go from the style after `from` to the one
/// after `to`.
fn change(from: &[&str], to: &[&str]) -> String {
    let mut out = String::new();
    after(from).write_change_to(&after(to), &mut out);
    out
}

#[test]
fn nothing_seen_is_the_default_style() {
    assert_eq!(after(&[]), CellStyle::default());
    assert!(after(&[]).is_plain());
}

#[rstest]
#[case::layers(&["\x1b[1m", "\x1b[31m"], "\x1b[1m\x1b[31m")]
#[case::reset(&["\x1b[1m", "\x1b[0m"], "")]
#[case::bare_reset(&["\x1b[1m", "\x1b[m"], "")]
#[case::reset_then_set(&["\x1b[1m", "\x1b[0;31m"], "\x1b[0;31m")]
#[case::set_after_a_reset(&["\x1b[1m", "\x1b[0m", "\x1b[4m"], "\x1b[4m")]
#[case::one_attribute_taken_back(&["\x1b[1;31m", "\x1b[39m"], "\x1b[1;31m\x1b[39m")]
#[case::colon_parameters(&["\x1b[4:3m", "\x1b[38:2::1:2:3m"], "\x1b[4:3m\x1b[38:2::1:2:3m")]
fn the_sgr_state_is_the_sequences_since_the_last_reset(
    #[case] sequences: &[&str],
    #[case] expected: &str,
) {
    assert_eq!(&*after(sequences).sgr, expected);
}

/// Where a reset stood makes no difference to the cells after it: the
/// style is what is in effect, not how it came about.
#[test]
fn a_reset_and_the_same_style_again_is_the_same_style() {
    assert_eq!(
        after(&["\x1b[32m", "\x1b[0m", "\x1b[32m"]),
        after(&["\x1b[32m"])
    );
}

#[rstest]
#[case::bel("\x1b]8;;http://x\x07", "\x1b]8;;\x07")]
#[case::st("\x1b]8;;http://x\x1b\\", "\x1b]8;;\x1b\\")]
#[case::with_an_id("\x1b]8;id=1;http://x\x1b\\", "\x1b]8;id=1;\x1b\\")]
fn a_hyperlink_is_part_of_the_style_until_it_is_ended(#[case] open: &str, #[case] close: &str) {
    assert_eq!(&*after(&[open]).link, open);
    assert!(!after(&[open]).is_plain());
    assert_eq!(after(&[open, close]), CellStyle::default());
}

/// A reset ends the attributes and not the hyperlink, which is no SGR.
#[test]
fn a_hyperlink_and_the_attributes_do_not_end_each_other() {
    let link = "\x1b]8;;http://x\x07";
    let style = after(&[link, "\x1b[31m", "\x1b[0m"]);
    assert_eq!((&*style.sgr, &*style.link), ("", link));

    let style = after(&[link, "\x1b[31m", "\x1b]8;;\x07"]);
    assert_eq!((&*style.sgr, &*style.link), ("\x1b[31m", ""));
}

/// Only SGR and OSC 8 are styles. Everything else is left to the caller,
/// a sequence that only ends like an SGR one included, and changes
/// nothing.
#[rstest]
#[case::erase_in_line("\x1b[2K")]
#[case::cursor_shape("\x1b[0 q")]
#[case::a_private_sequence_ending_in_m("\x1b[>4;2m")]
#[case::a_semantic_marker("\x1b]133;A;k=i\x1b\\")]
#[case::another_osc("\x1b]1337;x\x07")]
#[case::a_csi_cut_short("\x1b[1")]
#[case::a_lone_escape("\x1b")]
fn a_sequence_that_is_no_style_is_not_taken(#[case] seq: &str) {
    let mut tracker = StyleTracker::default();
    assert!(tracker.apply("\x1b[31m"));
    let before = tracker.style();

    assert!(!tracker.apply(seq));
    assert_eq!(tracker.style(), before);
}

#[rstest]
#[case::plain_to_plain(&[], &[], "")]
#[case::the_same_style(&["\x1b[31m"], &["\x1b[31m"], "")]
#[case::plain_to_a_style(&[], &["\x1b[31m"], "\x1b[31m")]
#[case::a_style_to_plain(&["\x1b[31m"], &[], "\x1b[0m")]
#[case::one_style_to_another(
    &["\x1b[31m"],
    &["\x1b[1m", "\x1b[34m"],
    "\x1b[0m\x1b[1m\x1b[34m"
)]
#[case::a_style_to_one_that_takes_from_it(
    &["\x1b[1m", "\x1b[31m"],
    &["\x1b[1m"],
    "\x1b[0m\x1b[1m"
)]
fn a_change_of_attributes_resets_only_when_some_were_on(
    #[case] from: &[&str],
    #[case] to: &[&str],
    #[case] sent: &str,
) {
    assert_eq!(change(from, to), sent);
}

/// A style that only adds to the one drawn is reached by what it adds. A
/// prompt that switches color per path segment and never resets, as
/// nushell's does, would otherwise resend every earlier segment's color at
/// each switch.
#[rstest]
#[case::one_more_sequence(&["\x1b[1m"], &["\x1b[1m", "\x1b[31m"], "\x1b[31m")]
#[case::the_fourth_color_of_a_path(
    &["\x1b[39m", "\x1b[1;32m", "\x1b[1;92m"],
    &["\x1b[39m", "\x1b[1;32m", "\x1b[1;92m", "\x1b[1;32m"],
    "\x1b[1;32m"
)]
#[case::several_at_once(&["\x1b[1m"], &["\x1b[1m", "\x1b[3m", "\x1b[31m"], "\x1b[3m\x1b[31m")]
fn a_style_that_adds_to_the_one_drawn_sends_only_what_it_adds(
    #[case] from: &[&str],
    #[case] to: &[&str],
    #[case] sent: &str,
) {
    assert_eq!(change(from, to), sent);
}

#[rstest]
#[case::a_link_starts(&[], &["\x1b]8;;http://x\x07"], "\x1b]8;;http://x\x07")]
#[case::a_link_ends(&["\x1b]8;;http://x\x07"], &[], "\x1b]8;;\x1b\\")]
#[case::another_link(
    &["\x1b]8;;http://x\x07"],
    &["\x1b]8;;http://y\x07"],
    "\x1b]8;;http://y\x07"
)]
#[case::a_link_goes_on_under_new_attributes(
    &["\x1b]8;;http://x\x07"],
    &["\x1b]8;;http://x\x07", "\x1b[31m"],
    "\x1b[31m"
)]
#[case::a_link_and_its_attributes_end(
    &["\x1b]8;;http://x\x07", "\x1b[31m"],
    &[],
    "\x1b]8;;\x1b\\\x1b[0m"
)]
fn a_change_of_hyperlink_ends_the_old_one_or_starts_the_new(
    #[case] from: &[&str],
    #[case] to: &[&str],
    #[case] sent: &str,
) {
    assert_eq!(change(from, to), sent);
}
