//! The lines a library logs, kept for a test to read. The system tests include
//! this file too.

use std::{
    error::Error,
    io,
    sync::{Arc, Mutex, PoisonError},
};

use tracing::Subscriber;
use tracing_subscriber::fmt;

/// The lines a test's subscriber wrote, in the stock format with no time, as
/// a service writes them.
#[derive(Clone, Default)]
pub(crate) struct Logged(Arc<Mutex<Vec<u8>>>);

impl Logged {
    /// A subscriber that writes here, for the test to set on its own thread.
    pub(crate) fn subscriber(&self) -> impl Subscriber + Send + Sync + 'static {
        let logged = self.clone();
        fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || logged.clone())
            .finish()
    }

    pub(crate) fn text(&self) -> Result<String, Box<dyn Error>> {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Ok(String::from_utf8(bytes)?)
    }
}

impl io::Write for Logged {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
