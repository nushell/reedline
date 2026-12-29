use crate::utils::environment::{term_is_dumb, var_os};
use crossterm::{event, execute};
use std::ffi::OsStr;
use std::io::{IsTerminal, Write};

/// Helper managing proper setup and teardown of the kitty keyboard enhancement protocol
///
/// Note that, currently, only the following support this protocol:
/// * [kitty terminal](https://sw.kovidgoyal.net/kitty/)
/// * [foot terminal](https://codeberg.org/dnkl/foot/issues/319)
/// * [WezTerm terminal](https://wezfurlong.org/wezterm/config/lua/config/enable_kitty_keyboard.html)
/// * [notcurses library](https://github.com/dankamongmen/notcurses/issues/2131)
/// * [neovim text editor](https://github.com/neovim/neovim/pull/18181)
/// * [kakoune text editor](https://github.com/mawww/kakoune/issues/4103)
/// * [dte text editor](https://gitlab.com/craigbarnes/dte/-/issues/138)
///
/// Refer to <https://sw.kovidgoyal.net/kitty/keyboard-protocol/> if you're curious.
#[derive(Default)]
pub(crate) struct KittyProtocolGuard {
    enabled: bool,
    active: bool,
    /// Caches whether the terminal supports the kitty protocol; `None` means we haven't checked yet
    /// and `Some(bool)` stores a cached answer.
    support_kitty_protocol: Option<bool>,
}

impl KittyProtocolGuard {
    pub(crate) fn set(&mut self, enable: bool) {
        // If we are enabling and haven't yet checked for support, do so now. We cache
        // the result to avoid repeated checks.
        if enable && self.support_kitty_protocol.is_none() {
            self.support_kitty_protocol = Some(super::kitty_protocol_available());
        }

        self.enabled = enable && self.support_kitty_protocol.unwrap_or(false);
    }
    pub(crate) fn enter(&mut self) {
        if self.active {
            return;
        }
        reset_leftover_flags();
        if self.enabled {
            let _ = execute!(
                std::io::stdout(),
                event::PushKeyboardEnhancementFlags(
                    event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                )
            );

            self.active = true;
        }
    }
    pub(crate) fn exit(&mut self) {
        if self.active {
            let _ = execute!(std::io::stdout(), event::PopKeyboardEnhancementFlags);
            self.active = false;
        }
    }
}

/// Sets the flags of the terminal's current keyboard enhancement entry to 0
/// (`CSI = 0 ; 1 u`), without popping it
const RESET_FLAGS: &[u8] = b"\x1b[=0;1u";

/// Clears kitty keyboard flags a program pushed and never popped
///
/// The flags belong to the terminal, so they outlive the program that pushed
/// them. On Windows crossterm's reader can't decode the `CSI u` keys they
/// cause, so Enter, Backspace and Ctrl+C stop working at the prompt. On every
/// platform the next program run from the prompt gets Ctrl+C as `CSI 99;5 u`
/// instead of `^C`.
///
/// Only the current entry is reset and nothing is popped, so entries below it
/// are kept. If the host pushed its own flags right before starting the
/// editor, that entry is the current one and is reset too. Terminals without
/// the protocol ignore the sequence. It is not written to a pipe or a file, or
/// when `TERM=dumb`.
fn reset_leftover_flags() {
    let mut stdout = std::io::stdout();
    if !can_reset_flags(stdout.is_terminal(), var_os("TERM").as_deref()) {
        return;
    }
    // Without virtual terminal processing the legacy Windows console would
    // print the sequence as text.
    #[cfg(windows)]
    if !crossterm::ansi_support::supports_ansi() {
        return;
    }
    let _ = write_reset_flags(&mut stdout);
}

fn can_reset_flags(stdout_is_terminal: bool, term: Option<&OsStr>) -> bool {
    stdout_is_terminal && !term_is_dumb(term)
}

fn write_reset_flags(out: &mut impl Write) -> std::io::Result<()> {
    out.write_all(RESET_FLAGS)?;
    out.flush()
}

impl Drop for KittyProtocolGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = execute!(std::io::stdout(), event::PopKeyboardEnhancementFlags);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{can_reset_flags, write_reset_flags};
    use std::ffi::OsStr;

    #[test]
    fn reset_sets_the_current_flags_to_zero_without_popping() {
        let mut out = Vec::new();
        write_reset_flags(&mut out).unwrap();
        // `=` sets the current entry, flags 0, mode 1 replaces all of them.
        // A pop (`CSI < u`) would take an entry the host shell may own.
        assert_eq!(out, b"\x1b[=0;1u");
    }

    #[rstest::rstest]
    #[case::terminal(true, Some("xterm-256color"), true)]
    #[case::terminal_without_term(true, None, true)]
    #[case::dumb_terminal(true, Some("dumb"), false)]
    #[case::pipe_or_file(false, Some("xterm-256color"), false)]
    fn reset_only_goes_to_a_capable_terminal(
        #[case] stdout_is_terminal: bool,
        #[case] term: Option<&str>,
        #[case] expected: bool,
    ) {
        assert_eq!(
            can_reset_flags(stdout_is_terminal, term.map(OsStr::new)),
            expected
        );
    }
}
