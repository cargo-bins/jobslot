use std::{
    ffi::c_void,
    future::poll_fn,
    io, mem,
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
struct Wait<'a> {
    client: &'a Client,
    pool_wait: PTP_WAIT,
    /// `on_acquired` uses it, too.
    state: Arc<Mutex<State>>,
}

#[derive(Debug)]
enum State {
    Waiting(Waker),
    Acquired,
    /// The token was handed out.
    Done,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<'a> Wait<'a> {
    fn new(client: &'a Client) -> io::Result<Self> {
        let state = Arc::new(Mutex::new(State::Waiting(Waker::noop().clone())));

        // SAFETY: `state` and the semaphore live until `drop` is done.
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

        Ok(Self {
            client,
            pool_wait,
            state,
        })
    }

    fn poll_acquired(&self, cx: &mut Context<'_>) -> Poll<Acquired> {
        let mut state = lock(&self.state);

        if let State::Waiting(waker) = &mut *state {
            let old = mem::replace(waker, cx.waker().clone());
            // Dropping a waker can run any code, so don't hold the lock.
            drop(state);
            drop(old);
            Poll::Pending
        } else {
            *state = State::Done;
            Poll::Ready(Acquired::new(self.client, imp::Acquired))
        }
    }
}

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        // SAFETY: After this, the callback is done with `state`: if the pool
        // took a token already, it still runs, and this waits for it.
        unsafe {
            SetThreadpoolWait(self.pool_wait, ptr::null_mut(), ptr::null());
            WaitForThreadpoolWaitCallbacks(self.pool_wait, FALSE);
            CloseThreadpoolWait(self.pool_wait);
        }

        if let State::Acquired = *lock(&self.state) {
            let _ = self.client.release_raw();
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
    let old = mem::replace(&mut *lock(state), State::Acquired);

    // From here on, dropping `Wait` doesn't wait for this callback: waking can
    // run any code, even drop the future.
    unsafe { DisassociateCurrentThreadFromCallback(instance) };
    if let State::Waiting(waker) = old {
        waker.wake();
    }
}
