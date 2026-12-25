use std::{
    env,
    ffi::{CString, OsStr, OsString},
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::{ffi::OsStrExt, prelude::*},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

#[cfg(feature = "tokio")]
use std::os::unix::net::UnixStream;

use libc::c_int;

use crate::{random_u128, Command};

/// How children get access to the jobserver.
#[derive(Debug)]
enum Passing {
    /// The numbers of the fds this process inherited. They are open across
    /// exec, so children inherit them too.
    InheritedFds {
        read: RawFd,
        write: RawFd,
    },
    /// The pipe or unlinked fifo this client created, whose fds are
    /// close-on-exec.
    Pipe {
        read: OwnedFd,
        write: OwnedFd,
    },
    Fifo(Fifo),
}

#[derive(Debug)]
struct Fifo {
    path: Box<Path>,
    /// Whether this client created the fifo, so it has to remove it.
    owned: bool,
}

impl Fifo {
    fn create() -> io::Result<Self> {
        let name = format!("__rust_jobslot_fifo_{:x}", random_u128()?);
        let path = fifo_dir(env::temp_dir()).join(name).into_boxed_path();

        let c_path = CString::new(path.as_os_str().as_bytes())?;
        cvt(unsafe { libc::mkfifo(c_path.as_ptr(), libc::S_IRUSR | libc::S_IWUSR) })?;
        Ok(Self { path, owned: true })
    }
}

impl Drop for Fifo {
    fn drop(&mut self) {
        if self.owned {
            fs::remove_file(&self.path).ok();
        }
    }
}

#[derive(Debug)]
pub struct Client {
    read: File,
    write: File,
    passing: Passing,
    /// Whether other processes use the open file descriptions of `read` and
    /// `write`, so they see the `O_NONBLOCK` that is set on them.
    shares_flags: bool,
    nonblocking: Mutex<Nonblocking>,
}

#[derive(Debug, Default)]
struct Nonblocking {
    /// How many `TryAcquireClient`s need `O_NONBLOCK`.
    users: usize,
    /// Whether this client set `O_NONBLOCK`, so it has to clear it.
    set_by_us: bool,
}

#[derive(Debug)]
pub struct Acquired {
    byte: u8,
}

impl Client {
    /// Children get fds of the same pipe. If possible, `O_NONBLOCK` on `read`
    /// doesn't reach them.
    pub fn new(limit: usize) -> io::Result<Self> {
        Self::new_reopened_pipe(limit)
            .or_else(|_| Self::new_unlinked_fifo(limit))
            .or_else(|_| Self::new_shared_pipe(limit))
    }

    fn new_reopened_pipe(limit: usize) -> io::Result<Self> {
        let (read, write) = pipe()?;
        let files = reopen(read.as_fd(), write.as_fd())?;
        Self::with_limit(limit, files, Passing::Pipe { read, write }, false)
    }

    /// Unlike a pipe, a fifo can be opened twice on every unix.
    fn new_unlinked_fifo(limit: usize) -> io::Result<Self> {
        let fifo = Fifo::create()?;

        let files = open_fifo(&fifo.path)?;
        let (read, write) = open_fifo(&fifo.path)?;
        let passing = Passing::Pipe {
            read: read.into(),
            write: write.into(),
        };
        Self::with_limit(limit, files, passing, false)
    }

    pub fn new_shared_pipe(limit: usize) -> io::Result<Self> {
        let (read, write) = pipe()?;
        let files = (read.try_clone()?.into(), write.try_clone()?.into());
        Self::with_limit(limit, files, Passing::Pipe { read, write }, true)
    }

    pub fn new_fifo(limit: usize) -> io::Result<Self> {
        let fifo = Fifo::create()?;

        let files = open_fifo(&fifo.path)?;

        Self::with_limit(limit, files, Passing::Fifo(fifo), false)
    }

    fn with_limit(
        limit: usize,
        (read, write): (File, File),
        passing: Passing,
        shares_flags: bool,
    ) -> io::Result<Self> {
        // I don't think the character written here matters, but I could be
        // wrong!
        const BUFFER: [u8; 128] = [b'|'; 128];

        // Write without blocking, so that a limit beyond the pipe's capacity
        // returns an error instead of blocking forever: nothing reads from
        // the pipe yet.
        let old_flags = get_fd_flags(&write)?;
        set_fd_flags(&write, old_flags | libc::O_NONBLOCK)?;

        let mut left = limit;
        while left > 0 {
            let n = left.min(BUFFER.len());
            (&write).write_all(&BUFFER[..n]).map_err(|err| {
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

        set_fd_flags(&write, old_flags)?;

        Ok(Self {
            read,
            write,
            passing,
            shares_flags,
            nonblocking: Mutex::default(),
        })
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
        let (read, write) = open_fifo(path).ok()?;

        if !is_pipe(&read)? {
            return None;
        }

        Some(Self {
            read,
            write,
            passing: Passing::Fifo(Fifo {
                path: path.into(),
                owned: false,
            }),
            shares_flags: false,
            nonblocking: Mutex::default(),
        })
    }

    /// `--jobserver-auth=fd-for-R,fd-for-W`
    unsafe fn from_pipe(s: &str) -> Option<Self> {
        let (read, write) = s.split_once(',')?;

        let read: RawFd = read.parse().ok()?;
        let write: RawFd = write.parse().ok()?;

        // A negative fd means the jobserver is disabled for this process,
        // see GNU make's manual, "POSIX Jobserver Interaction". -1 isn't even
        // a valid `BorrowedFd`.
        if read < 0 || write < 0 {
            return None;
        }

        let passing = Passing::InheritedFds { read, write };

        let read = File::from(BorrowedFd::borrow_raw(read).try_clone_to_owned().ok()?);
        let write = File::from(BorrowedFd::borrow_raw(write).try_clone_to_owned().ok()?);

        // Ok so we've got two integers that look like file descriptors, but
        // for extra sanity checking let's see if they actually look like
        // instances of a pipe before we return the client.
        //
        // If we're called from `make` *without* the leading + on our rule
        // then we'll have `MAKEFLAGS` env vars but won't actually have
        // access to the file descriptors.
        let access_mode = |file| Some(get_fd_flags(file).ok()? & libc::O_ACCMODE);

        if !is_pipe(&read)?
            || !is_pipe(&write)?
            || !matches!(access_mode(&read)?, libc::O_RDONLY | libc::O_RDWR)
            || !matches!(access_mode(&write)?, libc::O_WRONLY | libc::O_RDWR)
        {
            return None;
        }

        let ((read, write), shares_flags) = match reopen(read.as_fd(), write.as_fd()) {
            Ok(files) => (files, false),
            Err(_) => ((read, write), true),
        };

        Some(Self {
            read,
            write,
            passing,
            shares_flags,
            nonblocking: Mutex::default(),
        })
    }

    pub fn acquire(&self) -> io::Result<Acquired> {
        loop {
            // Ignore EAGAIN and keep trying if that happens
            if let Some(token) = self.acquire_allow_interrupts()? {
                return Ok(token);
            }

            wait_until_readable(&self.read)?;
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

    /// Returns `None` if `recheck` was signaled or another process took the
    /// token first.
    ///
    /// Without `O_NONBLOCK`, it blocks until the next token in the latter case,
    /// whether `recheck` is signaled or not. So the thread of `Waiters` can
    /// outlive all waiters until there is a token, which it releases again.
    #[cfg(feature = "tokio")]
    pub fn acquire_or_recheck(&self, recheck: &Recheck) -> io::Result<Option<Acquired>> {
        let mut fds = [poll_readable(&recheck.wait), poll_readable(&self.read)];
        poll(&mut fds)?;

        if fds[0].revents != 0 {
            recheck.clear();
            Ok(None)
        } else {
            self.acquire_allow_interrupts()
        }
    }

    /// `start_try_acquire` must be called prior to this call
    pub fn try_acquire(&self) -> io::Result<Option<Acquired>> {
        self.acquire_allow_interrupts()
    }

    pub fn read_file(&self) -> &File {
        &self.read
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

    /// Makes the children `cmd` spawns able to reach this jobserver, and
    /// returns the `MAKEFLAGS` value that tells them how.
    ///
    /// A fifo is passed by its path, unless `fifo_as_fds`. Fds this client
    /// holds itself are close-on-exec, so a `pre_exec` hook clears that in
    /// the child. `cmd` may be spawned again later, even after every `Client`
    /// is dropped, so the hook keeps `self` alive for as long as `cmd` lives:
    /// otherwise the fd numbers could name unrelated files by then, or
    /// nothing at all.
    pub fn configure<Cmd: Command>(self: &Arc<Self>, cmd: &mut Cmd, fifo_as_fds: bool) -> OsString {
        let (read, write, ours) = match &self.passing {
            Passing::Fifo(fifo) if !fifo_as_fds => {
                let mut value = OsString::from("-j --jobserver-auth=fifo:");
                value.push(fifo.path.as_os_str());
                return value;
            }
            Passing::Fifo(_) => (self.read.as_raw_fd(), self.write.as_raw_fd(), true),
            Passing::Pipe { read, write } => (read.as_raw_fd(), write.as_raw_fd(), true),
            Passing::InheritedFds { read, write } => (*read, *write, false),
        };

        if ours {
            let client = self.clone();
            let f = move || {
                let _ = &client;
                clear_cloexec(read)?;
                clear_cloexec(write)
            };
            unsafe { cmd.pre_exec(f) };
        }

        // Older implementations of make use `--jobserver-fds` and newer
        // implementations use `--jobserver-auth`, pass both to try to catch
        // both implementations.
        format!(
            "-j --jobserver-fds={0},{1} --jobserver-auth={0},{1}",
            read, write
        )
        .into()
    }

    pub fn available(&self) -> io::Result<usize> {
        let mut len: c_int = 0;
        cvt(unsafe { libc::ioctl(self.read.as_raw_fd(), libc::FIONREAD, &raw mut len) })?;
        Ok(len.try_into().unwrap())
    }

    pub fn shares_flags(&self) -> bool {
        self.shares_flags
    }

    fn nonblocking(&self) -> MutexGuard<'_, Nonblocking> {
        self.nonblocking
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Sets `O_NONBLOCK` on `read`, unless it is set already.
    pub fn start_try_acquire(&self) -> io::Result<()> {
        let mut nonblocking = self.nonblocking();

        if nonblocking.users == 0 {
            let flags = get_fd_flags(&self.read)?;
            nonblocking.set_by_us = flags & libc::O_NONBLOCK == 0;
            if nonblocking.set_by_us {
                set_fd_flags(&self.read, flags | libc::O_NONBLOCK)?;
            }
        }

        nonblocking.users += 1;
        Ok(())
    }

    /// Clears `O_NONBLOCK` once the last user is gone, if this client set it.
    pub fn stop_try_acquire(&self) -> io::Result<()> {
        let mut nonblocking = self.nonblocking();
        nonblocking.users -= 1;

        if nonblocking.users == 0 && nonblocking.set_by_us {
            let flags = get_fd_flags(&self.read)?;
            set_fd_flags(&self.read, flags & !libc::O_NONBLOCK)?;
        }

        Ok(())
    }
}

/// Makes [`Client::acquire_or_recheck`] return.
#[cfg(feature = "tokio")]
#[derive(Debug)]
pub struct Recheck {
    signal: UnixStream,
    wait: UnixStream,
}

#[cfg(feature = "tokio")]
impl Recheck {
    pub fn new() -> io::Result<Self> {
        let (signal, wait) = UnixStream::pair()?;
        signal.set_nonblocking(true)?;
        wait.set_nonblocking(true)?;
        Ok(Self { signal, wait })
    }

    pub fn signal(&self) {
        // If the buffer is full, it is signaled already.
        let _ = (&self.signal).write(&[0]);
    }

    fn clear(&self) {
        let _ = (&self.wait).read(&mut [0; 64]);
    }
}

/// Both ends are close-on-exec.
fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let (read, write) = io::pipe()?;
    Ok((read.into(), write.into()))
}

/// Where to create a fifo: `dir`, unless its path can't be passed in
/// `MAKEFLAGS` or means something else to a child in another directory.
fn fifo_dir(dir: PathBuf) -> PathBuf {
    let is_special = |b: &u8| b.is_ascii_whitespace() || matches!(b, b'\\' | b'$');
    if dir.is_relative() || dir.as_os_str().as_bytes().iter().any(is_special) {
        PathBuf::from("/tmp")
    } else {
        dir
    }
}

/// Opens both ends of a pipe again, to get open file descriptions that no
/// other process has: `O_NONBLOCK` on them affects nobody else.
///
/// It works on Linux, where opening `/dev/fd/$fd` creates a new open file
/// description, if `/proc` is mounted.
///
/// On macOS, opening `/dev/fd/$fd` seems to be the same as `File::try_clone`.
///
/// I tested this on macOS 14 and Linux 6.5.13
#[cfg(any(target_os = "linux", target_os = "android"))]
fn reopen(read: BorrowedFd<'_>, write: BorrowedFd<'_>) -> io::Result<(File, File)> {
    let path = |fd: BorrowedFd<'_>| format!("/dev/fd/{}", fd.as_raw_fd());
    open_both_ends(path(read).as_ref(), path(write).as_ref())
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn reopen(_read: BorrowedFd<'_>, _write: BorrowedFd<'_>) -> io::Result<(File, File)> {
    Err(io::ErrorKind::Unsupported.into())
}

/// This doesn't return a single `O_RDWR` fd: on macOS, NetBSD and OpenBSD,
/// `FIONREAD` on it is always 0.
fn open_fifo(path: &Path) -> io::Result<(File, File)> {
    // Without this, opening one end blocks until somebody opens the other one.
    let _both = fs::OpenOptions::new().read(true).write(true).open(path)?;
    open_both_ends(path, path)
}

fn open_both_ends(read: &Path, write: &Path) -> io::Result<(File, File)> {
    Ok((
        File::open(read)?,
        fs::OpenOptions::new().write(true).open(write)?,
    ))
}

// start of syscalls

fn clear_cloexec(fd: RawFd) -> io::Result<()> {
    let flags = cvt(unsafe { libc::fcntl(fd, libc::F_GETFD) })?;
    cvt(unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) })?;
    Ok(())
}

fn get_fd_flags(file: &File) -> io::Result<c_int> {
    cvt(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) })
}

fn set_fd_flags(file: &File, flags: c_int) -> io::Result<()> {
    // Safety: F_SETFL takes one and exactly one c_int flags.
    cvt(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags) })?;
    Ok(())
}

fn cvt(t: c_int) -> io::Result<c_int> {
    if t == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(t)
    }
}

