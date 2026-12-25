#![cfg(any(feature = "tokio", not(unix)))]

use std::future::Future;
use std::sync::{mpsc, Arc};
use std::task::{Context, Waker};
use std::thread;
use std::time::{Duration, Instant};

use jobslot::{Acquired, AsyncAcquireClient, Client, IntoTryAcquireClientError};

fn async_client(client: &Client) -> AsyncAcquireClient {
    let client = match client.clone().into_try_acquire_client() {
        Ok(client) | Err(IntoTryAcquireClientError::IncompatibleWithOlderMake(client)) => client,
        Err(err) => panic!("{}", err),
    };
    AsyncAcquireClient::new(client).unwrap()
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
    for client in [Client::new(8), Client::new_with_fifo(8)] {
        let client = client.unwrap();
        let async_client = Arc::new(async_client(&client));
        every_waiter_gets_a_token(client, vec![async_client; 8]).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_waiters_multi_thread() {
    let client = Client::new(8).unwrap();
    let async_client = Arc::new(async_client(&client));
    every_waiter_gets_a_token(client, vec![async_client; 8]).await;
}

#[tokio::test]
async fn many_async_clients_for_one_jobserver() {
    let client = Client::new(8).unwrap();
    let async_clients = (0..8).map(|_| Arc::new(async_client(&client))).collect();
    every_waiter_gets_a_token(client, async_clients).await;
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
    let client = Client::new(1).unwrap();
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
        // On Windows, a thread may have taken the token for the waiter, and it
        // releases it soon after.
        let start = Instant::now();
        while client.available().unwrap() != 1 {
            assert!(start.elapsed() < Duration::from_secs(10), "iteration {}", i);
            thread::yield_now();
        }
    }

    drop(token_tx);
    releaser.join().unwrap();
}

#[tokio::test]
async fn futures_are_send_and_sync() {
    fn check<T: Send + Sync>(_: T) {}

    let client = Client::new(1).unwrap();
    check(async_client(&client).acquire());
    check(async_client(&client).acquire_owned());
}
