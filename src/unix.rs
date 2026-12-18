use std::{
    borrow::Cow,
    convert::TryInto,
    ffi::OsStr,
    fmt::Write as _,
    fs::{self, File},
    io::{self, Read, Write},
    mem::{ManuallyDrop, MaybeUninit},
    os::unix::{ffi::OsStrExt, prelude::*},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use libc::c_int;

use crate::{Command, GenRandom};

#[derive(Debug)]
enum ClientCreationArg {
    Fds { read: c_int, write: c_int },
    Fifo(Box<Path>),
}

#[derive(Debug)]
pub struct Client {
    read: File,
    write: File,
    creation_arg: ClientCreationArg,
    /// If the Client owns the fifo, then we should remove it on drop.
    owns: bool,
}

#[derive(Debug)]
pub struct Acquired {
    byte: u8,
}

impl Client {
    pub fn new(limit: usize) -> io::Result<Self> {
        let pipes = create_pipe()?;

        let mut client = unsafe { Self::from_fds(pipes[0], pipes[1]) };
        client.owns = true;

        client.init(limit)?;

        Ok(client)
    }

    pub fn new_fifo(limit: usize) -> io::Result<Self> {
        // Try a bunch of random file name in /tmp until we get a unique one,
        // but don't try for too long.
        let prefix = "/tmp/__rust_jobslot_fifo_";

        let mut name = String::with_capacity(
            prefix.len() +
            // 32B for the max size of u128
            32 +
            // 1B for the null byte
            1,
        );
        name.push_str(prefix);

        for _ in 0..100 {
            write!(&mut name, "{:x}\0", u128::new_random()?).unwrap();

            let res = cvt(unsafe {
                libc::mkfifo(name.as_ptr() as *const _, libc::S_IRUSR | libc::S_IWUSR)
            });

            match res {
                Ok(_) => {
                    name.pop(); // chop off the trailing null
                    let name = PathBuf::from(name);

                    let file = open_file_rw(&name)?;

                    let client = Self {
                        read: file.try_clone()?,
                        write: file,
                        creation_arg: ClientCreationArg::Fifo(name.into_boxed_path()),
                        owns: true,
                    };

                    client.init(limit)?;

                    return Ok(client);
                }
                Err(err) => {
                    if err.kind() == io::ErrorKind::AlreadyExists {
                        name.truncate(prefix.len());
                        continue;
                    } else {
                        return Err(err);
                    }
                }
            }
        }

        Err(io::Error::other(
            "failed to find a unique name for a semaphore",
        ))
    }

    fn init(&self, limit: usize) -> io::Result<()> {
        // I don't think the character written here matters, but I could be
        // wrong!
        const BUFFER: [u8; 128] = [b'|'; 128];

        // Write without blocking, so that a limit beyond the pipe's capacity
        // returns an error instead of blocking forever: nothing reads from
        // the pipe yet.
        set_nonblocking(self.write.as_raw_fd())?;

        let mut left = limit;
        while left > 0 {
            let n = left.min(BUFFER.len());
            (&self.write).write_all(&BUFFER[..n]).map_err(|err| {
                if err.kind() == io::ErrorKind::WouldBlock {
                    io::Error::new(
                        err.kind(),
                        format!("limit {} is beyond the jobserver pipe's capacity", limit),
                    )
                } else {
                    err
                }
            })?;
            left -= n;
        }

        set_blocking(self.write.as_raw_fd())
    }

    pub unsafe fn open(var: &[u8]) -> Option<Self> {
        if let Some(fifo) = var.strip_prefix(b"fifo:") {
            Self::from_fifo(Path::new(OsStr::from_bytes(fifo)))
        } else {
            Self::from_pipe(OsStr::from_bytes(var).to_str()?)
        }
    }

    /// `--jobserver-auth=fifo:PATH`
    fn from_fifo(path: &Path) -> Option<Self> {
        let read = open_file_rw(path).ok()?;

        if is_pipe(&read)? {
            Some(Self {
                read,
                write: open_file_rw(path).ok()?,
                creation_arg: ClientCreationArg::Fifo(path.into()),
                owns: false,
            })
        } else {
            None
        }
    }

    /// `--jobserver-auth=fd-for-R,fd-for-W`
    unsafe fn from_pipe(s: &str) -> Option<Self> {
        let (read, write) = s.split_once(',')?;

        let read = read.parse().ok()?;
        let write = write.parse().ok()?;

        // A negative fd means the jobserver is disabled for this process,
        // see GNU make's manual, "POSIX Jobserver Interaction". -1 isn't even
        // a valid `File`.
        if read < 0 || write < 0 {
            return None;
        }

        let creation_arg = ClientCreationArg::Fds { read, write };

        let read = ManuallyDrop::new(File::from_raw_fd(read));
        let write = ManuallyDrop::new(File::from_raw_fd(write));

        // Ok so we've got two integers that look like file descriptors, but
        // for extra sanity checking let's see if they actually look like
        // instances of a pipe before we return the client.
        //
        // If we're called from `make` *without* the leading + on our rule
        // then we'll have `MAKEFLAGS` env vars but won't actually have
        // access to the file descriptors.
        match (
            is_pipe(&read),
            is_pipe(&write),
            get_access_mode(&read),
            get_access_mode(&write),
        ) {
            (
                Some(true),
                Some(true),
                Some(libc::O_RDONLY) | Some(libc::O_RDWR),
                Some(libc::O_WRONLY) | Some(libc::O_RDWR),
            ) => {
                // Optimization: Try converting it to a fifo by using /dev/fd
                //
                // On linux, opening `/dev/fd/$fd` returns a fd with a new file description,
                // so we can set `O_NONBLOCK` on it without affecting other processes.
                //
                // On macOS, opening `/dev/fd/$fd` seems to be the same as `File::try_clone`.
                //
                // I tested this on macOS 14 and Linux 6.5.13
                #[cfg(target_os = "linux")]
                if let (Ok(read), Ok(write)) = (
                    File::open(format!("/dev/fd/{}", read.as_raw_fd())),
                    fs::OpenOptions::new()
                        .write(true)
                        .open(format!("/dev/fd/{}", write.as_raw_fd())),
                ) {
                    return Some(Client {
                        read,
                        write,
                        creation_arg,
                        owns: false,
                    });
                }

                let read = read.try_clone().ok()?;
                let write = write.try_clone().ok()?;

                Some(Self {
                    read,
                    write,
                    creation_arg,
                    owns: false,
                })
            }
            _ => None,
        }
    }

    unsafe fn from_fds(read: c_int, write: c_int) -> Self {
        Self {
            read: File::from_raw_fd(read),
            write: File::from_raw_fd(write),
            creation_arg: ClientCreationArg::Fds { read, write },
            owns: false,
        }
    }

    pub fn acquire(&self) -> io::Result<Acquired> {
        loop {
            // Ignore EAGAIN and keep trying if that happens
            if let Some(token) = self.acquire_allow_interrupts()? {
                return Ok(token);
            }

            poll_for_readiness1(self.read.as_raw_fd())?;
        }
    }

    /// Waiting for a token in a non-blocking manner, returning `None`
    /// if we're interrupted with EINTR or EAGAIN.
    fn acquire_allow_interrupts(&self) -> io::Result<Option<Acquired>> {
        let mut buf = [0];
        loop {
            match (&self.read).read(&mut buf) {
                Ok(1) => break Ok(Some(Acquired { byte: buf[0] })),
                Ok(_) => break Err(io::Error::from(io::ErrorKind::UnexpectedEof)),

                // Interrupted by signal, try again
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break Ok(None),

                Err(e) => break Err(e),
            }
        }
    }

    /// `set_nonblocking` must be called prior to this call
    pub fn try_acquire(&self) -> io::Result<Option<Acquired>> {
        self.acquire_allow_interrupts()
    }

    pub fn get_read_fd(&self) -> RawFd {
        self.read.as_raw_fd()
    }

    pub fn release(&self, data: Option<&Acquired>) -> io::Result<()> {
        // For write to block, this would mean that pipe is full.
        // If all every release are pair with an acquire, then this cannot
        // happen.
        //
        // If it does happen, it is likely a bug in the program using this
        // crate or some other programs that use the same jobserver have a
        // bug in their  code
        //
        // If that turns out to not be the case we'll get an error anyway!
        let byte = data.map(|d| d.byte).unwrap_or(b'+');
        match (&self.write).write(&[byte])? {
            1 => Ok(()),
            _ => Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
        }
    }

    pub fn string_arg(&self) -> Cow<'_, str> {
        Cow::Owned(match &self.creation_arg {
            ClientCreationArg::Fifo(path) => format!("fifo:{}", path.display()),
            ClientCreationArg::Fds { read, write } => format!("{},{}", read, write),
        })
    }

    pub fn get_fifo(&self) -> Option<&Path> {
        if let ClientCreationArg::Fifo(path) = &self.creation_arg {
            Some(path)
        } else {
            None
        }
    }

    /// Makes the child that `cmd` spawns while the returned guard lives
    /// inherit the jobserver fds named in `string_arg`.
    ///
    /// The `pre_exec` hook stays on `cmd`, which may be spawned again after
    /// the guard (and even this client) is gone. Those children don't get the
    /// jobserver in their environment, so the hook then does nothing: by
    /// then the fd numbers may name unrelated files, or nothing at all.
    pub fn pre_run<Cmd>(&self, cmd: &mut Cmd) -> Option<PreRunGuard>
    where
        Cmd: Command,
    {
        // The child gets the fds named in `string_arg`. For an inherited
        // client they are the ones our parent passed, not `self.read` and
        // `self.write` (which may be copies), and they may have been marked
        // close-on-exec since, e.g. by a program that keeps fds it inherited
        // from leaking into its own children.
        let ClientCreationArg::Fds { read, write } = self.creation_arg else {
            return None;
        };
        let owns = self.owns;
        let fds = [(read, &self.read), (write, &self.write)].map(|(fd, copy)| {
            if owns {
                // We made it close-on-exec.
                return Some((fd, None));
            }
            // The program may have closed an inherited fd since and opened
            // something else under its number, which must not leak into the
            // child: only an fd still on our pipe is passed on.
            let id = file_id(copy.as_raw_fd())?;
            // One that isn't close-on-exec reaches the child without a hook.
            (file_id(fd) == Some(id) && is_cloexec(fd)).then_some((fd, Some(id)))
        });
        if fds == [None, None] {
            // Without a `pre_exec` hook, std can spawn with `posix_spawn`.
            return None;
        }

        let active = Arc::new(AtomicBool::new(true));
        let guard = PreRunGuard(active.clone());

        let f = move || {
            // This runs in the forked child, so it sees `active` as it was
            // when `cmd` was spawned.
            if !active.load(Ordering::Relaxed) {
                return Ok(());
            }

            for &(fd, id) in fds.iter().flatten() {
                if owns {
                    set_cloexec(fd, false)?;
                } else if file_id(fd) == id {
                    let _ = set_cloexec(fd, false);
                }
            }

            Ok(())
        };

        unsafe { cmd.pre_exec(f) };

        Some(guard)
    }

    pub fn available(&self) -> io::Result<usize> {
        let mut len = MaybeUninit::<c_int>::uninit();
        cvt(unsafe { libc::ioctl(self.read.as_raw_fd(), libc::FIONREAD, len.as_mut_ptr()) })?;
        Ok(unsafe { len.assume_init() }.try_into().unwrap())
    }

    pub fn is_try_acquire_safe(&self) -> bool {
        self.get_fifo().is_some()
    }

    pub fn set_nonblocking(&self) -> io::Result<()> {
        set_nonblocking(self.read.as_raw_fd())?;
        set_nonblocking(self.write.as_raw_fd())
    }

    pub fn set_blocking(&self) -> io::Result<()> {
        set_blocking(self.read.as_raw_fd())?;
        set_blocking(self.write.as_raw_fd())
    }
}

