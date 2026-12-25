#[cfg(unix)]
use std::fs::File;
#[cfg(any(unix, windows))]
use std::sync::Arc;
use std::{io, ops};

#[cfg(unix)]
use tokio::io::{unix::AsyncFd, Interest};

#[cfg(any(unix, windows))]
use crate::waiters::Waiters;
#[cfg(unix)]
use crate::TryAcquireClient;
use crate::{Acquired, Client};

/// Extension of [`Client`] that supports async acquire.
///
/// Any number of tasks can wait for a token on the same `AsyncAcquireClient`,
/// and any number of `AsyncAcquireClient` can use the same jobserver.
///
/// On unix, it sets `O_NONBLOCK` like [`TryAcquireClient`](crate::TryAcquireClient),
/// but only if [`Client::into_try_acquire_client`] wouldn't refuse the client.
/// Otherwise, and on Windows, a thread waits for the jobserver while there are
/// tasks that wait for a token. So it never breaks make < 4.4, except for a
/// fifo passed as fds, see [`JobserverConfig::fifo_as_fds`].
///
/// [`JobserverConfig::fifo_as_fds`]: crate::JobserverConfig::fifo_as_fds
#[derive(Debug)]
pub struct AsyncAcquireClient {
    client: Client,
    #[cfg(any(unix, windows))]
    wait: Wait,
}

/// How to wait for a token
#[cfg(any(unix, windows))]
#[derive(Debug)]
enum Wait {
    /// The fd is a duplicate of the client's, since an fd can be registered
    /// only once.
    #[cfg(unix)]
    Readable(AsyncFd<File>, TryAcquireClient),
    Thread(Arc<Waiters>),
}

impl ops::Deref for AsyncAcquireClient {
    type Target = Client;

    fn deref(&self) -> &Self::Target {
        &self.client
    }
}

impl AsyncAcquireClient {
    /// Create async acquire client
    ///
    /// # Panics
    ///
    /// On unix, this panics if it isn't called in a tokio runtime that has io
    /// enabled.
    pub fn new(client: Client) -> io::Result<Self> {
        #[cfg(unix)]
        let wait = if client.0.shares_flags() {
            Wait::Thread(Waiters::new(&client.0)?)
        } else {
            let client = client.clone().set_nonblocking()?;
            let read = client.0 .0.read_file().try_clone()?;
            // SAFETY: `AsyncFd` owns the `File`, and nothing replaces it.
            let read = unsafe { AsyncFd::register_with_interest(read, Interest::READABLE) }?;
            Wait::Readable(read, client)
        };
        #[cfg(windows)]
        let wait = Wait::Thread(Waiters::new(&client.0)?);

        Ok(Self {
            client,
            #[cfg(any(unix, windows))]
            wait,
        })
    }

    /// Async version of [`Client::acquire`]
    ///
    /// It is cancel safe: dropping the future doesn't lose a token.
    ///
    /// If a thread waits for the jobserver, a future that waits can get a token
    /// even if nobody polls it. So don't keep one around without polling it:
    /// nobody else can use that token until the future is dropped.
    pub async fn acquire(&self) -> io::Result<Acquired> {
        #[cfg(any(unix, windows))]
        let data = match &self.wait {
            #[cfg(unix)]
            Wait::Readable(read, client) => {
                if let Some(acquired) = client.try_acquire()? {
                    return Ok(acquired);
                }

                loop {
                    let mut ready_guard = read.readable().await?;

                    if let Some(acquired) = client.try_acquire()? {
                        return Ok(acquired);
                    }
                    ready_guard.clear_ready();
                }
            }
            Wait::Thread(waiters) => {
                // On unix this could block, since the pipe isn't nonblocking.
                #[cfg(windows)]
                if let Some(data) = self.client.0.try_acquire()? {
                    return Ok(Acquired::new(&self.client, data));
                }

                waiters.acquire().await?
            }
        };
        #[cfg(not(any(unix, windows)))]
        let data = self.client.0.acquire_async().await?;

        Ok(Acquired::new(&self.client, data))
    }

    /// Async owned version of [`Client::acquire`]
    pub async fn acquire_owned(self) -> io::Result<Acquired> {
        self.acquire().await
    }
}

#[cfg(test)]
mod tests;
