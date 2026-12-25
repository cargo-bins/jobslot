use std::{
    future::poll_fn,
    io,
    task::{Context, Poll},
};

use crate::{imp, Acquired, Client};

#[derive(Debug)]
pub struct AsyncClient {
    pub client: Client,
}

impl AsyncClient {
    pub fn new(client: Client) -> io::Result<Self> {
        Ok(Self { client })
    }

    pub async fn acquire(&self) -> io::Result<Acquired> {
        let data = poll_fn(|cx| self.poll_acquire(cx)).await;
        Ok(Acquired::new(&self.client, data))
    }

    fn poll_acquire(&self, cx: &mut Context<'_>) -> Poll<imp::Acquired> {
        let mut state = self.client.0.state();

        if state.count == 0 {
            // `release` wakes and removes all wakers.
            if !state.wakers.iter().any(|w| w.will_wake(cx.waker())) {
                state.wakers.push(cx.waker().clone());
            }
            Poll::Pending
        } else {
            state.count -= 1;
            Poll::Ready(imp::Acquired(()))
        }
    }
}