/// Turns off the `pre_exec` hook [`Client::pre_run`] added when dropped.
#[derive(Debug)]
pub struct PreRunGuard(Arc<AtomicBool>);

impl Drop for PreRunGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Some(path) = self.get_fifo() {
            if self.owns {
                fs::remove_file(path).ok();
            }
        }
    }
}

// start of syscalls

/// Return fds that are cloexec
fn create_pipe() -> io::Result<[RawFd; 2]> {
    let mut pipes = [0; 2];

    // Attempt atomically-create-with-cloexec if we can on Linux,
    // detected by using the `syscall` function in `libc` to try to work
    // with as many kernels/glibc implementations as possible.
    #[cfg(target_os = "linux")]
    {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

        static PIPE2_AVAILABLE: AtomicBool = AtomicBool::new(true);
        if PIPE2_AVAILABLE.load(Relaxed) {
            match cvt(unsafe { libc::pipe2(pipes.as_mut_ptr(), libc::O_CLOEXEC) }) {
                Ok(_) => return Ok(pipes),
                Err(err) if err.raw_os_error() != Some(libc::ENOSYS) => return Err(err),

                // err.raw_os_error() == Some(libc::ENOSYS)
                _ => PIPE2_AVAILABLE.store(false, Relaxed),
            }
        }
    }

    cvt(unsafe { libc::pipe(pipes.as_mut_ptr()) })?;

    set_cloexec(pipes[0], true)?;
    set_cloexec(pipes[1], true)?;

    Ok(pipes)
}

