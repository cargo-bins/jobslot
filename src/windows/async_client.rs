use std::{
    ffi::c_void,
    future::poll_fn,
    io,
    os::windows::io::AsRawHandle,
    ptr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll, Waker},
};

use windows_sys::Win32::{
    Foundation::FALSE,
    System::Threading::{
        CloseThreadpoolWait, CreateThreadpoolWait, DisassociateCurrentThreadFromCallback,
        SetThreadpoolWait, WaitForThreadpoolWaitCallbacks, PTP_CALLBACK_INSTANCE, PTP_WAIT,
    },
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
        if let Some(acquired) = self.client.try_acquire()? {
            return Ok(acquired);
        }

        let wait = Wait::new(&self.client)?;
        Ok(poll_fn(|cx| wait.poll_acquired(cx)).await)
    }
}

/// A wait for the semaphore on the system's thread pool. It takes at most one
/// token.
///
/// If it is cancelled just when it took one, Windows still runs the callback.
/// Wine 9 doesn't, so the token is lost there.
#[derive(Debug)]
struct Wait {
    pool_wait: PTP_WAIT,
    /// `on_acquired` uses it, too.
    state: Arc<Mutex<State>>,
}

#[derive(Debug)]
struct State {
    /// Keeps the semaphore open while the pool waits for it, even if the future
    /// is leaked.
    client: Client,
    waker: Option<Waker>,
    /// If nobody takes it, dropping it releases the token.
    acquired: Option<Acquired>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Wait {
    fn new(client: &Client) -> io::Result<Self> {
        let state = Arc::new(Mutex::new(State {
            client: client.clone(),
            waker: None,
            acquired: None,
        }));

        // SAFETY: `state`, which owns the semaphore, lives until `drop` is
        // done, or forever if `Wait` is leaked.
        let pool_wait = unsafe {
            CreateThreadpoolWait(
                Some(on_acquired),
                Arc::as_ptr(&state) as *mut _,
                ptr::null(),
            )
        };
        if pool_wait == 0 {
            return Err(io::Error::last_os_error());
        }
        unsafe { SetThreadpoolWait(pool_wait, client.0.sem.as_raw_handle(), ptr::null()) };

        Ok(Self { pool_wait, state })
    }

    fn poll_acquired(&self, cx: &mut Context<'_>) -> Poll<Acquired> {
        let mut state = lock(&self.state);

        if let Some(acquired) = state.acquired.take() {
            return Poll::Ready(acquired);
        }
        // Only this future and `on_acquired` use the lock, so it is fine to
        // drop the old waker while holding it.
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        // SAFETY: After this, the callback is done with `state`: if the pool
        // took a token already, it still runs, and this waits for it.
        unsafe {
            SetThreadpoolWait(self.pool_wait, ptr::null_mut(), ptr::null());
            WaitForThreadpoolWaitCallbacks(self.pool_wait, FALSE);
            CloseThreadpoolWait(self.pool_wait);
        }
    }
}

/// The thread pool took a token from the semaphore.
unsafe extern "system" fn on_acquired(
    instance: PTP_CALLBACK_INSTANCE,
    state: *mut c_void,
    _wait: PTP_WAIT,
    _result: u32,
) {
    // SAFETY: `Wait` keeps it alive until this calls
    // `DisassociateCurrentThreadFromCallback`.
    let state = unsafe { &*(state as *const Mutex<State>) };
    let waker = {
        let mut state = lock(state);
        state.acquired = Some(Acquired::new(&state.client, imp::Acquired));
        state.waker.take()
    };

    // From here on, dropping `Wait` doesn't wait for this callback: waking can
    // run any code, even drop the future.
    unsafe { DisassociateCurrentThreadFromCallback(instance) };
    if let Some(waker) = waker {
        waker.wake();
    }
}

#[cfg(test)]
mod tmp_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn release_then_cancel() {
        let client = Client::new(1).unwrap();
        let mut got = 0u64;
        for i in 0..400_000u64 {
            let token = client.acquire().unwrap();
            let wait = Wait::new(&client).unwrap();
            for _ in 0..(i % 7) * 100 {
                std::hint::spin_loop();
            }
            drop(token);
            for _ in 0..(i % 11) * 30 {
                std::hint::spin_loop();
            }
            got += lock(&wait.state).acquired.is_some() as u64;
            drop(wait);
            let start = Instant::now();
            while client.available().unwrap() != 1 {
                assert!(start.elapsed() < Duration::from_secs(5), "LOST at {i}");
            }
        }
        eprintln!("RESULT callback ran before the drop: {got}, none lost");
    }
}
