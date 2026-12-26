//! The items one end of a `Sync` stream has yet to send. An end queues items
//! that name what changed, such as a pod by its id, and builds each item's
//! message from its latest records when it sends it. An item that does not
//! coalesce, such as a removal, keeps its place among the others. Any other is
//! not queued again while it is queued after the last of those, so a reader
//! that falls behind is sent few of a thing's changes, and each as the thing
//! then stands.

use std::{
    collections::{HashSet, VecDeque},
    hash::Hash,
    sync::{Mutex, MutexGuard, PoisonError},
};

use tokio::sync::Notify;
use tonic::Status;

/// An item of an [`Outbox`].
pub trait Item: Clone + Eq + Hash {
    /// Whether the item stands for the latest state of what it names, so
    /// that one queued already says all it would.
    fn coalesces(&self) -> bool;
}

/// The items one end of a stream has yet to send.
pub struct Outbox<I> {
    queue: Mutex<Queue<I>>,
    ready: Notify,
}

struct Queue<I> {
    items: VecDeque<I>,
    /// The items queued after the last one that does not coalesce, so that a
    /// long list is queued without comparing each item with every other.
    coalescing: HashSet<I>,
    /// How many of `items` do not coalesce.
    fixed: usize,
    closed: bool,
    /// The error that ends the stream in place of what it has yet to send.
    failure: Option<Status>,
}

impl<I: Item> Outbox<I> {
    pub fn new() -> Self {
        Self {
            queue: Mutex::new(Queue {
                items: VecDeque::new(),
                coalescing: HashSet::new(),
                fixed: 0,
                closed: false,
                failure: None,
            }),
            ready: Notify::new(),
        }
    }

    /// Queues `item`, unless an equal item that coalesces is queued after the
    /// last item that does not.
    pub fn push(&self, item: I) {
        let mut queue = self.lock();
        if !item.coalesces() {
            queue.fixed += 1;
            queue.coalescing.clear();
            queue.items.push_back(item);
        } else if queue.coalescing.insert(item.clone()) {
            queue.items.push_back(item);
        }
        drop(queue);
        self.ready.notify_one();
    }

    /// How many items are queued.
    pub(crate) fn len(&self) -> usize {
        self.lock().items.len()
    }

    /// Ends the stream once what is queued is sent.
    pub fn close(&self) {
        self.lock().closed = true;
        self.ready.notify_one();
    }

    /// Ends the stream with `failure`, and sends nothing more.
    pub fn fail(&self, failure: Status) {
        let mut queue = self.lock();
        queue.closed = true;
        queue.failure = Some(failure);
        drop(queue);
        self.ready.notify_one();
    }

    /// The next item to send, once there is one, or the failure that ends
    /// the stream. It is none once the outbox is closed and empty.
    pub async fn next(&self) -> Option<Result<I, Status>> {
        loop {
            let ready = self.ready.notified();
            {
                let mut queue = self.lock();
                if let Some(failure) = queue.failure.take() {
                    return Some(Err(failure));
                }
                if let Some(item) = queue.items.pop_front() {
                    if !item.coalesces() {
                        queue.fixed -= 1;
                    } else if queue.fixed == 0 {
                        queue.coalescing.remove(&item);
                    }
                    return Some(Ok(item));
                }
                if queue.closed {
                    return None;
                }
            }
            ready.await;
        }
    }

    fn lock(&self) -> MutexGuard<'_, Queue<I>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<I: Item> Default for Outbox<I> {
    fn default() -> Self {
        Self::new()
    }
}
