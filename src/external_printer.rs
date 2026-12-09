//! To print messages while editing a line
//!
//! See example:
//!
//! ``` shell
//! cargo run --example external_printer
//! ```
use crate::Wake;
use std::{
    fmt::Display,
    io,
    sync::{
        mpsc::{sync_channel, Receiver, SendError, SyncSender, TrySendError},
        Arc, OnceLock,
    },
};

pub const EXTERNAL_PRINTER_DEFAULT_CAPACITY: usize = 20;

/// An ExternalPrinter allows to print messages of text while editing a line.
/// The message is printed as a new line, the line-edit will continue below the
/// output.
#[derive(Debug)]
pub struct ExternalPrinter<T>
where
    T: Display,
{
    sender: PrinterSender<T>,
    receiver: Receiver<T>,
}

/// Sends lines to an [`ExternalPrinter`] from any thread.
///
/// The sender of a printer made [`with_wake`](ExternalPrinter::with_wake)
/// wakes the editor for each line, which prints it at once instead of at its
/// next check.
#[derive(Debug)]
pub struct PrinterSender<T> {
    sender: SyncSender<T>,
    /// The editor's wake, one for every sender of the printer: a sender handed out before the
    /// printer was given it wakes the editor as well.
    wake: Arc<OnceLock<Wake>>,
}

impl<T> Clone for PrinterSender<T> {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            wake: Arc::clone(&self.wake),
        }
    }
}

impl<T> PrinterSender<T> {
    /// Queues `line`, blocking while the printer's queue is full.
    pub fn send(&self, line: T) -> Result<(), SendError<T>> {
        self.sender.send(line)?;
        self.wake();
        Ok(())
    }

    /// Queues `line` unless the printer's queue is full.
    pub fn try_send(&self, line: T) -> Result<(), TrySendError<T>> {
        self.sender.try_send(line)?;
        self.wake();
        Ok(())
    }

    fn wake(&self) {
        if let Some(wake) = self.wake.get() {
            wake.wake();
        }
    }
}

impl<T> ExternalPrinter<T>
where
    T: Display,
{
    /// Creates an ExternalPrinter to store lines with a max_cap
    ///
    /// Nothing wakes the editor for its lines: the editor checks for them
    /// every [poll interval](crate::Reedline::with_poll_interval) while it
    /// waits for input. See [`with_wake`](Self::with_wake).
    pub fn new(max_cap: usize) -> Self {
        let (sender, receiver) = sync_channel::<T>(max_cap);
        Self {
            sender: PrinterSender {
                sender,
                wake: Arc::default(),
            },
            receiver,
        }
    }

    /// Has every line wake the editor, which prints it as it arrives and
    /// otherwise sleeps. `wake` is the editor's, from
    /// [`Reedline::wake`](crate::Reedline::wake). Every sender of the printer
    /// wakes it, those handed out before this as well. A printer keeps the
    /// first wake it is given.
    #[must_use]
    pub fn with_wake(self, wake: Wake) -> Self {
        let _ = self.sender.wake.set(wake);
        self
    }

    /// A handle to send lines to the printer from another thread.
    pub fn sender(&self) -> PrinterSender<T> {
        self.sender.clone()
    }

    /// Receiver to get messages if any
    pub fn receiver(&self) -> &Receiver<T> {
        &self.receiver
    }

    /// Send a line through the printer's own sender; blocks if `max_cap` is reached.
    pub fn print(&self, line: T) -> Result<(), SendError<T>> {
        self.sender.send(line)
    }

    /// Convenience method to get a line if any, doesn't block.
    pub fn get_line(&self) -> Option<T> {
        self.receiver.try_recv().ok()
    }
}

impl<T> Default for ExternalPrinter<T>
where
    T: Display,
{
    fn default() -> Self {
        Self::new(EXTERNAL_PRINTER_DEFAULT_CAPACITY)
    }
}

