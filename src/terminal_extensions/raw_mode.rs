//! Raw mode that leaves output processing on
//!
//! crossterm's raw mode on Unix is `cfmakeraw`, which also clears `OPOST`, the
//! terminal setting that turns `\n` into `\r\n`. Anything another thread or
//! process prints while the editor waits for input, such as output from a
//! background job of the host shell, then starts each line where the last one
//! ended. readline and zle keep output processing on in raw mode, and so does
//! this. Reedline's own output gets its `\r\n` from the painter's writer
//! either way, which looks the same with it on.
//!
//! Leaving raw mode needs nothing extra: crossterm writes back the whole
//! terminal mode it saved on entry.
//!
//! On Windows the console input mode belongs to the console, not to a
//! process, so a program that exits with `ENABLE_VIRTUAL_TERMINAL_INPUT`
//! still set leaves it set for the editor and for every later process in
//! that console. crossterm's raw mode leaves the flag alone, yet its event
//! reader expects key events, not VT sequences, so entering raw mode clears
//! it. A program can also set it while the editor already waits, so
//! `input` clears it again after each event and each poll without one.

use std::io;

/// The console input flag that sends keys as VT sequences
#[cfg(windows)]
const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;

/// Enables raw mode with `OPOST` and `ONLCR` on, so a bare `\n` still starts
/// a new line, and on Windows with virtual terminal input off
pub(crate) fn enable() -> io::Result<()> {
    crossterm::terminal::enable_raw_mode()?;
    #[cfg(unix)]
    if let Some(tty) = super::tty_mode::tty() {
        // Without it the editor still works; only stray output staircases.
        let _ = keep_output_processing(&tty);
    }
    #[cfg(windows)]
    clear_virtual_terminal_input();
    Ok(())
}

/// Turns virtual terminal input off if a program in the console turned it on
#[cfg(windows)]
pub(super) fn clear_virtual_terminal_input() {
    if let Some(console) = super::tty_mode::console() {
        // Failing here leaves the console as it was: no worse than before.
        let _ = disable_virtual_terminal_input(&console);
    }
}

/// Clears `ENABLE_VIRTUAL_TERMINAL_INPUT` on `console`, so keys arrive as
/// key events crossterm can decode
#[cfg(windows)]
fn disable_virtual_terminal_input(console: &crossterm_winapi::ConsoleMode) -> io::Result<()> {
    let mode = console.mode()?;
    if mode & ENABLE_VIRTUAL_TERMINAL_INPUT != 0 {
        console.set_mode(mode & !ENABLE_VIRTUAL_TERMINAL_INPUT)?;
    }
    Ok(())
}

/// Turns output processing back on for `tty`, with `\n` written as `\r\n`
#[cfg(unix)]
fn keep_output_processing(tty: impl std::os::fd::AsFd) -> io::Result<()> {
    use rustix::termios::{tcgetattr, tcsetattr, OptionalActions, OutputModes};

    let mut termios = tcgetattr(&tty)?;
    termios.output_modes |= OutputModes::OPOST | OutputModes::ONLCR;
    // A `\r` from the painter must stay a carriage return.
    termios.output_modes -= OutputModes::OCRNL;
    tcsetattr(&tty, OptionalActions::Now, &termios)?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::keep_output_processing;
    use rustix::{
        fs::{Mode, OFlags},
        pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags},
        termios::{tcgetattr, tcsetattr, OptionalActions},
    };
    use std::{
        fs::File,
        io::{Read, Write},
    };

    /// What a newline written to a raw pseudo-terminal comes out as, with or
    /// without output processing turned back on
    fn newline_through_raw_pty(keep_processing: bool) -> Vec<u8> {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let name = ptsname(&master, Vec::new()).unwrap();
        let slave = rustix::fs::open(
            name.as_c_str(),
            OFlags::RDWR | OFlags::NOCTTY,
            Mode::empty(),
        )
        .unwrap();

        // What crossterm's enable_raw_mode does on Unix
        let mut termios = tcgetattr(&slave).unwrap();
        termios.make_raw();
        tcsetattr(&slave, OptionalActions::Now, &termios).unwrap();

        if keep_processing {
            keep_output_processing(&slave).unwrap();
        }

        // Keep the slave open until the master is read: once its last
        // descriptor closes, Linux may answer the read with EIO.
        let mut slave = File::from(slave);
        slave.write_all(b"a\nb").unwrap();
        let mut out = [0; 16];
        let read = File::from(master).read(&mut out).unwrap();
        out[..read].to_vec()
    }

    #[test]
    fn raw_mode_alone_writes_a_bare_line_feed() {
        assert_eq!(newline_through_raw_pty(false), b"a\nb");
    }

    #[test]
    fn kept_output_processing_writes_a_newline_as_crlf() {
        assert_eq!(newline_through_raw_pty(true), b"a\r\nb");
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::{clear_virtual_terminal_input, enable, ENABLE_VIRTUAL_TERMINAL_INPUT};
    use crate::terminal_extensions::tty_mode::{console, TtyModeGuard};

    // One test only: the console mode belongs to the whole process, so a
    // second test running beside it would see this one's changes.
    #[test]
    fn raw_mode_clears_virtual_terminal_input_and_leaves_it_off() {
        let (Some(console), Some(_restore)) = (console(), TtyModeGuard::save()) else {
            eprintln!("skipped: no console attached");
            return;
        };
        let mode = console.mode().unwrap();
        // What gopass leaves behind in nushell/nushell#19775
        if console
            .set_mode(mode | ENABLE_VIRTUAL_TERMINAL_INPUT)
            .is_err()
        {
            eprintln!("skipped: this console has no virtual terminal input");
            return;
        }

        enable().unwrap();
        let in_raw_mode = console.mode().unwrap();
        // A background program turns it on while the editor waits
        console
            .set_mode(in_raw_mode | ENABLE_VIRTUAL_TERMINAL_INPUT)
            .unwrap();
        clear_virtual_terminal_input();
        let after_clearing = console.mode().unwrap();
        crossterm::terminal::disable_raw_mode().unwrap();
        let after_raw_mode = console.mode().unwrap();

        assert_eq!(in_raw_mode & ENABLE_VIRTUAL_TERMINAL_INPUT, 0);
        // Only that flag changes, raw mode stays on.
        assert_eq!(after_clearing, in_raw_mode);
        // Later processes in the console get it back healthy too.
        assert_eq!(after_raw_mode & ENABLE_VIRTUAL_TERMINAL_INPUT, 0);
    }
}
