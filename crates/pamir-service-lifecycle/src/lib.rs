//! What pamird, the relay, and the registry have in common as services: the one
//! event loop a service runs, job threads, locked memory, systemd's readiness
//! and watchdog, signals, logging, and the watching and reading of a directory
//! of state files. [`run`](fn@run) starts a service in the order these need.
//! See `docs/reference/internals/service-lifecycle.md`.
//!
//! netshim does not depend on this crate. It runs in a pod, where there is
//! no systemd and no lock, and keeps its crates few.

mod backoff;
mod clock;
pub mod directories;
mod job_thread;
mod log;
mod memory;
mod panic;
mod run;
mod stop;
mod systemd;
mod watch;

pub use backoff::Backoff;
pub use clock::Clock;
#[cfg(feature = "test-threads")]
pub use job_thread::TestThreads;
pub use job_thread::{JobThread, JobThreadEnded, Jobs, Threads};
pub use run::{Service, run};
pub use stop::Stop;
pub use watch::{Also, Directory, Look, ReadError, Watch, Watched};
