// Create a default reedline object to handle user input
// to run:
// cargo run --example external_printer

use {
    reedline::ExternalPrinter,
    reedline::{DefaultPrompt, Reedline, Signal},
    std::thread,
    std::thread::sleep,
    std::time::Duration,
};

fn main() {
    let mut line_editor = Reedline::create();
    // Each line wakes the editor, which prints it as it arrives.
    let printer = ExternalPrinter::default().with_wake(line_editor.wake());

    // grab a sender per producer thread; only the engine holds the receiving end.
    let p_sender_slow = printer.sender();
    let p_sender_fast = printer.sender();

    // external printer that prints a message every second
    thread::spawn(move || {
        let mut i = 1;
        loop {
            sleep(Duration::from_secs(1));
            assert!(p_sender_slow
                .send(format!("Message {i} delivered.\nWith two lines!"))
                .is_ok());
            i += 1;
        }
    });

    // external printer that prints a bunch of messages after 3 seconds
    thread::spawn(move || {
        sleep(Duration::from_secs(3));
        for _ in 0..10 {
            sleep(Duration::from_millis(1));
            assert!(p_sender_fast.send("Fast Hello !".to_string()).is_ok());
        }
    });

    line_editor = line_editor.with_external_printer(printer);
    let prompt = DefaultPrompt::default();

    loop {
        if let Ok(sig) = line_editor.read_line(&prompt) {
            match sig {
                Signal::Success(buffer) => {
                    println!("We processed: {buffer}");
                }
                Signal::CtrlD | Signal::CtrlC(_) => {
                    println!("\nAborted!");
                    break;
                }
                _ => {}
            }
            continue;
        }
        break;
    }
}
