use std::{
    fs::File,
    io::{self, PipeReader},
    sync::Arc,
    thread,
};

use tokio::{
    io::{unix::AsyncFd, Interest},
    sync::{oneshot, Mutex, OwnedMutexGuard},
};

use super::{poll, poll_readable};
use crate::{Acquired, Client};

#[derive(Debug)]
pub struct AsyncClient {
    pub client: Client,
    wait: Wait,
}

#[derive(Debug)]
enum Wait {
    /// The fd is a duplicate of the client's, since an fd can be registered
    /// only once.
    Readable(AsyncFd<File>),
    /// Reading can block, so a thread has to do it. The thread holds the lock:
    /// more threads would only compete for the same tokens.
    Thread(Arc<Mutex<()>>),
}

impl AsyncClient {
    pub fn new(client: Client) -> io::Result<Self> {
        let wait = if client.0.can_try_acquire() {
            let read = client.0.read_file().try_clone()?;
            // SAFETY: `AsyncFd` owns the `File`, and nothing replaces it.
            let read = unsafe { AsyncFd::register_with_interest(read, Interest::READABLE) }?;
            Wait::Readable(read)
        } else {
            Wait::Thread(Arc::default())
        };

        Ok(Self { client, wait })
    }

    pub async fn acquire(&self) -> io::Result<Acquired> {
        let read = match &self.wait {
            Wait::Readable(read) => read,
            Wait::Thread(turn) => {
                let turn = turn.clone().lock_owned().await;
                return acquire_in_thread(self.client.clone(), turn).await;
            }
        };

        if let Some(acquired) = self.client.try_acquire()? {
            return Ok(acquired);
        }

        read.async_io(Interest::READABLE, |_| {
            self.client
                .try_acquire()?
                .ok_or_else(|| io::ErrorKind::WouldBlock.into())
        })
        .await
    }
}

async fn acquire_in_thread(client: Client, turn: OwnedMutexGuard<()>) -> io::Result<Acquired> {
    let (tx, rx) = oneshot::channel();
    // If this future is dropped, that closes `_cancel`, which stops the thread.
    let (cancelled, _cancel) = io::pipe()?;

    thread::Builder::new()
        .name("jobslot-acquire".into())
        .spawn(move || {
            let _turn = turn;
            if let Some(result) = acquire_unless(&client, &cancelled).transpose() {
                // If the future is gone, this drops the token, so releases it.
                let _ = tx.send(result);
            }
        })?;

    rx.await.expect("the thread only stops early if cancelled")
}

/// Returns `None` if `cancelled` is closed first.
///
/// If another process takes the token just before this can, it doesn't notice
/// `cancelled` until there is another token.
fn acquire_unless(client: &Client, cancelled: &PipeReader) -> io::Result<Option<Acquired>> {
    let mut fds = [
        poll_readable(cancelled),
        poll_readable(client.0.read_file()),
    ];
    poll(&mut fds)?;

    if fds[0].revents != 0 {
        Ok(None)
    } else {
        client.acquire().map(Some)
    }
}
