use std::{
    ffi::OsString,
    future::{poll_fn, Future},
    io, mem,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll, Waker},
};

use crate::Command;

#[derive(Debug)]
pub struct Client {
    state: Mutex<State>,
    cvar: Condvar,
}

#[derive(Debug)]
struct State {
    count: usize,
    wakers: Vec<Waker>,
}

#[derive(Debug)]
pub struct Acquired(());

impl Client {
    pub fn new(limit: usize) -> io::Result<Client> {
        Ok(Client {
            state: Mutex::new(State {
                count: limit,
                wakers: Vec::new(),
            }),
            cvar: Condvar::new(),
        })
    }

    pub unsafe fn open(_s: &[u8]) -> Option<Client> {
        None
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn acquire(&self) -> io::Result<Acquired> {
        let mut state = self
            .cvar
            .wait_while(self.state(), |state| state.count == 0)
            .unwrap_or_else(PoisonError::into_inner);
        state.count -= 1;
        Ok(Acquired(()))
    }

    /// Only pipes have flags to change.
    pub fn start_try_acquire(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn stop_try_acquire(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn shares_flags(&self) -> bool {
        false
    }

    pub fn try_acquire(&self) -> io::Result<Option<Acquired>> {
        let mut state = self.state();
        if state.count == 0 {
            Ok(None)
        } else {
            state.count -= 1;
            Ok(Some(Acquired(())))
        }
    }

    pub fn acquire_async(self: &Arc<Self>) -> impl Future<Output = io::Result<Acquired>> {
        let client = self.clone();
        poll_fn(move |cx| client.poll_acquire(cx))
    }

    fn poll_acquire(&self, cx: &mut Context<'_>) -> Poll<io::Result<Acquired>> {
        let mut state = self.state();

        if state.count == 0 {
            // `release` wakes and removes all wakers.
            if !state.wakers.iter().any(|w| w.will_wake(cx.waker())) {
                state.wakers.push(cx.waker().clone());
            }
            Poll::Pending
        } else {
            state.count -= 1;
            Poll::Ready(Ok(Acquired(())))
        }
    }

    pub fn release(&self, _data: Option<&Acquired>) -> io::Result<()> {
        let wakers = {
            let mut state = self.state();
            state.count += 1;
            mem::take(&mut state.wakers)
        };

        self.cvar.notify_one();

        // Wake up all async wakers, even if there might not be enough tokens
        // for everyone, to prevent any of them from being asleep forever: a
        // task might not want the token anymore. The others will add
        // themselves back again.
        wakers.into_iter().for_each(Waker::wake);

        Ok(())
    }

    pub fn configure<Cmd: Command>(&self, _cmd: &mut Cmd, _fifo_as_fds: bool) -> OsString {
        panic!(
            "On this platform there is no cross process jobserver support, \
             so Client::configure is not supported."
        );
    }

    pub fn available(&self) -> io::Result<usize> {
        Ok(self.state().count)
    }
}
