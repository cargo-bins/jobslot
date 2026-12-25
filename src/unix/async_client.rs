<<<<<<< HEAD
use std::{
    fs::File,
    io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    sync::Arc,
    thread,
};
=======
use std::{fs::File, io, sync::Arc, thread};
>>>>>>> claude/macos-cancel-read

use tokio::{
    io::{unix::AsyncFd, Interest},
    sync::{oneshot, Mutex, OwnedMutexGuard},
};

<<<<<<< HEAD
use super::poll_readable;
use crate::{imp, Acquired, Client};
=======
use super::{cancellable_read::CancellableRead, poll_readable};
use crate::{Acquired, Client};
>>>>>>> claude/macos-cancel-read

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
        match self.client.try_acquire().transpose() {
            None => self.wait_until_ready(|| self.client.try_acquire()).await,
            Some(Err(err)) if err.kind() == io::ErrorKind::Unsupported => {
                self.acquire_in_thread().await
            }
            Some(result) => result,
        }
    }

    async fn acquire_in_thread(&self) -> io::Result<Acquired> {
        let is_readable = || poll_readable(self.read.get_ref(), 0);
        loop {
            self.wait_until_ready(|| Ok(is_readable()?.then_some(())))
                .await?;

            let turn = self.turn.clone().lock_owned().await;
            // The previous thread may have taken the token.
            if is_readable()? {
                if let Some(acquired) = self.read_in_thread(turn).await? {
                    return Ok(acquired);
                }
            }
        }
    }

    /// If another process takes the token first, reading blocks until there is
    /// another one, so a thread has to do it.
    ///
    /// Returns `None` if the read ends without a token.
    async fn read_in_thread(&self, turn: OwnedMutexGuard<()>) -> io::Result<Option<Acquired>> {
        let client = self.client.clone();
<<<<<<< HEAD
        let read = Arc::new(self.read.get_ref().try_clone()?);
        let _end_read = EndReadOnDrop(read.clone());
=======
        let read = Arc::new(CancellableRead::new(self.read.get_ref())?);
        let _cancel_read = CancelOnDrop(read.clone());
>>>>>>> claude/macos-cancel-read

        let (tx, rx) = oneshot::channel();
        thread::Builder::new()
            .name("jobslot-acquire".into())
            .spawn(move || {
                let _turn = turn;
<<<<<<< HEAD
                if tx.is_closed() {
                    return;
                }

                let result = match imp::Client::acquire_allow_interrupts(&read) {
=======
                let result = match read.acquire() {
>>>>>>> claude/macos-cancel-read
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => Ok(None),
                    result => result,
                };
                // If the future is gone, this drops the token, so releases it.
                let _ = tx.send(result.map(|data| Some(Acquired::new(&client, data?))));
            })?;

<<<<<<< HEAD
        rx.await
            .expect("the thread only stops early if this is dropped")
=======
        rx.await.expect("the thread always sends a result")
>>>>>>> claude/macos-cancel-read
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

<<<<<<< HEAD
/// Ends a blocked read of this fd, which must be a duplicate that nothing else
/// uses.
///
/// Replacing the fd of an anonymous pipe ends reads of it on macOS >= 10.15:
/// they return 0, or a token if they got one. A read that starts later gets EOF
/// from `/dev/null`.
///
/// For a fifo, and for a pipe on older versions, `dup2` would wait for the read
/// instead. aarch64 has no older versions. Elsewhere, the read ends once there
/// is a token.
struct EndReadOnDrop(Arc<File>);

const CAN_END_READ: bool = cfg!(all(target_os = "macos", target_arch = "aarch64"));

impl Drop for EndReadOnDrop {
    fn drop(&mut self) {
        // Unlike a fifo, a pipe isn't on a device.
        if !CAN_END_READ || !self.0.metadata().is_ok_and(|metadata| metadata.dev() == 0) {
            return;
        }
        if let Ok(null) = File::open("/dev/null") {
            // SAFETY: `self.0` keeps the fd open, and it stays a valid file.
            unsafe { libc::dup2(null.as_raw_fd(), self.0.as_raw_fd()) };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::*;

    /// As if another process took the token before the thread could
    #[tokio::test]
    async fn dropping_a_blocked_read() {
        for fifo in [false, true] {
            let client = imp::Client::new_shared(0, fifo).unwrap();
            let async_client = AsyncClient::new(Client::new_inner(client)).unwrap();
            let turn = || {
                timeout(
                    Duration::from_secs(10),
                    async_client.turn.clone().lock_owned(),
                )
            };

            let read = async_client.read_in_thread(turn().await.unwrap());
            // This would hang if `drop` waited for the read.
            timeout(Duration::from_millis(50), read).await.unwrap_err();

            if CAN_END_READ && !fifo {
                turn().await.expect("the read didn't end");
            }

            // The pipe still works, and the thread doesn't keep the token.
            async_client.client.release_raw().unwrap();
            let _token = timeout(Duration::from_secs(10), async_client.acquire())
                .await
                .expect("the token is lost")
                .unwrap();
        }
    }
}
=======
struct CancelOnDrop(Arc<CancellableRead>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::*;
    use crate::imp;

    /// As if another process took the token before the thread could
    #[tokio::test]
    async fn dropping_a_blocked_read() {
        for fifo in [false, true] {
            let client = imp::Client::new_shared(0, fifo).unwrap();
            let can_cancel = CancellableRead::new(client.read_file())
                .unwrap()
                .can_cancel();
            let async_client = AsyncClient::new(Client::new_inner(client)).unwrap();
            let turn = || {
                timeout(
                    Duration::from_secs(10),
                    async_client.turn.clone().lock_owned(),
                )
            };

            let read = async_client.read_in_thread(turn().await.unwrap());
            // This would hang if `drop` waited for the read.
            timeout(Duration::from_millis(50), read).await.unwrap_err();

            if can_cancel {
                turn().await.expect("the read didn't end");
            }

            // The pipe still works, and the thread doesn't keep the token.
            async_client.client.release_raw().unwrap();
            let _token = timeout(Duration::from_secs(10), async_client.acquire())
                .await
                .expect("the token is lost")
                .unwrap();
        }
    }
}
>>>>>>> claude/macos-cancel-read
