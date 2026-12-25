use std::{
    ffi::{CStr, CString, OsString},
    future::Future,
    io,
    mem::{self, MaybeUninit},
    os::windows::io::{AsRawHandle, HandleOrNull, OwnedHandle},
    pin::Pin,
    ptr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll, Waker},
    thread,
};

use windows_sys::Win32::{
    Foundation::{
        ERROR_ALREADY_EXISTS, FALSE, WAIT_ABANDONED, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    System::{
        Threading::{
            CreateEventA, CreateSemaphoreA, ReleaseSemaphore, SetEvent, WaitForMultipleObjects,
            WaitForSingleObject, INFINITE, SEMAPHORE_MODIFY_STATE,
            THREAD_SYNCHRONIZE as SYNCHRONIZE,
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
        self.acquire_inner(0)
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

/// The futures that wait for a token.
///
/// While there are any, a thread waits for the semaphore for them.
///
/// `RegisterWaitForSingleObject` would do without a thread, but its docs don't
/// say what happens to the token if a wait is cancelled just when it took one.
/// On Wine, the token is lost.
#[derive(Debug)]
pub struct Waiters {
    client: Arc<Client>,
    /// An event that makes the thread check whether it is still needed.
    recheck: OwnedHandle,
    queue: Mutex<Queue>,
}

#[derive(Debug, Default)]
struct Queue {
    waiters: Vec<Waiter>,
    next_id: u64,
    has_thread: bool,
}

#[derive(Debug)]
struct Waiter {
    id: u64,
    waker: Waker,
    /// What the thread got for this waiter.
    result: Option<io::Result<Acquired>>,
}

impl Queue {
    fn next_waiting(&mut self) -> Option<&mut Waiter> {
        self.waiters.iter_mut().find(|w| w.result.is_none())
    }

    fn index_of(&self, id: u64) -> usize {
        self.waiters.iter().position(|w| w.id == id).unwrap()
    }
}

impl Waiters {
    pub fn new(client: &Arc<Client>) -> io::Result<Arc<Self>> {
        // An auto-reset event without a name
        let recheck = unsafe {
            HandleOrNull::from_raw_handle(CreateEventA(ptr::null(), FALSE, FALSE, ptr::null()))
        }
        .try_into()
        .map_err(|_| io::Error::last_os_error())?;

        Ok(Arc::new(Self {
            client: client.clone(),
            recheck,
            queue: Mutex::default(),
        }))
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn acquire(self: &Arc<Self>) -> AcquireFuture<'_> {
        AcquireFuture {
            waiters: self,
            id: None,
        }
    }

    fn add(self: &Arc<Self>, waker: Waker) -> io::Result<u64> {
        let mut queue = self.queue();

        if !queue.has_thread {
            let waiters = self.clone();
            thread::Builder::new()
                .name("jobslot-acquire".into())
                .spawn(move || waiters.serve())?;
            queue.has_thread = true;
        }

        let id = queue.next_id;
        queue.next_id += 1;
        queue.waiters.push(Waiter {
            id,
            waker,
            result: None,
        });
        Ok(id)
    }

    /// Waits for tokens until nobody needs one anymore.
    fn serve(&self) {
        loop {
            {
                let mut queue = self.queue();
                if queue.next_waiting().is_none() {
                    queue.has_thread = false;
                    return;
                }
            }

            let Some(result) = self.wait().transpose() else {
                continue;
            };

            let mut queue = self.queue();
            if let Some(waiter) = queue.next_waiting() {
                waiter.result = Some(result);
                let waker = waiter.waker.clone();
                drop(queue);
                waker.wake();
            } else if result.is_ok() {
                let _ = self.client.release(None);
            }
        }
    }

    /// Returns `None` if `recheck` was signaled. Then no token was taken.
    fn wait(&self) -> io::Result<Option<Acquired>> {
        // If both are signaled, the first one wins: don't take a token that
        // nobody may need anymore.
        const ACQUIRED: u32 = WAIT_OBJECT_0 + 1;

        let handles = [
            self.recheck.as_raw_handle(),
            self.client.sem.as_raw_handle(),
        ];
        let r = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), FALSE, INFINITE) };

        match r {
            WAIT_OBJECT_0 => Ok(None),
            ACQUIRED => Ok(Some(Acquired)),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

/// Dropping it either stops waiting or releases the token that it got.
#[derive(Debug)]
pub struct AcquireFuture<'a> {
    waiters: &'a Arc<Waiters>,
    /// `None` if it isn't waiting.
    id: Option<u64>,
}

impl Future for AcquireFuture<'_> {
    type Output = io::Result<Acquired>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(id) = self.id {
            let mut queue = self.waiters.queue();
            let index = queue.index_of(id);

            if queue.waiters[index].result.is_none() {
                let old = mem::replace(&mut queue.waiters[index].waker, cx.waker().clone());
                // Dropping a waker can run any code, so don't hold the lock.
                drop(queue);
                drop(old);
                return Poll::Pending;
            }

            let waiter = queue.waiters.remove(index);
            drop(queue);
            self.id = None;
            return Poll::Ready(waiter.result.unwrap());
        }

        self.id = Some(self.waiters.add(cx.waker().clone())?);
        Poll::Pending
    }
}

impl Drop for AcquireFuture<'_> {
    fn drop(&mut self) {
        let Some(id) = self.id else {
            return;
        };

        let mut queue = self.waiters.queue();
        let index = queue.index_of(id);
        let waiter = queue.waiters.remove(index);
        let is_last = queue.next_waiting().is_none();
        drop(queue);

        if let Some(Ok(_)) = waiter.result {
            let _ = self.waiters.client.release(None);
        } else if is_last {
            unsafe { SetEvent(self.waiters.recheck.as_raw_handle()) };
        }
    }
}