fn is_pipe(file: &File) -> Option<bool> {
    Some(file.metadata().ok()?.file_type().is_fifo())
}

/// Blocks until reading from `file` returns something, which may also be an
/// error.
fn wait_until_readable(file: &File) -> io::Result<()> {
    poll(&mut [poll_readable(file)])
}

fn poll_readable(file: &impl AsRawFd) -> libc::pollfd {
    libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }
}

/// Blocks until any of `fds` is ready.
fn poll(fds: &mut [libc::pollfd]) -> io::Result<()> {
    loop {
        match cvt(unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) }) {
            Ok(_) => break Ok(()),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => break Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_nonblocking(file: &File) -> bool {
        get_fd_flags(file).unwrap() & libc::O_NONBLOCK != 0
    }

    #[test]
    fn negative_fds_disable_the_jobserver() {
        for var in ["-1,-1", "-2,-2", "0,-1", "-1,1"] {
            assert!(unsafe { Client::open(var.as_bytes()) }.is_none(), "{}", var);
        }
    }

    #[test]
    fn fifo_dir_fits_in_makeflags() {
        for dir in ["/var/folders/a_b/T/", "/tmp"] {
            assert_eq!(fifo_dir(dir.into()), Path::new(dir));
        }
        for dir in ["", "tmp", "/a b", "/a\\b", "/$a"] {
            assert_eq!(fifo_dir(dir.into()), Path::new("/tmp"), "{}", dir);
        }
    }

    /// Children and make must not see the `O_NONBLOCK` of `try_acquire`,
    /// unless the client says so.
    #[test]
    fn shares_flags_is_exact() {
        let (read, write) = io::pipe().unwrap();
        let var = format!("{},{}", read.as_raw_fd(), write.as_raw_fd());
        let read = File::from(OwnedFd::from(read));

        let inherited = unsafe { Client::open(var.as_bytes()) }.unwrap();
        inherited.start_try_acquire().unwrap();
        assert!(is_nonblocking(&inherited.read));
        assert_eq!(is_nonblocking(&read), inherited.shares_flags());

        for new in [
            Client::new,
            Client::new_unlinked_fifo,
            Client::new_shared_pipe,
        ] {
            let created = new(1).unwrap();
            let Passing::Pipe { read, .. } = &created.passing else {
                panic!("{:?}", created);
            };
            let read = File::from(read.try_clone().unwrap());
            created.start_try_acquire().unwrap();
            assert!(is_nonblocking(&created.read));
            assert_eq!(is_nonblocking(&read), created.shares_flags());
        }

        assert!(!Client::new(1).unwrap().shares_flags());
        #[cfg(target_os = "linux")]
        assert!(!inherited.shares_flags());
    }

    /// Several clients of a pipe that can't be opened again
    #[test]
    fn overlapping_clients_leave_the_pipe_blocking() {
        let (read, write) = io::pipe().unwrap();
        let read = File::from(OwnedFd::from(read));
        let write = File::from(OwnedFd::from(write));

        let shared_client = || Client {
            read: read.try_clone().unwrap(),
            write: write.try_clone().unwrap(),
            passing: Passing::InheritedFds {
                read: read.as_raw_fd(),
                write: write.as_raw_fd(),
            },
            shares_flags: true,
            nonblocking: Mutex::default(),
        };
        let (a, b) = (shared_client(), shared_client());

        a.start_try_acquire().unwrap();
        b.start_try_acquire().unwrap();
        assert!(is_nonblocking(&read));

        a.stop_try_acquire().unwrap();
        b.stop_try_acquire().unwrap();
        assert!(!is_nonblocking(&read));
    }

    /// make 4.3 sets `O_NONBLOCK` on the read end of its pipe itself.
    #[test]
    fn stop_try_acquire_keeps_a_flag_it_did_not_set() {
        let client = Client::new(1).unwrap();
        let old = get_fd_flags(&client.read).unwrap();
        set_fd_flags(&client.read, old | libc::O_NONBLOCK).unwrap();

        client.start_try_acquire().unwrap();
        client.start_try_acquire().unwrap();
        client.stop_try_acquire().unwrap();
        assert!(is_nonblocking(&client.read));

        client.stop_try_acquire().unwrap();
        assert!(is_nonblocking(&client.read));
    }
}
