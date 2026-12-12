//! Job threads, for work that would make the loop wait: a database's commits,
//! or the writing of what containers print. The loop hands the thread a job
//! and goes on. A job carries its own way back, a sender of tokio's, and a
//! send on it from the thread wakes the loop through tokio's own waker, so the
//! loop polls nothing.
//!
//! A service starts its threads through [`Threads::start_thread`] on its
//! [`Service`](crate::Service), before it is ready. A thread the unit's
//! `TasksMax=` refuses is then a start that fails with the reason, where
//! `std::thread::spawn` would panic. A test of another crate starts them on
//! `TestThreads`, under the `test-threads` feature, since only
//! [`run`](fn@crate::run) makes a [`Service`](crate::Service).
//!
//! [`run`](fn@crate::run) holds the one strong sender of each thread's channel,
//! and a [`JobThread`] holds a weak one. So a thread's end is
//! [`run`](fn@crate::run)'s to make, once the service's future has returned,
//! however many tasks still hold a [`JobThread`]: the thread finishes the jobs
//! it was handed and returns, and a [`JobThread`] held after that refuses jobs.
//! [`run`](fn@crate::run) waits for each thread on the loop, so that a second
//! signal still ends the process.
//!
//! Under the lock a thread's whole stack is resident from its start, used
//! or not, so each thread is given 256 KiB, where Rust's default is 2 MiB.
//! What a thread allocates and frees also stays locked, at the largest its
//! heap has been, so a thread keeps its buffers and uses them again.

use std::{
    any::Any,
    error::Error,
    fmt::{self, Display, Formatter},
    io,
    thread::{Builder, JoinHandle},
};

#[cfg(feature = "test-threads")]
use std::cell::RefCell;

use tokio::sync::{
    mpsc::{UnboundedReceiver, WeakUnboundedSender, unbounded_channel},
    oneshot,
};
#[cfg(feature = "test-threads")]
use tracing::{
    Dispatch,
    dispatcher::{get_default, with_default},
};

/// The stack of every thread beside the loop. The relay's file work used under
/// 8 KiB, and a database thread's commits, opens, and rewrites on redb fit in
/// 96 KiB in a development build.
pub(crate) const STACK_BYTES: usize = 256 * 1024;

/// The loop's end of a job thread, through which it hands the thread jobs.
/// Holding it does not keep the thread running.
pub struct JobThread<Job> {
    jobs: WeakUnboundedSender<Job>,
}

/// A second handle on the same thread, for another task that hands it jobs.
/// It is written out, so that a job need not be [`Clone`] itself.
impl<Job> Clone for JobThread<Job> {
    fn clone(&self) -> JobThread<Job> {
        JobThread {
            jobs: self.jobs.clone(),
        }
    }
}

/// The thread's end: the jobs the loop hands it.
pub struct Jobs<Job> {
    jobs: UnboundedReceiver<Job>,
}

/// A thread that [`run`](fn@crate::run) ends and waits for once the service's
/// future has returned.
pub(crate) struct Running {
    pub(crate) name: &'static str,
    /// The one strong sender of the thread's channel. Dropping it ends the
    /// thread once the jobs already handed are done.
    pub(crate) jobs: Box<dyn Any>,
    /// Resolves once the thread's body has returned.
    pub(crate) ended: oneshot::Receiver<()>,
    pub(crate) thread: JoinHandle<()>,
}

/// The starter of job threads: a service's [`Service`](crate::Service), and a
/// test's `TestThreads`, under the `test-threads` feature.
pub trait Threads {
    /// Starts a job thread, named `name` for `top -H`, that runs `body` on the
    /// jobs it is handed. A [`JobThread`] still held after the thread is ended
    /// refuses jobs.
    fn start_thread<Job: Send + 'static>(
        &self,
        name: &'static str,
        body: impl FnOnce(Jobs<Job>) + Send + 'static,
    ) -> io::Result<JobThread<Job>>;
}

/// Job threads for a test, which has no [`Service`](crate::Service). A
/// thread gets the test's subscriber, so a test reads what the thread logs.
/// No program Pamir ships may turn the feature on (`deny-shipped.toml`).
#[cfg(feature = "test-threads")]
#[derive(Default)]
pub struct TestThreads {
    threads: RefCell<Vec<Running>>,
}

#[cfg(feature = "test-threads")]
impl TestThreads {
    /// Closes every thread's queue at once, as [`run`](fn@crate::run) does
    /// when a service ends, and resolves once each thread has finished the
    /// jobs already in it.
    pub fn finish(self) -> impl Future<Output = ()> {
        let ending: Vec<_> = self
            .threads
            .into_inner()
            .into_iter()
            .map(|running| {
                drop(running.jobs);
                (running.ended, running.thread)
            })
            .collect();
        async move {
            for (ended, thread) in ending {
                let _ = ended.await;
                let _ = thread.join();
            }
        }
    }
}

#[cfg(feature = "test-threads")]
impl Threads for TestThreads {
    fn start_thread<Job: Send + 'static>(
        &self,
        name: &'static str,
        body: impl FnOnce(Jobs<Job>) + Send + 'static,
    ) -> io::Result<JobThread<Job>> {
        let subscriber = get_default(Dispatch::clone);
        let (thread, running) = start(name, move |jobs| {
            with_default(&subscriber, || body(jobs));
        })?;
        self.threads.borrow_mut().push(running);
        Ok(thread)
    }
}

/// The thread has ended, so it takes no more jobs.
#[derive(Debug)]
pub struct JobThreadEnded;

