use std::{
    future::Future,
    io, mem,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll, Waker},
    thread,
};

use crate::imp::{Acquired, Client, Recheck};

/// The futures that wait for a token.
///
/// While there are any, a thread waits for the jobserver for them.
///
/// On Windows, `RegisterWaitForSingleObject` would do without a thread, but its
/// docs don't say what happens to the token if a wait is cancelled just when it
/// took one. On Wine, the token is lost.
#[derive(Debug)]
pub struct Waiters {
    client: Arc<Client>,
    /// Makes the thread check whether it is still needed.
    recheck: Recheck,
    queue: Mutex<Queue>,
}

#[derive(Debug, Default)]
struct Queue {
    waiters: Vec<Waiter>,
    next_id: u64,
    has_thread: bool,
}

#[derive(Debug)]
struct Waiter {
    id: u64,
    waker: Waker,
    /// What the thread got for this waiter.
    result: Option<io::Result<Acquired>>,
}

impl Queue {
    fn next_waiting(&mut self) -> Option<&mut Waiter> {
        self.waiters.iter_mut().find(|w| w.result.is_none())
    }

    fn index_of(&self, id: u64) -> usize {
        self.waiters.iter().position(|w| w.id == id).unwrap()
    }
}

impl Waiters {
    pub fn new(client: &Arc<Client>) -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            client: client.clone(),
            recheck: Recheck::new()?,
            queue: Mutex::default(),
        }))
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn acquire(self: &Arc<Self>) -> AcquireFuture<'_> {
        AcquireFuture {
            waiters: self,
            id: None,
        }
    }

    fn add(self: &Arc<Self>, waker: Waker) -> io::Result<u64> {
        let mut queue = self.queue();

        if !queue.has_thread {
            let waiters = self.clone();
            thread::Builder::new()
                .name("jobslot-acquire".into())
                .spawn(move || waiters.serve())?;
            queue.has_thread = true;
        }

        let id = queue.next_id;
        queue.next_id += 1;
        queue.waiters.push(Waiter {
            id,
            waker,
            result: None,
        });
        Ok(id)
    }

    /// Waits for tokens until nobody needs one anymore.
    fn serve(&self) {
        loop {
            {
                let mut queue = self.queue();
                if queue.next_waiting().is_none() {
                    queue.has_thread = false;
                    return;
                }
            }

            let Some(result) = self.client.acquire_or_recheck(&self.recheck).transpose() else {
                continue;
            };

            let mut queue = self.queue();
            if let Some(waiter) = queue.next_waiting() {
                waiter.result = Some(result);
                let waker = waiter.waker.clone();
                drop(queue);
                waker.wake();
            } else if let Ok(acquired) = result {
                let _ = self.client.release(Some(&acquired));
            }
        }
    }
}

/// Dropping it either stops waiting or releases the token that it got.
#[derive(Debug)]
pub struct AcquireFuture<'a> {
    waiters: &'a Arc<Waiters>,
    /// `None` if it isn't waiting.
    id: Option<u64>,
}

impl Future for AcquireFuture<'_> {
    type Output = io::Result<Acquired>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(id) = self.id {
            let mut queue = self.waiters.queue();
            let index = queue.index_of(id);

            if queue.waiters[index].result.is_none() {
                let old = mem::replace(&mut queue.waiters[index].waker, cx.waker().clone());
                // Dropping a waker can run any code, so don't hold the lock.
                drop(queue);
                drop(old);
                return Poll::Pending;
            }

            let waiter = queue.waiters.remove(index);
            drop(queue);
            self.id = None;
            return Poll::Ready(waiter.result.unwrap());
        }

        self.id = Some(self.waiters.add(cx.waker().clone())?);
        Poll::Pending
    }
}

impl Drop for AcquireFuture<'_> {
    fn drop(&mut self) {
        let Some(id) = self.id else {
            return;
        };

        let mut queue = self.waiters.queue();
        let index = queue.index_of(id);
        let waiter = queue.waiters.remove(index);
        let is_last = queue.next_waiting().is_none();
        drop(queue);

        if let Some(Ok(acquired)) = waiter.result {
            let _ = self.waiters.client.release(Some(&acquired));
        } else if is_last {
            self.waiters.recheck.signal();
        }
    }
}
