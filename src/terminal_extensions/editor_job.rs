//! Lend the terminal to the buffer editor and take it back
//!
//! An editor suspended with Ctrl+Z stops its whole process group: vim with
//! `SIGTSTP`, neovim with `SIGSTOP`, which nothing can ignore. In the host's
//! group that stops the host too, and a shell such as nushell that ignores
//! `SIGTSTP` is left waiting on an editor that never runs again (#1054).
//!
//! So the editor gets a process group of its own, and the terminal while it
//! runs. When it stops it carries on at once: nothing could bring it back
//! later, since the host has no job control for it.

use std::{io, process::Command};

#[cfg(unix)]
use rustix::{
    io::Errno,
    process::{getpgrp, kill_process_group, setpgid, waitpid, Pid, Signal, WaitOptions},
    termios::{tcgetpgrp, tcsetpgrp},
};

use super::tty_mode::TtyModeGuard;

/// Sets `command` up to run as the editor: in a group of its own, which takes
/// the terminal before the editor starts when the host has it.
///
/// Call it once per command: each call adds another step to its spawn.
#[cfg(unix)]
pub(crate) fn prepare(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    command.process_group(0);
    // SAFETY: `take_the_terminal` makes only async-signal-safe calls.
    unsafe {
        command.pre_exec(|| {
            take_the_terminal();
            Ok(())
        });
    }
}

#[cfg(not(unix))]
pub(crate) fn prepare(_command: &mut Command) {}

/// In the editor's process, between fork and exec: take the terminal for its
/// group if the host has it, so the editor never runs in the background.
///
/// The host hands it over too, but only once the spawn returned, after the
/// exec. An editor that reads the terminal before that is stopped by
/// `SIGTTIN`, or, as a host such as nushell ignores it and the editor
/// inherits that, fails the read with `EIO` and quits. For the same reason
/// the job control signals get their default handling back, as a shell gives
/// the programs it runs in the foreground.
#[cfg(unix)]
fn take_the_terminal() {
    use libc::{SIGTSTP, SIGTTIN, SIGTTOU, SIG_DFL, STDIN_FILENO};

    // SAFETY: each call is async-signal-safe, and the signal sets are
    // initialized by `sigemptyset` and `sigprocmask` before use.
    unsafe {
        if libc::isatty(STDIN_FILENO) != 1 {
            return;
        }
        let own = libc::getpgrp();
        let foreground = libc::tcgetpgrp(STDIN_FILENO);
        if foreground != own {
            if foreground != libc::getpgid(libc::getppid()) {
                // The host is in the background itself: nothing to take.
                return;
            }
            // From a background group this raises `SIGTTOU`, which would
            // stop the editor before it runs.
            let mut ttou = std::mem::zeroed();
            libc::sigemptyset(&mut ttou);
            libc::sigaddset(&mut ttou, SIGTTOU);
            let mut old = std::mem::zeroed();
            libc::sigprocmask(libc::SIG_BLOCK, &ttou, &mut old);
            libc::tcsetpgrp(STDIN_FILENO, own);
            libc::sigprocmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
        }
        for signal in [SIGTSTP, SIGTTIN, SIGTTOU] {
            libc::signal(signal, SIG_DFL);
        }
    }
}

