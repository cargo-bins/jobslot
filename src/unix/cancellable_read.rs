use std::{
    ffi::{c_int, CStr},
    fs::File,
    io::{self, Read},
    mem::MaybeUninit,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        LazyLock, Mutex,
    },
};

use super::{read_token, Acquired};

/// A read of one token that blocks its thread until another one cancels it.
#[derive(Debug)]
pub struct CancellableRead {
    /// Only this uses the fd, so `cancel` can replace it.
    file: File,
    is_cancelled: AtomicBool,
    /// The thread that is in `acquire`. While this is locked, it can't leave.
    reader: Mutex<Option<c_int>>,
}

impl CancellableRead {
    pub fn new(file: &File) -> io::Result<Self> {
        Ok(Self {
            file: file.try_clone()?,
            is_cancelled: AtomicBool::new(false),
            reader: Mutex::default(),
        })
    }

    /// Fails if a signal interrupts it, and returns `None` if somebody else set
    /// `O_NONBLOCK` and there is no token. Once it is cancelled, it returns any
    /// of these or another error, unless it already got a token.
    pub fn acquire(&self) -> io::Result<Option<Acquired>> {
        *self.reader.lock().unwrap() = Some(current_thread());
        let result = if self.is_cancelled.load(Relaxed) {
            Ok(None)
        } else {
            read_token(|buf| (&self.file).read(buf))
        };
        *self.reader.lock().unwrap() = None;
        result
    }

    /// Doesn't wait for a token. If a blocked read can't be cancelled, it ends
    /// once there is one.
    pub fn cancel(&self) {
        self.is_cancelled.store(true, Relaxed);

        let reader = self.reader.lock().unwrap();
        match *reader {
            Some(thread) if self.can_cancel() => {
                // Not on NetBSD: there, another thread can get the fd while
                // `dup2` replaces it, and it doesn't need this.
                if cfg!(not(target_os = "netbsd")) {
                    self.replace_file();
                }
                interrupt(thread);
            }
            _ => (),
        }
    }

    /// Makes a read that is about to start return at once. On macOS, this also
    /// ends a blocked one: it returns 0, or a token if it got one.
    fn replace_file(&self) {
        if let Ok(null) = File::open("/dev/null") {
            // SAFETY: `self.file` keeps the fd open, and it stays a valid file.
            // It loses `FD_CLOEXEC`, but a child can have `/dev/null`.
            unsafe { libc::dup2(null.as_raw_fd(), self.file.as_raw_fd()) };
        }
    }

    pub fn can_cancel(&self) -> bool {
        cfg!(any(
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        )) || (*IS_MACOS_10_15 && self.is_anonymous_pipe())
    }

    /// Unlike a fifo, it isn't on a device. For a fifo, `dup2` would wait for
    /// the read on macOS.
    fn is_anonymous_pipe(&self) -> bool {
        self.file.metadata().is_ok_and(|stat| stat.dev() == 0)
    }
}

/// Before that, `dup2` also waits for the read of a pipe.
static IS_MACOS_10_15: LazyLock<bool> = LazyLock::new(|| {
    cfg!(target_os = "macos") && {
        let mut name = MaybeUninit::<libc::utsname>::zeroed();
        // SAFETY: `uname` writes strings, and without it they are empty.
        let release = unsafe {
            libc::uname(name.as_mut_ptr());
            CStr::from_ptr((*name.as_ptr()).release.as_ptr())
        };
        // The version of Darwin, like "19.0.0"
        let major = release.to_str().ok().and_then(|s| s.split('.').next());
        major.is_some_and(|major| major.parse().is_ok_and(|major: u32| major >= 19))
    }
});

fn current_thread() -> c_int {
    cfg_select! {
        target_os = "freebsd" => unsafe { libc::pthread_getthreadid_np() },
        target_os = "netbsd" => unsafe { libc::_lwp_self() },
        target_os = "openbsd" => unsafe { libc::getthrid() },
        _ => 0,
    }
}

/// Makes a blocked syscall of this thread fail with `EINTR`, in the same way as
/// the system's `pthread_cancel`.
///
/// `cancel` keeps `reader` locked, so the thread can't exit before this returns,
/// and no other thread can have its id.
fn interrupt(thread: c_int) {
    // `SIGTHR` is reserved for the system's thread library. Its handler does
    // nothing if the thread isn't cancelled.
    cfg_select! {
        target_os = "freebsd" => {
            unsafe { libc::thr_kill(thread.into(), libc::SIGTHR) };
        }
        target_os = "openbsd" => {
            // `pthread_kill` refuses `SIGTHR`.
            const SIGTHR: c_int = 32;
            extern "C" {
                fn thrkill(tid: libc::pid_t, sig: c_int, tcb: *mut libc::c_void) -> c_int;
            }
            // `tcb` would only check that the id wasn't reused.
            unsafe { thrkill(thread, SIGTHR, std::ptr::null_mut()) };
        }
        // Not a signal. If the thread isn't blocked yet, its next syscall that
        // blocks fails.
        target_os = "netbsd" => {
            extern "C" {
                fn _lwp_wakeup(lwp: libc::lwpid_t) -> c_int;
            }
            unsafe { _lwp_wakeup(thread) };
        }
        // `dup2` was enough.
        _ => {
            let _ = thread;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;
    use crate::imp::Client;

    #[test]
    fn cancelling_loses_no_token() {
        for fifo in [false, true] {
            let client = Client::new_shared(0, fifo).unwrap();
            for i in 0..1000 {
                let read = CancellableRead::new(client.read_file()).unwrap();
                let token = thread::scope(|s| {
                    let thread = s.spawn(|| read.acquire());
                    // Sometimes this is late enough for the read to block.
                    for _ in 0..i % 50 {
                        thread::yield_now();
                    }
                    client.release(None).unwrap();
                    read.cancel();
                    thread.join().unwrap()
                });

                let has_token = matches!(token, Ok(Some(_)));
                assert_eq!(client.available().unwrap(), usize::from(!has_token));
                if !has_token {
                    client.acquire().unwrap();
                }
            }
        }
    }
}
