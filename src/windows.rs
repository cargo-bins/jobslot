use std::{
    ffi::{c_void, CStr, CString, OsString},
    future::Future,
    io,
    mem::{self, MaybeUninit},
    os::windows::io::{AsRawHandle, HandleOrNull, OwnedHandle},
    pin::Pin,
    ptr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll, Waker},
};

use windows_sys::Win32::{
    Foundation::{
        ERROR_ALREADY_EXISTS, FALSE, WAIT_ABANDONED, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    System::{
        Threading::{
            CloseThreadpoolWait, CreateSemaphoreA, CreateThreadpoolWait,
            DisassociateCurrentThreadFromCallback, ReleaseSemaphore, SetThreadpoolWait,
            WaitForSingleObject, WaitForThreadpoolWaitCallbacks, INFINITE, PTP_CALLBACK_INSTANCE,
            PTP_WAIT, SEMAPHORE_MODIFY_STATE, THREAD_SYNCHRONIZE as SYNCHRONIZE,
        },
        WindowsProgramming::OpenSemaphoreA,
    },
};

use crate::{random_u128, Command};

#[derive(Debug)]
pub struct Client {
    sem: OwnedHandle,
    name: Box<str>,
}

#[derive(Debug)]
pub struct Acquired;

impl Client {
    pub fn new(limit: usize) -> io::Result<Client> {
        let limit: i32 = limit.try_into().map_err(io::Error::other)?;

        // Note that `limit == 0` is a valid argument above but Windows
        // won't let us create a semaphore with 0 slots available to it. Get
        // `limit == 0` working by creating a semaphore instead with one
        // slot and then immediately acquire it (without ever releasing it
        // back).
        let create_limit: i32 = if limit == 0 { 1 } else { limit };

        let name = format!("__rust_jobslot_semaphore_{:x}", random_u128()?);
        let c_name = CString::new(name.as_str())?;

        let sem = create_semaphore(create_limit, &c_name)?;
        let client = Client {
            sem,
            name: name.into_boxed_str(),
        };
        if create_limit != limit {
            client.acquire()?;
        }
        Ok(client)
    }

    pub unsafe fn open(var: &[u8]) -> Option<Client> {
        let c_name = CString::new(var).ok()?;

        HandleOrNull::from_raw_handle(OpenSemaphoreA(
            SYNCHRONIZE | SEMAPHORE_MODIFY_STATE,
            FALSE,
            c_name.as_ptr().cast(),
        ))
        .try_into()
        .ok()
        .map(|sem| Client {
            sem,
            name: String::from_utf8_lossy(var).into(),
        })
    }

    pub fn acquire(&self) -> io::Result<Acquired> {
        self.acquire_inner(INFINITE).map(|res| {
            res.expect("With timeout set to infinite, WAIT_TIMEOUT should not be returned")
        })
    }

    /// * `timeout` - can be `INFINITE` or 0 or any other number.
    fn acquire_inner(&self, timeout: u32) -> io::Result<Option<Acquired>> {
        let r = unsafe { WaitForSingleObject(self.sem.as_raw_handle(), timeout) };

        match r {
            WAIT_OBJECT_0 => Ok(Some(Acquired)),
            WAIT_TIMEOUT => Ok(None),
            WAIT_FAILED => Err(io::Error::last_os_error()),
            // We believe this should be impossible for a semaphore, but still
            // check the error code just in case it happens.
            WAIT_ABANDONED => Err(io::Error::other(
                "Wait on jobserver semaphore returned WAIT_ABANDONED",
            )),
            ret => Err(io::Error::other(format!(
                "Unexpected return value `{:#x}` from WaitForSingleObject",
                ret
            ))),
        }
    }

    pub fn can_try_acquire(&self) -> bool {
        true
    }

    pub fn try_acquire(&self) -> io::Result<Option<Acquired>> {
        self.acquire_inner(0)
    }

    pub fn acquire_async(&self) -> AcquireFuture<'_> {
        AcquireFuture {
            client: self,
            wait: None,
        }
    }

    pub fn release(&self, _data: Option<&Acquired>) -> io::Result<()> {
        self.release_inner(None)
    }

    fn release_inner(&self, prev_count: Option<&mut MaybeUninit<i32>>) -> io::Result<()> {
        // SAFETY: ReleaseSemaphore will write to prev_count is it is Some
        // and release semaphore self.sem by 1.
        let r = unsafe {
            ReleaseSemaphore(
                self.sem.as_raw_handle(),
                1,
                prev_count
                    .map(MaybeUninit::as_mut_ptr)
                    .unwrap_or_else(ptr::null_mut),
            )
        };
        if r != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Returns the `MAKEFLAGS` value that tells children how to reach this
    /// jobserver: they open the semaphore by its name.
    pub fn configure<Cmd: Command>(&self, _cmd: &mut Cmd, _fifo_as_fds: bool) -> OsString {
        format!("-j --jobserver-fds={0} --jobserver-auth={0}", self.name).into()
    }

    pub fn available(&self) -> io::Result<usize> {
        // Can't read value of a semaphore on Windows, so
        // try to acquire without sleeping, since we can find out the
        // old value on release.
        if self.acquire_inner(0)?.is_some() {
            let mut prev = MaybeUninit::uninit();
            self.release_inner(Some(&mut prev))?;
            // SAFETY: release_inner has initialized it
            let prev: usize = unsafe { prev.assume_init() }.try_into().unwrap();
            Ok(prev + 1)
        } else {
            Ok(0)
        }
    }
}

/// Waits for the semaphore on the system's thread pool.
///
/// Dropping it either stops waiting or releases the token that it got.
#[derive(Debug)]
pub struct AcquireFuture<'a> {
    client: &'a Client,
    /// `None` if it isn't waiting.
    wait: Option<Wait>,
}

