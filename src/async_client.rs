use std::{io, ops};

use crate::{imp, Acquired, Client};

/// Extension of [`Client`] that supports async acquire.
///
/// Any number of tasks can wait for a token on the same `AsyncAcquireClient`,
/// and any number of `AsyncAcquireClient` can use the same jobserver.
///
/// For a pipe that [`Client::try_acquire`] refuses, a thread waits for the
/// jobserver while there are tasks that wait for a token. On Windows, the
/// system's thread pool does.
#[derive(Debug)]
pub struct AsyncAcquireClient(imp::AsyncClient);

impl ops::Deref for AsyncAcquireClient {
    type Target = Client;

    fn deref(&self) -> &Self::Target {
        &self.0.client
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
        imp::AsyncClient::new(client).map(Self)
    }

    /// Async version of [`Client::acquire`]
    ///
    /// It is cancel safe: dropping the future doesn't lose a token.
    ///
    /// If a thread or thread pool waits for the jobserver, a future that waits
    /// can get a token or its turn to wait even if nobody polls it. So don't
    /// keep one around without polling it: it can block other tasks until it
    /// is dropped.
    pub async fn acquire(&self) -> io::Result<Acquired> {
        self.0.acquire().await
    }

    /// Async owned version of [`Client::acquire`]
    pub async fn acquire_owned(self) -> io::Result<Acquired> {
        self.acquire().await
    }
}

#[cfg(test)]
mod tests;
