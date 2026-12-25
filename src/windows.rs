use std::{
    ffi::{CStr, CString, OsString},
    io,
    mem::MaybeUninit,
    os::windows::io::{AsRawHandle, HandleOrNull, OwnedHandle},
    ptr,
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

    /// Returns `None` if `recheck` was signaled. Then no token was taken.
    pub fn acquire_or_recheck(&self, recheck: &Recheck) -> io::Result<Option<Acquired>> {
        // If both are signaled, the first one wins: don't take a token that
        // nobody may need anymore.
        const ACQUIRED: u32 = WAIT_OBJECT_0 + 1;

        let handles = [recheck.0.as_raw_handle(), self.sem.as_raw_handle()];
        let r = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), FALSE, INFINITE) };

        match r {
            WAIT_OBJECT_0 => Ok(None),
            ACQUIRED => Ok(Some(Acquired)),
            _ => Err(io::Error::last_os_error()),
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

/// Makes [`Client::acquire_or_recheck`] return.
#[derive(Debug)]
pub struct Recheck(OwnedHandle);

impl Recheck {
    pub fn new() -> io::Result<Self> {
        // An auto-reset event without a name
        unsafe {
            HandleOrNull::from_raw_handle(CreateEventA(ptr::null(), FALSE, FALSE, ptr::null()))
        }
        .try_into()
        .map(Self)
        .map_err(|_| io::Error::last_os_error())
    }

    pub fn signal(&self) {
        unsafe { SetEvent(self.0.as_raw_handle()) };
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
