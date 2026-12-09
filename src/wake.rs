//! Waking a [`Reedline::read_line`](crate::Reedline::read_line) that waits for input.

use crate::terminal_extensions::input;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

/// A handle another thread uses to wake a running `read_line`.
///
/// Take the editor's from [`Reedline::wake`](crate::Reedline::wake) and give clones of it to
/// whatever works in the background: a repaint request, a completion that finished, a line for
/// the external printer. Whatever they wake the editor for, they keep themselves; waking only
/// makes the editor look.
///
/// On unix the editor sleeps on the terminal, and a wake ends the sleep. Where it cannot sleep
/// so, as on Windows, an editor that a handle can wake looks every
/// [poll interval](crate::Reedline::with_poll_interval) instead.
#[derive(Clone, Debug, Default)]
pub struct Wake(Arc<AtomicBool>);

impl Wake {
    /// Wakes the editor if it sleeps, or makes its next wait return at once.
    pub fn wake(&self) {
        self.0.store(true, Ordering::Release);
        input::interrupt();
    }

    /// Whether a wake came that nobody has taken yet.
    pub(crate) fn is_woken(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// Whether a wake came since the last call.
    pub(crate) fn take_woken(&self) -> bool {
        self.0.swap(false, Ordering::AcqRel)
    }

    /// Whether a handle other than this one can wake the editor.
    pub(crate) fn is_shared(&self) -> bool {
        Arc::strong_count(&self.0) > 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wake_before_the_wait_is_not_lost() {
        let wake = Wake::default();
        wake.clone().wake();
        assert!(wake.is_woken());
        assert!(wake.take_woken());
        // Seen once: the next wait sleeps again.
        assert!(!wake.take_woken());
    }

    #[test]
    fn a_wake_from_another_thread_is_seen() {
        let wake = Wake::default();
        let other = wake.clone();
        std::thread::spawn(move || other.wake())
            .join()
            .expect("waker thread");
        assert!(wake.take_woken());
    }

    #[test]
    fn a_handle_given_out_shares_the_wake() {
        let wake = Wake::default();
        assert!(!wake.is_shared());
        let given = wake.clone();
        assert!(wake.is_shared());
        drop(given);
        assert!(!wake.is_shared());
    }
}
