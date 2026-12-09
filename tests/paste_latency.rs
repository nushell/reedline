//! How long a paste takes to reach the screen, measured through a real
//! pseudo-terminal.
//!
//! A terminal without bracketed paste (Windows, or any terminal with it off)
//! delivers a paste as a burst of key events. The frame painter paints such a
//! burst as it arrives, where the streaming painter waits out a quiet period
//! to paint it once (#907). Only the frame painter is tested here; the
//! streaming painter's wait goes away with it.
//!
//! The test runs its own binary again as the editor, with a pty as its
//! controlling terminal, so `read_line` reads real key events. The test side
//! plays the terminal: it renders the editor's output with `vt100`, answers
//! its cursor queries and types into the pty.
#![cfg(unix)]

use std::{
    fs::File,
    io::{Read, Write},
    num::NonZero,
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

use reedline::{DefaultPrompt, DefaultPromptSegment, Reedline, Signal};
use rustix::{
    fs::{Mode, OFlags},
    pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags},
    termios::{tcsetwinsize, Winsize},
};

/// Set for the child process, which runs [`editor_on_pty`] as the editor.
const EDITOR_ENV: &str = "REEDLINE_TEST_EDITOR_ON_PTY";
const PROMPT: &str = "pty-prompt";
const CURSOR_QUERY: &[u8] = b"\x1b[6n";
const WIDTH: u16 = 120;
const HEIGHT: u16 = 24;

/// The editor side, run in the child. Ignored so a plain `cargo test` skips
/// it; the parent runs it with `--ignored`.
#[test]
#[ignore = "run by paste_reaches_the_screen_without_a_long_wait on a pty"]
fn editor_on_pty() {
    if std::env::var_os(EDITOR_ENV).is_none() {
        return;
    }
    let mut editor = Reedline::create().with_frame_painter(true);
    let prompt = DefaultPrompt::new(
        DefaultPromptSegment::Basic(PROMPT.into()),
        DefaultPromptSegment::Empty,
    );
    while let Ok(Signal::Success(_)) = editor.read_line(&prompt) {}
}

/// The test side of the pty: the master end, the editor's screen and the
/// child running the editor.
struct Terminal {
    master: File,
    output: Receiver<(Instant, Vec<u8>)>,
    screen: vt100::Parser,
    child: Child,
}

impl Terminal {
    fn spawn_editor() -> Self {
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
        tcsetwinsize(
            &slave,
            Winsize {
                ws_row: HEIGHT,
                ws_col: WIDTH,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .unwrap();

        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "editor_on_pty", "--ignored", "--nocapture"])
            .env(EDITOR_ENV, "1")
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        // crossterm reads the window size from `/dev/tty`, which has to be
        // the pty rather than whatever terminal runs the tests.
        //
        // SAFETY: `setsid` and the ioctl are async-signal-safe and touch no
        // state of the parent.
        unsafe {
            command.pre_exec(|| {
                rustix::process::setsid()?;
                rustix::process::ioctl_tiocsctty(rustix::stdio::stdin())?;
                Ok(())
            });
        }
        let child = command.spawn().unwrap();

        let master = File::from(master);
        let mut reader = master.try_clone().unwrap();
        let (sender, output) = mpsc::channel();
        thread::spawn(move || {
            let mut buf = [0; 4096];
            // Ends with EIO once the child is gone.
            while let Ok(read @ 1..) = reader.read(&mut buf) {
                if sender.send((Instant::now(), buf[..read].to_vec())).is_err() {
                    break;
                }
            }
        });

        Self {
            master,
            output,
            screen: vt100::Parser::new(
                NonZero::new(HEIGHT).unwrap(),
                NonZero::new(WIDTH).unwrap(),
                0,
            ),
            child,
        }
    }

    fn type_bytes(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).unwrap();
    }

    /// Renders output and answers cursor queries until the screen shows
    /// `text`, and returns when the output that showed it arrived.
    fn wait_for(&mut self, text: &str) -> Instant {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let (arrived, bytes) = self.output.recv_timeout(left).unwrap_or_else(|_| {
                panic!(
                    "{text:?} never reached the screen:\n{}",
                    self.screen.screen().contents()
                )
            });
            self.render(&bytes);
            if self.screen.screen().contents().contains(text) {
                return arrived;
            }
        }
    }

    /// Lets the editor finish painting, so it is blocked on input when the
    /// next keys arrive.
    fn settle(&mut self) {
        while let Ok((_, bytes)) = self.output.recv_timeout(Duration::from_millis(200)) {
            self.render(&bytes);
        }
    }

    /// Puts the editor's output on the screen and answers its cursor
    /// queries, as a terminal would.
    fn render(&mut self, bytes: &[u8]) {
        self.screen.process(bytes);
        let queries = bytes
            .windows(CURSOR_QUERY.len())
            .filter(|w| *w == CURSOR_QUERY)
            .count();
        for _ in 0..queries {
            let (row, col) = self.screen.screen().cursor_position();
            self.type_bytes(format!("\x1b[{};{}R", row + 1, col + 1).as_bytes());
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Before #907 was fixed every paste waited out a 100ms quiet period before
/// it was painted, and the streaming painter still does. The fastest of a
/// few pastes is compared, so one slow scheduling on a loaded machine does
/// not fail the test; the wait was a lower bound and failed every attempt.
#[test]
fn paste_reaches_the_screen_without_a_long_wait() {
    let mut terminal = Terminal::spawn_editor();
    terminal.wait_for(PROMPT);
    terminal.settle();

    let fastest = (0..3)
        .map(|n| {
            // Well over the ten events that make reedline treat a batch
            // as a paste.
            let paste = format!("pasted-text-number-{n}-https://example.com/");
            let typed = Instant::now();
            terminal.type_bytes(paste.as_bytes());
            let latency = terminal.wait_for(&paste) - typed;
            terminal.type_bytes(b"\r");
            terminal.settle();
            latency
        })
        .min()
        .unwrap();

    assert!(
        fastest < Duration::from_millis(50),
        "the fastest paste took {fastest:?} to reach the screen"
    );
}
