use std::{
    env,
    ffi::{CString, OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt, prelude::*},
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(feature = "tokio")]
use std::os::unix::net::UnixStream;

use libc::c_int;

use crate::{random_u128, Command};

/// The fds children get.
#[derive(Debug)]
enum ChildFds {
    /// The numbers of the fds this process inherited. They are open across
    /// exec, so children inherit them too.
    Inherited { read: RawFd, write: RawFd },
    /// Fds this client opened, which are close-on-exec. The write end is
    /// `Client::write`.
    Fifo { read: File },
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
    /// Whether `read` has `O_NONBLOCK`. That is so unless other processes use
    /// the same open file description: it would break make < 4.4.
    nonblocking: bool,
    child_fds: ChildFds,
    /// `None` if children can't use its path.
    fifo: Option<Fifo>,
}

#[derive(Debug)]
pub struct Acquired {
    byte: u8,
}

impl Client {
    /// It is a fifo, since a pipe can't be opened again on every unix, but
    /// children only get its fds, for make < 4.4.
    pub fn new(limit: usize) -> io::Result<Self> {
        Ok(Self {
            // Dropping the `Fifo` removes it.
            fifo: None,
            ..Self::new_fifo(limit)?
        })
    }

    pub fn new_fifo(limit: usize) -> io::Result<Self> {
        // I don't think the character written here matters, but I could be
        // wrong!
        const BUFFER: [u8; 128] = [b'|'; 128];

        let fifo = Fifo::create()?;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo.path)?;

        let mut left = limit;
        while left > 0 {
            let n = left.min(BUFFER.len());
            file.write_all(&BUFFER[..n]).map_err(|err| {
                if err.kind() == io::ErrorKind::WouldBlock {
                    io::Error::new(
                        err.kind(),
                        format!("limit {} is beyond the jobserver fifo's capacity", limit),
                    )
                } else {
                    err
                }
            })?;
            left -= n;
        }

        // `file` keeps the tokens in the fifo until this has opened it.
        Self::open_fifo(fifo)
    }

    #[cfg(all(test, feature = "tokio"))]
    pub fn new_shared_pipe(limit: usize) -> io::Result<Self> {
        let (read, mut write) = io::pipe()?;
        write.write_all(&vec![b'+'; limit])?;

        let child_fds = ChildFds::Inherited {
            read: read.as_raw_fd(),
            write: write.as_raw_fd(),
        };
        Ok(Self {
            read: OwnedFd::from(read).into(),
            write: OwnedFd::from(write).into(),
            nonblocking: false,
            child_fds,
            fifo: None,
        })
    }

    fn open_fifo(fifo: Fifo) -> io::Result<Self> {
        // With `O_NONBLOCK` this doesn't wait for somebody to open the other end.
        let read = open_nonblocking(&fifo.path)?;

        Ok(Self {
            read,
            write: OpenOptions::new().write(true).open(&fifo.path)?,
            nonblocking: true,
            child_fds: ChildFds::Fifo {
                read: File::open(&fifo.path)?,
            },
            fifo: Some(fifo),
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
        if !fs::metadata(path).ok()?.file_type().is_fifo() {
            return None;
        }

        Self::open_fifo(Fifo {
            path: path.into(),
            owned: false,
        })
        .ok()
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

        let child_fds = ChildFds::Inherited { read, write };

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

        // On Linux, opening `/dev/fd/$fd` creates a new open file description,
        // so `O_NONBLOCK` on it doesn't affect other processes.
        //
        // On macOS, it seems to be the same as `File::try_clone`.
        //
        // I tested this on macOS 14 and Linux 6.5.13
        let private = if cfg!(any(target_os = "linux", target_os = "android")) {
            open_nonblocking(format!("/dev/fd/{}", read.as_raw_fd()).as_ref()).ok()
        } else {
            None
        };
        let nonblocking = private.is_some();
        let read = private.unwrap_or(read);

        Some(Self {
            read,
            write,
            nonblocking,
            child_fds,
            fifo: None,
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

    /// It may block unless `can_try_acquire`.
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
    /// opened itself are close-on-exec, so a `pre_exec` hook clears that in
    /// the child. `cmd` may be spawned again later, even after every `Client`
    /// is dropped, so the hook keeps `self` alive for as long as `cmd` lives:
    /// otherwise the fd numbers could name unrelated files by then, or
    /// nothing at all.
    pub fn configure<Cmd: Command>(self: &Arc<Self>, cmd: &mut Cmd, fifo_as_fds: bool) -> OsString {
        if let (Some(fifo), false) = (&self.fifo, fifo_as_fds) {
            let mut value = OsString::from("-j --jobserver-auth=fifo:");
            value.push(fifo.path.as_os_str());
            return value;
        }

        let (read, write, ours) = match &self.child_fds {
            ChildFds::Fifo { read } => (read.as_raw_fd(), self.write.as_raw_fd(), true),
            ChildFds::Inherited { read, write } => (*read, *write, false),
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

    pub fn can_try_acquire(&self) -> bool {
        self.nonblocking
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

fn open_nonblocking(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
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

    /// It would break make < 4.4.
    #[test]
    fn others_never_see_o_nonblock() {
        let is_nonblocking = |file: &File| get_fd_flags(file).unwrap() & libc::O_NONBLOCK != 0;

        let (read, write) = io::pipe().unwrap();
        let var = format!("{},{}", read.as_raw_fd(), write.as_raw_fd());
        let read = File::from(OwnedFd::from(read));
        let inherited = unsafe { Client::open(var.as_bytes()) }.unwrap();
        assert_eq!(is_nonblocking(&inherited.read), inherited.can_try_acquire());
        assert!(!is_nonblocking(&read));
        #[cfg(target_os = "linux")]
        assert!(inherited.can_try_acquire());

        let created = Client::new(1).unwrap();
        let ChildFds::Fifo { read } = &created.child_fds else {
            panic!("{:?}", created);
        };
        assert!(is_nonblocking(&created.read) && created.can_try_acquire());
        assert!(!is_nonblocking(read) && !is_nonblocking(&created.write));
    }
}
