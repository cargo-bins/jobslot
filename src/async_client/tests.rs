use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{mpsc, Arc, Mutex};
use std::task::{Context, Wake, Waker};
use std::thread;
use std::time::{Duration, Instant};

use super::AsyncAcquireClient;
use crate::{Acquired, Client};

/// On unix, every way to wait: Linux can read from a shared pipe without
/// blocking, but not from a shared fifo.
fn clients(limit: usize) -> Vec<Client> {
    vec![
        Client::new(limit).unwrap(),
        #[cfg(unix)]
        shared(limit, false),
        #[cfg(unix)]
        shared(limit, true),
    ]
}

#[cfg(unix)]
fn shared(limit: usize, fifo: bool) -> Client {
    Client::new_inner(crate::imp::Client::new_shared(limit, fifo).unwrap())
}

fn async_client(client: &Client) -> AsyncAcquireClient {
    AsyncAcquireClient::new(client.clone()).unwrap()
}

/// `n` tasks wait for `n` tokens that are released later, and hold them until
/// every task has one.
async fn every_waiter_gets_a_token(client: Client, async_clients: Vec<Arc<AsyncAcquireClient>>) {
    let tokens: Vec<_> = async_clients
        .iter()
        .map(|_| client.acquire().unwrap())
        .collect();

    let waiters: Vec<_> = async_clients
        .into_iter()
        .map(|client| tokio::spawn(async move { client.acquire().await.unwrap() }))
        .collect();

    // Let all tasks wait
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(tokens);

    let mut acquired: Vec<Acquired> = Vec::new();
    for waiter in waiters {
        acquired.push(
            tokio::time::timeout(Duration::from_secs(10), waiter)
                .await
                .expect("a waiter was never woken")
                .unwrap(),
        );
    }
    assert_eq!(client.available().unwrap(), 0);
}

#[tokio::test]
async fn many_waiters_on_one_async_client() {
    for client in clients(8) {
        let async_client = Arc::new(async_client(&client));
        every_waiter_gets_a_token(client, vec![async_client; 8]).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_waiters_multi_thread() {
    for client in clients(8) {
        let async_client = Arc::new(async_client(&client));
        every_waiter_gets_a_token(client, vec![async_client; 8]).await;
    }
}

#[tokio::test]
async fn many_async_clients_for_one_jobserver() {
    for client in clients(8) {
        let async_clients = (0..8).map(|_| Arc::new(async_client(&client))).collect();
        every_waiter_gets_a_token(client, async_clients).await;
    }
}

#[tokio::test]
async fn first_poll_takes_a_token_if_there_is_one() {
    let client = Client::new(1).unwrap();
    let async_client = async_client(&client);

    let mut cx = Context::from_waker(Waker::noop());
    let acquire = std::pin::pin!(async_client.acquire());
    assert!(acquire.poll(&mut cx).is_ready());
}

#[tokio::test]
async fn dropping_a_waiter_loses_no_token() {
    for client in clients(1) {
        check_dropping_a_waiter(client);
    }
}

fn check_dropping_a_waiter(client: Client) {
    let async_client = async_client(&client);

    // Releases tokens on another thread, so that it races with the drop.
    let (token_tx, token_rx) = mpsc::channel::<Acquired>();
    let (released_tx, released_rx) = mpsc::channel();
    let releaser = thread::spawn(move || {
        for token in token_rx {
            drop(token);
            released_tx.send(()).unwrap();
        }
    });

    for i in 0..5000 {
        let token = client.acquire().unwrap();

        let mut waiter = Box::pin(async_client.acquire());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(waiter.as_mut().poll(&mut cx).is_pending());

        token_tx.send(token).unwrap();
        // Hit different moments of the release
        for _ in 0..(i % 50) * 20 {
            std::hint::spin_loop();
        }
        drop(waiter);

        released_rx.recv().unwrap();
        // A thread may have taken the token for the waiter, and it
        // releases it soon after.
        let start = Instant::now();
        while client.available().unwrap() != 1 {
            assert!(start.elapsed() < Duration::from_secs(10), "iteration {}", i);
            thread::yield_now();
        }
    }

    drop(token_tx);
    releaser.join().unwrap();

    // Only `client` and `async_client` are left: no waiter leaks its state.
    let start = Instant::now();
    while Arc::strong_count(&client.0) != 2 {
        assert!(start.elapsed() < Duration::from_secs(10));
        thread::yield_now();
    }
}

/// Waking can run any code, and dropping the future there releases its token.
#[tokio::test]
async fn future_can_be_dropped_when_it_is_woken() {
    type Acquire = Pin<Box<dyn Future<Output = io::Result<Acquired>> + Send>>;
    struct DropOnWake {
        client: Client,
        acquire: Mutex<Option<Acquire>>,
        available: mpsc::Sender<usize>,
    }
    impl Wake for DropOnWake {
        fn wake(self: Arc<Self>) {
            let acquire = self.acquire.lock().unwrap().take();
            if let Some(acquire) = acquire {
                drop(acquire);
                self.available
                    .send(self.client.available().unwrap())
                    .unwrap();
            }
        }
    }

    for client in clients(1) {
        let token = client.acquire().unwrap();

        let (tx, rx) = mpsc::channel();
        let on_wake = Arc::new(DropOnWake {
            client: client.clone(),
            acquire: Mutex::new(None),
            available: tx,
        });
        let waker = Waker::from(on_wake.clone());
        let mut acquire: Acquire = Box::pin(async_client(&client).acquire_owned());
        let poll = acquire.as_mut().poll(&mut Context::from_waker(&waker));
        assert!(poll.is_pending());
        *on_wake.acquire.lock().unwrap() = Some(acquire);
        drop(token);

        let start = Instant::now();
        let available = loop {
            if let Ok(available) = rx.try_recv() {
                break available;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "{:?}", client);
            tokio::time::sleep(Duration::from_millis(1)).await;
        };
        assert_eq!(available, 1, "{:?}", client);
    }
}

/// A future that nobody polls keeps at most the token it got.
#[cfg(unix)]
#[tokio::test]
async fn unpolled_waiter_does_not_block_others() {
    for client in clients(2) {
        let async_client = async_client(&client);

        let mut unpolled = std::pin::pin!(async_client.acquire());
        let _ = unpolled
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()));

        tokio::time::timeout(Duration::from_secs(10), async_client.acquire())
            .await
            .expect("the other waiter blocks this one")
            .map(drop)
            .unwrap();
    }
}