/// The device and inode of the file `fd` refers to, or `None` if it isn't
/// open. Async-signal-safe.
// `as u64`: bionic's 32-bit `stat` has 64-bit fields, unlike its `dev_t`
// and `ino_t`.
#[allow(clippy::unnecessary_cast)]
fn file_id(fd: c_int) -> Option<(u64, u64)> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fstat only writes to `stat`, which is large enough.
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: fstat succeeded, so it initialised `stat`.
    let stat = unsafe { stat.assume_init() };
    Some((stat.st_dev as u64, stat.st_ino as u64))
}

/// Whether `fd` is open and close-on-exec.
fn is_cloexec(fd: c_int) -> bool {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    flags != -1 && flags & libc::FD_CLOEXEC != 0
}

fn set_cloexec(fd: c_int, set: bool) -> io::Result<()> {
    // F_GETFD/F_SETFD can only ret/set FD_CLOEXEC
    let flag = if set { libc::FD_CLOEXEC } else { 0 };
    cvt(unsafe { libc::fcntl(fd, libc::F_SETFD, flag) })?;
    Ok(())
}

fn set_fd_flags(fd: c_int, flags: c_int) -> io::Result<()> {
    // Safety: F_SETFL takes one and exactly one c_int flags.
    cvt(unsafe { libc::fcntl(fd, libc::F_SETFL, flags) })?;

    Ok(())
}

