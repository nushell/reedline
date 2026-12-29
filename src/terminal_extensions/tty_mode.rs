//! Restore the terminal mode after an external program borrowed the terminal
//!
//! An editor is supposed to hand the terminal back as it found it, but not all
//! of them do: on Windows, crossterm and libuv set fixed console flags on exit
//! instead of restoring the previous mode, and on any platform an editor that
//! crashes leaves its own mode behind. Going through crossterm's
//! `enable_raw_mode` does not help, since on Unix it keeps its own record of
//! whether raw mode is on and skips the switch.

/// Saves the terminal mode on creation and writes it back on drop
#[cfg(unix)]
pub(crate) struct TtyModeGuard {
    tty: std::os::fd::OwnedFd,
    termios: rustix::termios::Termios,
}

/// The terminal crossterm switches into raw mode: stdin if it is a terminal,
/// else `/dev/tty`
#[cfg(unix)]
pub(super) fn tty() -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::AsFd;
    let stdin = std::io::stdin();
    if rustix::termios::isatty(&stdin) {
        stdin.as_fd().try_clone_to_owned().ok()
    } else {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .ok()
            .map(Into::into)
    }
}

#[cfg(unix)]
impl TtyModeGuard {
    pub(crate) fn save() -> Option<Self> {
        let tty = tty()?;
        let termios = rustix::termios::tcgetattr(&tty).ok()?;
        Some(Self { tty, termios })
    }
}

#[cfg(unix)]
impl TtyModeGuard {
    /// The terminal whose mode this guard puts back.
    pub(super) fn tty(&self) -> std::os::fd::BorrowedFd<'_> {
        use std::os::fd::AsFd;
        self.tty.as_fd()
    }
}

#[cfg(unix)]
impl Drop for TtyModeGuard {
    fn drop(&mut self) {
        use rustix::termios::{tcsetattr, OptionalActions};
        let _ = tcsetattr(&self.tty, OptionalActions::Now, &self.termios);
    }
}

/// Saves the console input mode on creation and writes it back on drop
#[cfg(windows)]
pub(crate) struct TtyModeGuard {
    console: crossterm_winapi::ConsoleMode,
    mode: u32,
}

/// The console input crossterm switches into raw mode
#[cfg(windows)]
pub(super) fn console() -> Option<crossterm_winapi::ConsoleMode> {
    let handle = crossterm_winapi::Handle::current_in_handle().ok()?;
    Some(crossterm_winapi::ConsoleMode::from(handle))
}

#[cfg(windows)]
impl TtyModeGuard {
    pub(crate) fn save() -> Option<Self> {
        let console = console()?;
        let mode = console.mode().ok()?;
        Some(Self { console, mode })
    }
}

#[cfg(windows)]
impl Drop for TtyModeGuard {
    fn drop(&mut self) {
        let _ = self.console.set_mode(self.mode);
    }
}
