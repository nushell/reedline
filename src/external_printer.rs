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
        atomic::{AtomicBool, Ordering},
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
    /// Set once [`sender`](Self::sender) handed out a channel sender, whose
    /// lines wake nothing: the editor then checks for lines on a timer.
    plain_sender: AtomicBool,
}

/// Sends lines to an [`ExternalPrinter`] from any thread, and wakes the editor
/// for each, which prints it at once instead of at its next check.
#[derive(Debug)]
pub struct PrinterSender<T> {
    sender: SyncSender<T>,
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
    pub fn new(max_cap: usize) -> Self {
        let (sender, receiver) = sync_channel::<T>(max_cap);
        Self {
            sender: PrinterSender {
                sender,
                wake: Arc::default(),
            },
            receiver,
            plain_sender: AtomicBool::new(false),
        }
    }
    /// Gets a `SyncSender` to use the printer externally by sending lines to it
    ///
    /// Its lines wake nothing, so once one is handed out the editor checks for
    /// lines every [poll interval](crate::Reedline::with_poll_interval) while it
    /// waits for input. [`waking_sender`](Self::waking_sender) has the editor
    /// print each line as it arrives instead.
    pub fn sender(&self) -> SyncSender<T> {
        self.plain_sender.store(true, Ordering::Relaxed);
        self.sender.sender.clone()
    }

    /// A handle to send lines from another thread that wakes the editor for
    /// each, which then prints it at once.
    pub fn waking_sender(&self) -> PrinterSender<T> {
        self.sender.clone()
    }
    /// Receiver to get messages if any
    pub fn receiver(&self) -> &Receiver<T> {
        &self.receiver
    }

    /// Send a line through the printer's own sender; blocks if `max_cap` is reached.
    ///
    /// Wakes the editor, as a [`waking_sender`](Self::waking_sender) does.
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

    /// Hands over the handle that wakes the editor, for a source that can
    /// wake it when it has text. Called once, by
    /// [`Reedline::with_external_printer`](crate::Reedline::with_external_printer).
    fn attach(&mut self, wake: Wake) {
        let _ = wake;
    }

    /// Whether the source wakes the editor whenever it has text. One that
    /// does is never polled; one that does not is checked every
    /// [poll interval](crate::Reedline::with_poll_interval) for as long as
    /// [`needs_polling`](Self::needs_polling) says text can still arrive. The
    /// default does not wake.
    fn wakes(&self) -> bool {
        false
    }

    /// Whether text can still arrive, so the editor must keep checking for it
    /// while it waits for input.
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

    fn attach(&mut self, wake: Wake) {
        // A printer handed to a second editor keeps waking the first.
        let _ = self.sender.wake.set(wake);
    }

    fn wakes(&self) -> bool {
        !self.plain_sender.load(Ordering::Relaxed)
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
    fn a_line_from_another_thread_wakes_the_editor() {
        let mut printer = ExternalPrinter::<String>::new(2);
        let wake = Wake::default();
        printer.attach(wake.clone());
        let sender = printer.waking_sender();
        std::thread::spawn(move || sender.send("hello".to_string()).unwrap())
            .join()
            .unwrap();
        assert!(wake.take_woken());
        assert_eq!(printer.get_line().as_deref(), Some("hello"));
        assert!(printer.wakes());
    }

    #[test]
    fn print_wakes_the_editor() {
        let mut printer = ExternalPrinter::<String>::new(1);
        let wake = Wake::default();
        printer.attach(wake.clone());
        printer.print("via print".to_string()).unwrap();
        assert!(wake.take_woken());
    }

    /// A plain channel sender wakes nothing, so the editor has to go on
    /// checking for its lines.
    #[test]
    fn handing_out_a_channel_sender_falls_back_to_polling() {
        let printer = ExternalPrinter::<String>::new(1);
        assert!(printer.wakes());
        let _sender = printer.sender();
        assert!(!printer.wakes());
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
