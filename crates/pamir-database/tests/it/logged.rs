//! The lines a library logs, kept for a test to read.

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

    /// Every line written.
    pub(crate) fn text(&self) -> Result<String, Box<dyn Error>> {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Ok(String::from_utf8(bytes)?)
    }

    /// Every line written but the lines of the watch on stalls, for a test that
    /// is not about stalls. The watch runs on tokio's real clock, so a commit
    /// that waits five seconds on a slow disk logs a stall in any test.
    pub(crate) fn without_stalls(&self) -> Result<String, Box<dyn Error>> {
        Ok(self
            .text()?
            .lines()
            .filter(|line| !line.contains(" pamir_database::database: "))
            .map(|line| format!("{line}\n"))
            .collect())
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
