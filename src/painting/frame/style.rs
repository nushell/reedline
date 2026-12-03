//! The style a cell is drawn in, and how the layout finds it.
//!
//! Text reaches the layout finished: a prompt, a hint or a status line
//! brings its colors as escape sequences among its graphemes. Kept there,
//! a style is a property of the byte stream: it holds for whatever is
//! written next, wherever on the screen that is. So the layout takes those
//! sequences out of the text and notes on each cell what they leave in
//! effect, its [`CellStyle`], and the writer sends what a cell needs
//! before it draws the cell.
//!
//! That takes no SGR parser. A style is the sequences since the last
//! reset, kept as they were written and never looked into. Two spellings
//! of the same look are two styles, which costs a few bytes on the wire
//! and nothing on screen.

use std::sync::Arc;

/// The sequence that ends a hyperlink.
const LINK_END: &str = "\x1b]8;;\x1b\\";

/// The sequence that ends every SGR attribute.
const SGR_RESET: &str = "\x1b[0m";

/// What the terminal has to be told before it draws a cell, beyond the
/// cell: the default for a cell drawn plain.
///
/// Compared by what it holds. The strings are shared, since every cell
/// between two changes of style holds the same ones.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct CellStyle {
    /// The SGR sequences in effect, which are those since the last reset,
    /// one after the other as they were written. Empty for none.
    pub(super) sgr: Arc<str>,
    /// The OSC 8 sequence that opened the hyperlink in effect. Empty for
    /// none.
    pub(super) link: Arc<str>,
}

impl CellStyle {
    /// Whether this is the default: no attribute and no hyperlink.
    #[cfg(test)]
    pub(super) fn is_plain(&self) -> bool {
        self.sgr.is_empty() && self.link.is_empty()
    }

    /// Append to `out` what takes a terminal that draws in this style to
    /// drawing in `to`. Nothing when the two are the same.
    ///
    /// The attributes of a style cannot be taken back one by one without
    /// knowing what they are, so leaving a style that has any means a
    /// reset, and then all of the new one's sequences.
    ///
    /// Unless the new style only adds to this one. Sequences are appended
    /// until a reset, so the style of the next cell often starts with all
    /// of this one's, and the terminal is one step short of it: what was
    /// added is all it needs. Without this a prompt that changes color per
    /// path segment and never resets sends every earlier color again at
    /// each change.
    ///
    /// ```text
    /// plain -> red          ESC[31m
    /// red   -> red          nothing
    /// red   -> plain        ESC[0m
    /// red   -> bold blue    ESC[0m ESC[1m ESC[34m
    /// bold  -> bold, red    ESC[31m
    /// ```
    pub(super) fn write_change_to(&self, to: &CellStyle, out: &mut String) {
        if self.link != to.link {
            out.push_str(if to.link.is_empty() {
                LINK_END
            } else {
                &to.link
            });
        }
        if self.sgr != to.sgr {
            // A sequence ends in its only `m`, so a style that starts with
            // this one's text starts with its sequences, whole.
            match to.sgr.strip_prefix(&*self.sgr) {
                Some(added) => out.push_str(added),
                None => {
                    out.push_str(SGR_RESET);
                    out.push_str(&to.sgr);
                }
            }
        }
    }
}

/// What the escape sequences seen so far leave in effect: the style of the
/// next cell.
#[derive(Debug, Default)]
pub(super) struct StyleTracker {
    style: CellStyle,
}

impl StyleTracker {
    /// The style in effect.
    pub(super) fn style(&self) -> CellStyle {
        self.style.clone()
    }

    /// Take the escape sequence `seq` into the style. `false` when it is
    /// no style at all, and then nothing changed.
    ///
    /// An SGR sequence that resets clears the attributes, and one that
    /// resets and then sets, as `ESC[0;31m` does, is all there is after
    /// it. Any other SGR sequence is added to those in effect. An OSC 8
    /// sequence sets the hyperlink, or with no address ends it.
    pub(super) fn apply(&mut self, seq: &str) -> bool {
        if let Some(parameters) = sgr_parameters(seq) {
            let sgr = match parameters {
                "" | "0" => String::new(),
                _ if parameters.starts_with("0;") => seq.to_owned(),
                _ => format!("{}{seq}", self.style.sgr),
            };
            self.style.sgr = Arc::from(sgr);
            true
        } else if let Some(link) = link_parameters(seq) {
            self.style.link = match closes_link(link) {
                true => Arc::default(),
                false => Arc::from(seq),
            };
            true
        } else {
            false
        }
    }
}

/// The parameters of `seq` when it is an SGR sequence, `ESC [ ... m`:
/// what is between the two, digits with `;` or `:` between them. `None`
/// for every other sequence, as a CSI with a private marker that also ends
/// in `m` (`ESC [ > 4 ; 2 m`).
fn sgr_parameters(seq: &str) -> Option<&str> {
    seq.strip_prefix("\x1b[")?
        .strip_suffix('m')
        .filter(|parameters| {
            parameters
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b';' | b':'))
        })
}

/// What follows `ESC ] 8 ;` when `seq` is an OSC 8 sequence, its
/// terminator left off: `params ; URI`.
fn link_parameters(seq: &str) -> Option<&str> {
    let body = seq.strip_prefix("\x1b]8;")?;
    Some(
        body.strip_suffix("\x1b\\")
            .or_else(|| body.strip_suffix('\x07'))
            .unwrap_or(body),
    )
}

/// Whether the OSC 8 sequence with these parameters ends the hyperlink:
/// it names no address.
fn closes_link(parameters: &str) -> bool {
    parameters
        .split_once(';')
        .is_none_or(|(_, uri)| uri.is_empty())
}