fn set_nonblocking(fd: c_int) -> io::Result<()> {
    set_fd_flags(fd, libc::O_NONBLOCK)
}

fn set_blocking(fd: c_int) -> io::Result<()> {
    set_fd_flags(fd, 0)
}

fn cvt(t: c_int) -> io::Result<c_int> {
    if t == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(t)
    }
}

fn cvt_retry_on_interrupt(f: impl Fn() -> c_int) -> io::Result<c_int> {
    loop {
        match cvt(f()) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            res => break res,
        }
    }
}

fn is_pipe(file: &File) -> Option<bool> {
    Some(file.metadata().ok()?.file_type().is_fifo())
}

fn get_access_mode(file: &File) -> Option<c_int> {
    let ret = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if ret == -1 {
        return None;
    }

    Some(ret & libc::O_ACCMODE)
}

/// NOTE that this is a blocking syscall, it will block
/// until the fd is ready.
fn poll_for_readiness1(fd: RawFd) -> io::Result<()> {
    let mut fds = [libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }];

    loop {
        let ret = poll(&mut fds, -1)?;
        if ret != 0 && is_ready(fds[0].revents)? {
            break Ok(());
        }
    }
}

fn poll(fds: &mut [libc::pollfd], timeout: c_int) -> io::Result<c_int> {
    let nfds: libc::nfds_t = fds.len().try_into().unwrap();
    let fds = fds.as_mut_ptr();
    cvt_retry_on_interrupt(move || unsafe { libc::poll(fds, nfds, timeout) })
}

fn is_ready(revents: libc::c_short) -> io::Result<bool> {
    use libc::{POLLERR, POLLHUP, POLLIN, POLLNVAL};

    match revents {
        POLLERR | POLLHUP | POLLIN => Ok(true),
        // This should be very rare
        POLLNVAL => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fd of is invalid",
        )),
        _ => Ok(false),
    }
}

fn open_file_rw(file: &Path) -> io::Result<File> {
    fs::OpenOptions::new().read(true).write(true).open(file)
}

#[cfg(test)]
mod tests {
    use super::Client;

    #[test]
    fn negative_fds_disable_the_jobserver() {
        for var in ["-1,-1", "-2,-2", "0,-1", "-1,1"] {
            assert!(unsafe { Client::open(var.as_bytes()) }.is_none(), "{}", var);
        }
    }
}
