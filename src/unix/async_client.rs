use std::{fs::File, io, sync::Arc, thread};

use tokio::{
    io::{unix::AsyncFd, Interest},
    sync::{oneshot, Mutex},
};

use super::poll_readable;
use crate::{Acquired, Client};

#[derive(Debug)]
pub struct AsyncClient {
    pub client: Client,
    /// The fd is a duplicate of the client's, since an fd can be registered
    /// only once.
    read: AsyncFd<File>,
    /// Held by the thread of `acquire_in_thread`: more threads would only
    /// compete for the same tokens.
    turn: Arc<Mutex<()>>,
}

impl AsyncClient {
    pub fn new(client: Client) -> io::Result<Self> {
        let read = client.0.read_file().try_clone()?;
        // SAFETY: `AsyncFd` owns the `File`, and nothing replaces it.
        let read = unsafe { AsyncFd::register_with_interest(read, Interest::READABLE) }?;

        Ok(Self {
            client,
            read,
            turn: Arc::default(),
        })
    }

    pub async fn acquire(&self) -> io::Result<Acquired> {
        match self.client.try_acquire() {
            Ok(Some(acquired)) => return Ok(acquired),
            Ok(None) => (),
            Err(err) if err.kind() == io::ErrorKind::Unsupported => {
                return self.acquire_in_thread().await
            }
            Err(err) => return Err(err),
        }

        self.wait_until_ready(|| self.client.try_acquire()).await
    }

    /// If another process takes the token first, reading blocks until there is
    /// another one, so a thread has to do it.
    async fn acquire_in_thread(&self) -> io::Result<Acquired> {
        let is_readable = || poll_readable(self.read.get_ref(), 0);
        let turn = loop {
            self.wait_until_ready(|| Ok(is_readable()?.then_some(())))
                .await?;

            let turn = self.turn.clone().lock_owned().await;
            // The previous thread may have taken the token.
            if is_readable()? {
                break turn;
            }
        };

        let client = self.client.clone();
        let (tx, rx) = oneshot::channel();
        thread::Builder::new()
            .name("jobslot-acquire".into())
            .spawn(move || {
                let _turn = turn;
                // If the future is gone, this drops the token, so releases it.
                let _ = tx.send(client.acquire());
            })?;

        rx.await.expect("the thread always sends")
    }

    /// Waits until `f` returns `Some`.
    async fn wait_until_ready<T>(&self, f: impl Fn() -> io::Result<Option<T>>) -> io::Result<T> {
        self.read
            .async_io(Interest::READABLE, |_| {
                f()?.ok_or_else(|| io::ErrorKind::WouldBlock.into())
            })
            .await
    }
}
