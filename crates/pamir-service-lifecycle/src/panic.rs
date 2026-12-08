//! A panic is a bug, and ends the service in every build.
//!
//! The release profile aborts on a panic already. A development build would
//! otherwise unwind the one thread that panicked, and leave a service
//! running without it, and no test should pass against such a service.
//! systemd restarts a service that ends.

use std::{
    panic::{set_hook, take_hook},
    process,
};

use tracing::Level;

use crate::log::StandardError;

/// Sets the hook that writes a panic as one line at `error`, calls the
/// usual hook, and aborts. The line goes through the writer and not through
/// `tracing`, since the subscriber may be what panicked, and it is what
/// `journalctl -p err` finds. It waits to be written, even on a journal that
/// is behind. A panic on the loop's thread stops the watchdog's word, which
/// bounds that wait. A panic on a job thread is bounded only once the loop
/// next logs, and waits for the writer the hook holds. The usual hook says the
/// same again, with a backtrace where `RUST_BACKTRACE` asks for one.
pub(crate) fn set(writer: StandardError) {
    let usual = take_hook();
    set_hook(Box::new(move |info| {
        writer.write_line_waiting(Level::ERROR, format!("ERROR {info}\n").as_bytes());
        usual(info);
        process::abort();
    }));
}
