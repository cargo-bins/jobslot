#[cfg(unix)]
use std::fs::File;
use std::{io, ops};

#[cfg(unix)]
use tokio::io::{unix::AsyncFd, Interest};

use crate::{Acquired, TryAcquireClient};

/// Extension of [`TryAcquireClient`] that supports async acquire.
///
/// Any number of tasks can wait for a token on the same `AsyncAcquireClient`,
/// and any number of `AsyncAcquireClient` can use the same jobserver.
#[derive(Debug)]
pub struct AsyncAcquireClient {
    /// A duplicate of the client's read fd, since an fd can be registered only
    /// once.
    #[cfg(unix)]
    read: AsyncFd<File>,
    #[cfg(windows)]
    waiters: std::sync::Arc<crate::imp::Waiters>,
    client: TryAcquireClient,
}

impl ops::Deref for AsyncAcquireClient {
    type Target = TryAcquireClient;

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
    pub fn new(client: TryAcquireClient) -> io::Result<Self> {
        Ok(Self {
            // SAFETY: `AsyncFd` owns the `File`, and nothing replaces it.
            #[cfg(unix)]
            read: unsafe {
                AsyncFd::register_with_interest(
                    client.0 .0.read_file().try_clone()?,
                    Interest::READABLE,
                )
            }?,
            #[cfg(windows)]
            waiters: crate::imp::Waiters::new(&client.0 .0)?,
            client,
        })
    }

    /// Deregisters and returns [`TryAcquireClient`]
    pub fn into_inner(self) -> TryAcquireClient {
        self.client
    }

    /// Async version of [`crate::Client::acquire`]
    ///
    /// It is cancel safe: dropping the future doesn't lose a token.
    ///
    /// On Windows, a future that waits can get a token even if nobody polls it.
    /// So don't keep one around without polling it: nobody else can use that
    /// token until the future is dropped.
    pub async fn acquire(&self) -> io::Result<Acquired> {
        if let Some(acquired) = self.try_acquire()? {
            return Ok(acquired);
        }

        #[cfg(unix)]
        loop {
            let mut ready_guard = self.read.readable().await?;

            if let Some(acquired) = self.try_acquire()? {
                break Ok(acquired);
            }
            ready_guard.clear_ready();
        }

        #[cfg(not(unix))]
        {
            #[cfg(windows)]
            let data = self.waiters.acquire().await?;
            #[cfg(not(windows))]
            let data = self.client.0 .0.acquire_async().await?;

            Ok(Acquired::new(&self.client, data))
        }
    }

    /// Async owned version of [`crate::Client::acquire`]
    pub async fn acquire_owned(self) -> io::Result<Acquired> {
        self.acquire().await
    }
}