/// A wait of the thread pool, which takes at most one token.
#[derive(Debug)]
struct Wait {
    pool_wait: PTP_WAIT,
    /// `on_acquired` uses it, too.
    state: Arc<Mutex<State>>,
}

#[derive(Debug)]
enum State {
    Waiting(Waker),
    Acquired,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Wait {
    fn new(client: &Client, waker: Waker) -> io::Result<Self> {
        let state = Arc::new(Mutex::new(State::Waiting(waker)));

        // SAFETY: `state` and the semaphore live until `cancel` returns.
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
        unsafe { SetThreadpoolWait(pool_wait, client.sem.as_raw_handle(), ptr::null()) };

        Ok(Self { pool_wait, state })
    }

    /// Returns whether it took a token.
    fn cancel(self) -> bool {
        // SAFETY: After this, the callback is done with `state`: if the pool
        // took a token already, it still runs, and this waits for it.
        unsafe {
            SetThreadpoolWait(self.pool_wait, ptr::null_mut(), ptr::null());
            WaitForThreadpoolWaitCallbacks(self.pool_wait, FALSE);
            CloseThreadpoolWait(self.pool_wait);
        }
        matches!(*lock(&self.state), State::Acquired)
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

    // From here on `cancel` doesn't wait for this callback, since waking can
    // run any code, even drop the future.
    unsafe { DisassociateCurrentThreadFromCallback(instance) };
    if let State::Waiting(waker) = old {
        waker.wake();
    }
}

impl Future for AcquireFuture<'_> {
    type Output = io::Result<Acquired>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(wait) = &self.wait {
            let mut state = lock(&wait.state);
            if let State::Waiting(waker) = &mut *state {
                let old = mem::replace(waker, cx.waker().clone());
                // Dropping a waker can run any code, so don't hold the lock.
                drop(state);
                drop(old);
                return Poll::Pending;
            }
        } else {
            self.wait = Some(Wait::new(self.client, cx.waker().clone())?);
            return Poll::Pending;
        }

        self.wait.take().unwrap().cancel();
        Poll::Ready(Ok(Acquired))
    }
}

impl Drop for AcquireFuture<'_> {
    fn drop(&mut self) {
        if self.wait.take().is_some_and(Wait::cancel) {
            let _ = self.client.release(None);
        }
    }
}

fn create_semaphore(limit: i32, name: &CStr) -> io::Result<OwnedHandle> {
    let handle = unsafe {
        HandleOrNull::from_raw_handle(CreateSemaphoreA(
            ptr::null(),
            limit,
            limit,
            name.as_ptr().cast(),
        ))
    };
    let err = io::Error::last_os_error();

    match OwnedHandle::try_from(handle) {
        // If the name is taken, it returns a handle to the existing object.
        Ok(sem) if err.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) => Ok(sem),
        _ => Err(err),
    }
}

#[cfg(test)]
mod tmp_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn release_then_cancel() {
        let client = Client::new(1).unwrap();
        let (mut got, mut not) = (0u64, 0u64);
        for i in 0..400_000u64 {
            let token = client.acquire().unwrap();
            let wait = Wait::new(&client, Waker::noop().clone()).unwrap();
            // Let the wait start or not
            for _ in 0..(i % 7) * 100 {
                std::hint::spin_loop();
            }
            client.release(Some(&token)).unwrap();
            for _ in 0..(i % 11) * 30 {
                std::hint::spin_loop();
            }
            if wait.cancel() {
                got += 1;
                client.release(None).unwrap();
            } else {
                not += 1;
            }
            let start = Instant::now();
            while client.available().unwrap() != 1 {
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "LOST at {i}, got {got}, not {not}"
                );
            }
        }
        eprintln!("RESULT got {got}, not {not}, none lost");
    }
}