/// Else the thread pool would wait for a closed semaphore.
#[cfg(windows)]
#[tokio::test]
async fn leaked_waiter_keeps_the_client() {
    let client = Client::new(1).unwrap();
    let _token = client.acquire().unwrap();
    let async_client = async_client(&client);

    let mut waiter = Box::pin(async_client.acquire());
    let mut cx = Context::from_waker(Waker::noop());
    assert!(waiter.as_mut().poll(&mut cx).is_pending());
    std::mem::forget(waiter);
    drop(async_client);

    // `client`, `_token` and the waiter
    assert_eq!(Arc::strong_count(&client.0), 3);
}

/// So dropping a future is enough to cancel it.
#[cfg(unix)]
#[tokio::test]
async fn waiting_starts_no_thread() {
    for client in clients(0) {
        let async_client = async_client(&client);
        let mut waiter = std::pin::pin!(async_client.acquire());
        tokio::time::timeout(Duration::from_millis(10), waiter.as_mut())
            .await
            .unwrap_err();

        // `client` and `async_client`, a thread would have a clone, too
        assert_eq!(Arc::strong_count(&client.0), 2);
    }
}

/// `O_NONBLOCK` would break make < 4.4 if it uses the same pipe.
#[cfg(unix)]
#[tokio::test]
async fn shared_fds_stay_blocking() {
    use std::os::unix::io::AsRawFd;

    for fifo in [false, true] {
        let client = shared(1, fifo);
        let async_client = async_client(&client);
        let is_nonblocking = || {
            let flags = unsafe { libc::fcntl(client.0.read_file().as_raw_fd(), libc::F_GETFL) };
            flags & libc::O_NONBLOCK != 0
        };

        let _token = async_client.acquire().await.unwrap();
        assert!(!is_nonblocking());

        match client.try_acquire() {
            Ok(acquired) => assert!(acquired.is_none()),
            Err(err) => assert_eq!(err.kind(), io::ErrorKind::Unsupported),
        }
        let waiter = async_client.acquire();
        tokio::time::timeout(Duration::from_millis(10), waiter)
            .await
            .unwrap_err();
        assert!(!is_nonblocking());
    }
}

#[tokio::test]
async fn futures_are_send_and_sync() {
    fn check<T: Send + Sync>(_: T) {}

    let client = Client::new(1).unwrap();
    check(async_client(&client).acquire());
    check(async_client(&client).acquire_owned());
}
