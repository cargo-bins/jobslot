use std::{
    ffi::c_void,
    future::poll_fn,
    io,
    os::windows::io::AsRawHandle,
    ptr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll, Waker},
};

use windows_sys::Win32::System::Threading::{
    CloseThreadpoolWait, CreateThreadpoolWait, SetThreadpoolWait, SetThreadpoolWaitEx,
    PTP_CALLBACK_INSTANCE, PTP_WAIT,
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
/// Wine 11 has no `SetThreadpoolWaitEx`, so dropping this crashes there.
#[derive(Debug)]
struct Wait {
    pool_wait: PTP_WAIT,
    /// `on_acquired` has a reference of its own, since it may run after this is
    /// dropped.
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

        let callback_state = Arc::into_raw(state.clone());
        // SAFETY: `callback_state` owns the semaphore, too.
        unsafe {
            let pool_wait = CreateThreadpoolWait(
                Some(on_acquired),
                callback_state.cast_mut().cast(),
                ptr::null(),
            );
            if pool_wait == 0 {
                let err = io::Error::last_os_error();
                drop(Arc::from_raw(callback_state));
                return Err(err);
            }
            SetThreadpoolWait(pool_wait, client.0.sem.as_raw_handle(), ptr::null());

            Ok(Self { pool_wait, state })
        }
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

/// This never waits for the callback.
impl Drop for Wait {
    fn drop(&mut self) {
        unsafe {
            let is_cancelled = SetThreadpoolWaitEx(
                self.pool_wait,
                ptr::null_mut(),
                ptr::null(),
                ptr::null_mut(),
            );
            if is_cancelled != 0 {
                // SAFETY: The callback never runs, so this has to drop its
                // reference.
                drop(Arc::from_raw(Arc::as_ptr(&self.state)));
            }
            // Else the pool took a token, and the callback has run or still
            // does. Then the last reference to `state` releases the token.

            if is_cancelled == 0 { LATE.fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
            CloseThreadpoolWait(self.pool_wait);
        }
    }
}

/// The thread pool took a token from the semaphore.
unsafe extern "system" fn on_acquired(
    _instance: PTP_CALLBACK_INSTANCE,
    state: *mut c_void,
    _wait: PTP_WAIT,
    _result: u32,
) {
    // SAFETY: It is from `Arc::into_raw`, and this runs at most once.
    let state = unsafe { Arc::from_raw(state.cast_const().cast::<Mutex<State>>()) };
    let waker = {
        let mut state = lock(&state);
        state.acquired = Some(Acquired::new(&state.client, imp::Acquired));
        state.waker.take()
    };

    if let Some(waker) = waker {
        waker.wake();
    }
}

static LATE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
mod tmp {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn tmp_stress() {
        let client = Client::new(1).unwrap();
        let late_before = LATE.load(std::sync::atomic::Ordering::Relaxed);
        let (mut ready, mut max) = (0, Duration::ZERO);
        let rounds = 400_000;
        for i in 0..rounds {
            let token = client.acquire().unwrap();
            let wait = Wait::new(&client).unwrap();
            for _ in 0..i % 7 * 100 {
                std::hint::spin_loop();
            }
            drop(token);
            for _ in 0..i % 100 * 5 {
                std::hint::spin_loop();
            }
            if i % 3 == 0 {
                let mut cx = Context::from_waker(Waker::noop());
                ready += usize::from(wait.poll_acquired(&mut cx).is_ready());
            }
            let start = Instant::now();
            drop(wait);
            max = max.max(start.elapsed());
            while client.available().unwrap() != 1 {
                assert!(start.elapsed() < Duration::from_secs(10), "lost in round {i}");
                std::thread::yield_now();
            }
        }
        let start = Instant::now();
        while Arc::strong_count(&client.0) != 1 {
            assert!(start.elapsed() < Duration::from_secs(10), "leak");
            std::thread::yield_now();
        }
        let late = LATE.load(std::sync::atomic::Ordering::Relaxed) - late_before;
        println!("RESULT ok: {rounds} rounds, {late} after the pool took the token, {ready} ready, longest drop {max:?}");
    }
}