/// Runs `command`, set up by [`prepare`], to the end, resuming it whenever
/// it stops, and puts the terminal back as the editor found it, whatever
/// mode it leaves behind.
///
/// Only the editor's own stops are seen. An `$EDITOR` that is a wrapper
/// script ignoring `SIGTSTP` and running the editor as its child is not
/// covered: the editor is no child of the host, so no wait of the host's
/// reports its stop.
#[cfg(unix)]
pub(crate) fn run(command: &mut Command) -> io::Result<()> {
    use std::os::unix::process::CommandExt;

    // Dropped after the handover: only the foreground group may set the mode.
    let mode = TtyModeGuard::save();
    let child = command.process_group(0).spawn()?;
    let group = Pid::from_child(&child);
    let _handover = mode.as_ref().and_then(|mode| Handover::to(mode, group));

    loop {
        match waitpid(Some(group), WaitOptions::UNTRACED) {
            Ok(Some((_, status))) if status.stopped() => kill_process_group(group, Signal::CONT)?,
            Ok(_) => return Ok(()),
            Err(Errno::INTR) => {}
            Err(err) => return Err(err.into()),
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn run(command: &mut Command) -> io::Result<()> {
    let _mode = TtyModeGuard::save();
    command.spawn()?.wait().map(drop)
}

/// Hands the terminal to `group`, blocking `SIGTTOU` for the call so the host
/// is not stopped when its process group is in the background (either during
/// teardown, or during setup if the child's `take_the_terminal` already moved
/// the terminal to `group`).
#[cfg(unix)]
fn set_foreground_group(tty: std::os::fd::BorrowedFd<'_>, group: Pid) {
    // SAFETY: the signal sets are initialized by `sigemptyset` and
    // `pthread_sigmask` before use, and only this thread's mask changes,
    // put back as it was below.
    unsafe {
        let mut ttou = std::mem::zeroed();
        libc::sigemptyset(&mut ttou);
        libc::sigaddset(&mut ttou, libc::SIGTTOU);
        let mut old = std::mem::zeroed();
        libc::pthread_sigmask(libc::SIG_BLOCK, &ttou, &mut old);
        let _ = tcsetpgrp(tty, group);
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
    }
}

/// The terminal handed to the editor's group, taken back for the host's on
/// drop. Only made while the host's group has the terminal.
#[cfg(unix)]
struct Handover<'a> {
    mode: &'a TtyModeGuard,
    host: Pid,
}

#[cfg(unix)]
impl<'a> Handover<'a> {
    fn to(mode: &'a TtyModeGuard, group: Pid) -> Option<Self> {
        let host = getpgrp();
        // The editor may have taken it already, in `take_the_terminal`.
        let foreground = tcgetpgrp(mode.tty()).ok()?;
        if foreground != host && foreground != group {
            return None;
        }
        // Also set from here, as the child may not have joined it yet.
        // Block `SIGTTOU` around `tcsetpgrp` as well: if `take_the_terminal`
        // already moved the terminal to `group` (before or after `tcgetpgrp`
        // above), the host is in the background and an unblocked `tcsetpgrp`
        // stops any host with default `SIGTTOU` handling.
        if foreground != group {
            let _ = setpgid(Some(group), Some(group));
            set_foreground_group(mode.tty(), group);
        }
        Some(Self { mode, host })
    }
}

#[cfg(unix)]
impl Drop for Handover<'_> {
    fn drop(&mut self) {
        // The host's group is in the background here, and changing the
        // terminal from there raises `SIGTTOU`, which stops it unless blocked.
        set_foreground_group(self.mode.tty(), self.host);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};

    /// Runs `script` as the editor on another thread, so a wait that never
    /// returns fails the test instead of hanging it.
    fn run_script(script: &str) -> io::Result<()> {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        prepare(&mut command);
        let (done, ran) = mpsc::channel();
        thread::spawn(move || done.send(run(&mut command)));
        ran.recv_timeout(Duration::from_secs(10))
            .expect("the editor was never resumed")
    }

    /// Ctrl+Z in vim stops vim. It carries on at once rather than leave the
    /// host waiting on a stopped process with its prompt gone.
    #[test]
    fn a_stopped_editor_carries_on() {
        run_script("kill -STOP $$; exit 3").unwrap();
    }

    /// Running the editor from a foreground host with default `SIGTTOU` handling
    /// must not stop the host when `take_the_terminal` hands the terminal to the
    /// child before `Handover::to` runs.
    #[test]
    fn handover_does_not_stop_host_with_default_sigttou() {
        const ROLE_ENV: &str = "REEDLINE_EDITOR_JOB_PTY_ROLE";
        const TEST_NAME: &str =
            "terminal_extensions::editor_job::tests::handover_does_not_stop_host_with_default_sigttou";

        use std::os::unix::process::CommandExt;
        use std::time::Instant;

        match std::env::var(ROLE_ENV).ok().as_deref() {
            // Process B: foreground host in a non-orphaned process group (session
            // leader is Process A in the same session, mirroring a real shell).
            Some("host") => {
                // SAFETY: `signal` with `SIG_DFL` is standard POSIX.
                unsafe {
                    libc::signal(libc::SIGTTOU, libc::SIG_DFL);
                }
                let stdin = std::io::stdin();
                let host = getpgrp();
                let deadline = Instant::now() + Duration::from_secs(5);
                while tcgetpgrp(&stdin).ok() != Some(host) {
                    assert!(
                        Instant::now() < deadline,
                        "host never received foreground pty"
                    );
                    thread::sleep(Duration::from_millis(5));
                }

                // 1. Deterministically exercise the race where `take_the_terminal`
                // moves the foreground terminal to the editor BEFORE `Handover::to`.
                let mode = TtyModeGuard::save().expect("host has controlling pty");
                let mut sleeper = Command::new("sh");
                sleeper.args(["-c", "sleep 5"]);
                prepare(&mut sleeper);
                let mut child = sleeper.spawn().unwrap();
                let group = Pid::from_child(&child);
                let wait_fg = Instant::now() + Duration::from_secs(5);
                while tcgetpgrp(mode.tty()).ok() != Some(group) {
                    assert!(
                        Instant::now() < wait_fg,
                        "editor pre_exec never took foreground pty"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                {
                    let handover = Handover::to(&mode, group);
                    assert!(handover.is_some(), "Handover::to must succeed");
                }
                let _ = child.kill();
                let _ = child.wait();
                assert_eq!(
                    tcgetpgrp(&stdin).expect("host regains controlling pty"),
                    host
                );

                // 2. End-to-end `run` with a stopped editor on the foreground PTY.
                let mut editor = Command::new("sh");
                editor.args(["-c", "kill -STOP $$; exit 0"]);
                prepare(&mut editor);
                run(&mut editor).unwrap();
                assert_eq!(
                    tcgetpgrp(&stdin).expect("host regains controlling pty after run"),
                    host
                );
                return;
            }
            // Process A: session leader owning the PTY; spawns Process B in its own
            // process group so B is NOT orphaned and receives real `SIGTTOU`.
            Some("session") => {
                let stdin = std::io::stdin();
                let mut host_cmd = Command::new(std::env::current_exe().unwrap());
                host_cmd
                    .args(["--exact", TEST_NAME, "--nocapture"])
                    .env(ROLE_ENV, "host")
                    .process_group(0);
                // Reaped via `waitpid` below so `WaitOptions::UNTRACED` catches stops.
                #[allow(clippy::zombie_processes)]
                let mut host = host_cmd.spawn().unwrap();
                let host_pgid = Pid::from_child(&host);
                let _ = setpgid(Some(host_pgid), Some(host_pgid));
                let _ = tcsetpgrp(&stdin, host_pgid);

                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    match waitpid(Some(host_pgid), WaitOptions::UNTRACED | WaitOptions::NOHANG) {
                        Ok(Some((_, status))) if status.stopped() => {
                            let sig = status.stopping_signal();
                            let _ = host.kill();
                            let _ = waitpid(Some(host_pgid), WaitOptions::empty());
                            panic!("host stopped by {sig:?} during terminal handover");
                        }
                        Ok(Some((_, status))) => {
                            assert!(
                                status.exited() && status.exit_status() == Some(0),
                                "host process failed: {status:?}"
                            );
                            return;
                        }
                        Ok(None) => {
                            if Instant::now() >= deadline {
                                let _ = host.kill();
                                let _ = waitpid(Some(host_pgid), WaitOptions::empty());
                                panic!("host process timed out during handover");
                            }
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(Errno::INTR) => {}
                        Err(err) => panic!("waitpid failed: {err}"),
                    }
                }
            }
            _ => {}
        }

        use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
        use std::{fs::File, io::Read};

        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let slave_name = ptsname(&master, Vec::new()).unwrap();

        let mut master_reader = File::from(master);
        let drain = thread::spawn(move || {
            let mut buf = [0u8; 256];
            let mut captured = Vec::new();
            while let Ok(n) = master_reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                captured.extend_from_slice(&buf[..n]);
            }
            captured
        });

        let mut session_cmd = Command::new(std::env::current_exe().unwrap());
        session_cmd
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(ROLE_ENV, "session");

        // SAFETY: only async-signal-safe libc calls run inside `pre_exec`.
        unsafe {
            session_cmd.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                let fd = libc::open(slave_name.as_ptr(), libc::O_RDWR);
                if fd == -1 {
                    return Err(io::Error::last_os_error());
                }
                let _ = libc::ioctl(fd, libc::TIOCSCTTY as _, 0);
                for target in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
                    if libc::dup2(fd, target) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                }
                if fd > libc::STDERR_FILENO {
                    libc::close(fd);
                }
                Ok(())
            });
        }

        let mut session = session_cmd.spawn().unwrap();
        let status = session.wait().unwrap();
        let out = drain.join().unwrap_or_default();
        assert!(
            status.success(),
            "pty session failed ({status:?}); output:\n{}",
            String::from_utf8_lossy(&out)
        );
    }

    /// neovim stops its whole process group, which must not be the host's.
    /// Checked by the group's id, since a stop that reached the host's group
    /// would stop the tests themselves.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_editor_runs_in_a_group_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let group = dir.path().join("group");
        // The fifth field of `stat` is the process group.
        run_script(&format!(
            "cut -d' ' -f5 /proc/$$/stat > '{}'",
            group.display()
        ))
        .unwrap();

        let editor_group: i32 = std::fs::read_to_string(group)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_ne!(
            editor_group,
            rustix::process::getpgrp().as_raw_nonzero().get()
        );
    }
}