/// A source of text that arrives while a line is being edited.
pub trait ExternalOutput: Send {
    /// Text received since the last call, in arrival order. Must not block.
    ///
    /// Each string is printed as whole lines, split at its newlines. One
    /// without a trailing newline still ends its line, so a source that
    /// reads in chunks should hand over complete lines.
    fn drain(&mut self) -> io::Result<Vec<String>>;

    /// Whether text can still arrive, so the editor must keep checking for it
    /// while it waits for input. A source that wakes the editor for its text,
    /// through a [`Wake`], answers `false`: the editor drains it whenever it
    /// is woken.
    ///
    /// The editor asks on every pass of its input loop. While this returns
    /// `false` it blocks on input instead of waking every
    /// [poll interval](crate::Reedline::with_poll_interval), and text that
    /// arrives anyway is printed after the next key press. Return `false` only
    /// when nothing is waiting to be drained and nothing can arrive. The
    /// default keeps checking.
    ///
    /// The answer is only read between two waits. A change from `false` to
    /// `true` while the editor is blocked on input goes unnoticed until the
    /// next key press.
    ///
    /// Check that nothing can arrive before checking that nothing is waiting,
    /// or read both under one lock. Checked the other way round, a sender can
    /// queue its last text and finish between the two reads, and the answer
    /// is `false` with text left waiting.
    fn needs_polling(&self) -> bool {
        true
    }
}

impl<T: Display + Send> ExternalOutput for ExternalPrinter<T> {
    fn drain(&mut self) -> io::Result<Vec<String>> {
        let mut messages = Vec::new();
        // `Disconnected` cannot happen while `self.sender` is alive, so any
        // `Err` just ends the drain.
        while let Ok(message) = self.receiver.try_recv() {
            messages.push(message.to_string());
        }
        Ok(messages)
    }

    fn needs_polling(&self) -> bool {
        self.sender.wake.get().is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_sent_from_another_thread_is_received() {
        let printer = ExternalPrinter::<String>::new(2);
        let sender = printer.sender();
        std::thread::spawn(move || sender.send("hello".to_string()).unwrap())
            .join()
            .unwrap();
        assert_eq!(printer.get_line().as_deref(), Some("hello"));
        assert_eq!(printer.get_line(), None);
    }

    #[test]
    fn print_goes_through_the_same_channel() {
        let printer = ExternalPrinter::<String>::new(1);
        printer.print("via print".to_string()).unwrap();
        assert_eq!(printer.get_line().as_deref(), Some("via print"));
    }

    #[test]
    fn a_line_wakes_the_editor_of_a_printer_with_a_wake() {
        let wake = Wake::default();
        let printer = ExternalPrinter::<String>::new(2).with_wake(wake.clone());
        let sender = printer.sender();
        std::thread::spawn(move || sender.send("hello".to_string()).unwrap())
            .join()
            .unwrap();
        assert!(wake.take_woken());
        printer.print("via print".to_string()).unwrap();
        assert!(wake.take_woken());
        assert!(!printer.needs_polling());
    }

    #[test]
    fn a_sender_handed_out_before_the_wake_wakes_the_editor() {
        let (wake, printer) = (Wake::default(), ExternalPrinter::<String>::new(2));
        let early = printer.sender();
        let printer = printer.with_wake(wake.clone());
        early.send("early".to_string()).unwrap();
        assert!(wake.take_woken() && !printer.needs_polling());
    }

    #[test]
    fn a_printer_without_a_wake_is_polled() {
        assert!(ExternalPrinter::<String>::new(1).needs_polling());
    }

    #[test]
    fn drain_returns_messages_in_order() {
        let mut printer = ExternalPrinter::<String>::new(2);
        printer.print("one\ntwo".to_string()).unwrap();
        printer.print("three".to_string()).unwrap();
        assert_eq!(printer.drain().unwrap(), ["one\ntwo", "three"]);
        assert!(printer.drain().unwrap().is_empty());
    }
}