impl Display for JobThreadEnded {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("the thread has ended, and takes no more jobs")
    }
}

impl Error for JobThreadEnded {}

/// Starts a thread, named `name` for `top -H`, that runs `body` on the jobs
/// it is handed.
pub(crate) fn start<Job: Send + 'static>(
    name: &'static str,
    body: impl FnOnce(Jobs<Job>) + Send + 'static,
) -> io::Result<(JobThread<Job>, Running)> {
    let (sender, receiver) = unbounded_channel();
    let jobs = Jobs { jobs: receiver };
    let (finished, ended) = oneshot::channel();
    let thread = Builder::new()
        .name(name.to_owned())
        .stack_size(STACK_BYTES)
        .spawn(move || {
            body(jobs);
            let _ = finished.send(());
        })?;
    Ok((
        JobThread {
            jobs: sender.downgrade(),
        },
        Running {
            name,
            jobs: Box::new(sender),
            ended,
            thread,
        },
    ))
}

impl<Job> JobThread<Job> {
    /// Hands the thread a job. It never waits: the queue has no bound of its
    /// own, and what bounds it is the service's, such as the calls waiting on
    /// their changes. It fails once the thread has ended, whether
    /// [`run`](fn@crate::run) ended it or its body returned.
    pub fn hand(&self, job: Job) -> Result<(), JobThreadEnded> {
        let jobs = self.jobs.upgrade().ok_or(JobThreadEnded)?;
        jobs.send(job).map_err(|_| JobThreadEnded)
    }
}

/// Each job in turn, waiting for the next, until [`run`](fn@crate::run) has
/// ended the thread and no job is left.
impl<Job> Iterator for Jobs<Job> {
    type Item = Job;

    fn next(&mut self) -> Option<Job> {
        self.jobs.blocking_recv()
    }
}

impl<Job> Jobs<Job> {
    /// The next job already in the queue, or none, without waiting for one. A
    /// thread that commits uses it for group commit: it takes a job, drains the
    /// rest of the queue, and commits them all with one sync.
    pub fn waiting(&mut self) -> Option<Job> {
        self.jobs.try_recv().ok()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        error::Error,
        sync::{Arc, Mutex, mpsc},
    };

    use insta::assert_snapshot;
    use tokio::sync::oneshot;

    use super::{Jobs, Running, start};

    /// A job for a thread that answers each job with the size of the batch
    /// it was taken in.
    struct Job {
        number: u32,
        /// Held by the test while the thread works on the job, as a commit
        /// holds a thread while its sync runs.
        held: Option<mpsc::Receiver<()>>,
        answer: oneshot::Sender<String>,
    }

    /// Takes a job, waits while it is held, takes every job handed
    /// meanwhile, and answers each.
    fn batches(mut jobs: Jobs<Job>) {
        while let Some(first) = jobs.next() {
            if let Some(held) = &first.held {
                let _ = held.recv();
            }
            let mut batch = vec![first];
            while let Some(more) = jobs.waiting() {
                batch.push(more);
            }
            let size = batch.len();
            for job in batch {
                let _ = job
                    .answer
                    .send(format!("job {} in a batch of {size}", job.number));
            }
        }
    }

    /// Jobs handed while one is held are taken together by `waiting`, and
    /// each answer reaches a task on the loop.
    #[tokio::test(flavor = "current_thread")]
    async fn hands_jobs_and_takes_answers() -> Result<(), Box<dyn Error>> {
        let (thread, _running) = start("batches", batches)?;
        let (release, held) = mpsc::channel();
        let mut held = Some(held);
        let mut answers = Vec::new();
        for number in 1..=3 {
            let (answer, answered) = oneshot::channel();
            thread.hand(Job {
                number,
                held: if number == 1 { held.take() } else { None },
                answer,
            })?;
            answers.push(answered);
        }
        drop(release);
        let mut answered = Vec::new();
        for answer in answers {
            answered.push(answer.await?);
        }
        assert_snapshot!(answered.join("\n"), @"
        job 1 in a batch of 3
        job 2 in a batch of 3
        job 3 in a batch of 3
        ");
        Ok(())
    }

    /// Once the strong sender is let go of, as [`run`](fn@crate::run) lets go
    /// of it, the thread finishes what it was handed and ends, though a
    /// [`JobThread`] is still held. That [`JobThread`] then refuses jobs.
    #[tokio::test(flavor = "current_thread")]
    async fn letting_go_ends_the_thread() -> Result<(), Box<dyn Error>> {
        let done = Arc::new(Mutex::new(Vec::new()));
        let finishing = Arc::clone(&done);
        let (thread, running) = start("finishing", move |jobs: Jobs<u32>| {
            for job in jobs {
                finishing
                    .lock()
                    .map(|mut done| done.push(format!("job {job}")))
                    .ok();
            }
            finishing
                .lock()
                .map(|mut done| done.push("ended".to_owned()))
                .ok();
        })?;
        for job in 1..=3 {
            thread.hand(job)?;
        }
        let Running { jobs, ended, .. } = running;
        drop(jobs);
        ended.await?;
        let finished = done.lock().map_err(|_| "a thread panicked")?.join(", ");
        let refused = match thread.hand(4) {
            Ok(()) => "taken".to_owned(),
            Err(error) => error.to_string(),
        };
        assert_snapshot!(format!("{finished}\nhanded after the end: {refused}"), @"
        job 1, job 2, job 3, ended
        handed after the end: the thread has ended, and takes no more jobs
        ");
        Ok(())
    }
}
