use std::ffi::{OsStr, OsString};

/// Read a process environment variable.
///
/// Keeping environment-variable reads in one place gives Reedline a single
/// point for any future synchronization or snapshot policy around process
/// environment access.
pub(crate) fn var_os<K: AsRef<OsStr>>(key: K) -> Option<OsString> {
    std::env::var_os(key)
}

/// Whether the terminal explicitly declares itself as lacking terminal capabilities.
pub(crate) fn term_is_dumb(term: Option<&OsStr>) -> bool {
    term == Some(OsStr::new("dumb"))
}

/// Whether the terminal lays its lines out again when its window is
/// resized (reflow), as far as `var` tells. Reads the environment through
/// `var`, as [`var_os`] does, so tests can hand in one of their own.
///
/// Most terminals reflow: Alacritty, Rio, WezTerm, kitty, Ghostty, iTerm2,
/// Konsole, the VTE ones, Windows Terminal, and tmux, whose panes do
/// whatever the outer terminal does. A few keep every row as it was and
/// cut it at the new width. They say so through the environment: xterm
/// sets `XTERM_VERSION`, the Linux console `TERM=linux`, st `TERM=st` or
/// `st-*`, and GNU screen sets `STY`. Inside tmux an `XTERM_VERSION` is the
/// outer terminal's and does not count.
///
/// Over ssh only `TERM` arrives, and an xterm sends `xterm-256color` as
/// most terminals do. That is taken to reflow.
pub(crate) fn term_reflows(var: impl Fn(&str) -> Option<OsString>) -> bool {
    if var("TMUX").is_some() {
        return true;
    }
    if var("XTERM_VERSION").is_some() || var("STY").is_some() {
        return false;
    }
    let term = var("TERM");
    let term = term.as_deref().and_then(OsStr::to_str).unwrap_or("");
    !(term == "linux" || term == "st" || term.starts_with("st-"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |key| {
            vars.iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| OsString::from(value))
        }
    }

    #[rstest::rstest]
    #[case::any_terminal(&[("TERM", "xterm-256color")], true)]
    #[case::kitty(&[("TERM", "xterm-kitty")], true)]
    #[case::nothing_set(&[], true)]
    #[case::xterm(&[("TERM", "xterm-256color"), ("XTERM_VERSION", "XTerm(390)")], false)]
    #[case::the_linux_console(&[("TERM", "linux")], false)]
    #[case::st(&[("TERM", "st-256color")], false)]
    #[case::gnu_screen(&[("TERM", "screen-256color"), ("STY", "1234.pts-0.host")], false)]
    #[case::tmux_in_xterm(
        &[("TERM", "tmux-256color"), ("TMUX", "/tmp/tmux-1000/default,1,0"), ("XTERM_VERSION", "XTerm(390)")],
        true
    )]
    fn reflow_is_read_from_the_environment(
        #[case] vars: &'static [(&'static str, &'static str)],
        #[case] reflows: bool,
    ) {
        assert_eq!(term_reflows(env(vars)), reflows);
    }

    #[test]
    fn term_dumb_is_dumb() {
        assert!(term_is_dumb(Some(OsStr::new("dumb"))));
    }

    #[test]
    fn regular_term_is_not_dumb() {
        assert!(!term_is_dumb(Some(OsStr::new("xterm-256color"))));
    }

    #[test]
    fn unset_term_is_not_dumb() {
        assert!(!term_is_dumb(None));
    }
}
