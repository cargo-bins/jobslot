use std::{
    env,
    ffi::{CString, OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt, prelude::*},
    path::{Path, PathBuf},
    sync::Arc,
};

use libc::c_int;

use crate::{create_with_random_name, Command};

#[cfg(feature = "tokio")]
mod async_client;
#[cfg(feature = "tokio")]
pub use async_client::AsyncClient;
#[cfg(feature = "tokio")]
mod cancellable_read;

#[derive(Debug)]
struct FifoPath {
    path: Box<Path>,
    /// Whether this client created the fifo, so it has to remove it.
    owned: bool,
}

impl FifoPath {
    fn create() -> io::Result<Self> {
        let dir = fifo_dir(env::temp_dir());

        create_with_random_name("__rust_jobslot_fifo_", |name| {
            let path = dir.join(name).into_boxed_path();

            let c_path = CString::new(path.as_os_str().as_bytes())?;
            cvt(unsafe { libc::mkfifo(c_path.as_ptr(), libc::S_IRUSR | libc::S_IWUSR) })?;
            Ok(Self { path, owned: true })
        })
    }
}

impl Drop for FifoPath {
    fn drop(&mut self) {
        if self.owned {
            fs::remove_file(&self.path).ok();
        }
    }
}

#[derive(Debug)]
enum Source {
    Fifo(FifoPath),
    /// The numbers of the fds this process inherited. They are open across
    /// exec, so children inherit them too.
    Inherited {
        read: RawFd,
        write: RawFd,
    },
}

#[derive(Debug)]
pub struct Client {
    /// Without `O_NONBLOCK`, which would break make < 4.4 if it uses the same
    /// open file description.
    read: File,
    write: File,
    /// Has an open file description of its own. `None` if the inherited pipe
    /// can't be opened again.
    non_blocking_read: Option<File>,
    source: Source,
}

#[derive(Debug)]
pub struct Acquired {
    byte: u8,
}

impl Client {
    /// It is a fifo, since a pipe can't be opened again on every unix.
    pub fn new(limit: usize) -> io::Result<Self> {
        // I don't think the character written here matters, but I could be
        // wrong!
        const BUFFER: [u8; 128] = [b'|'; 128];

        let fifo = FifoPath::create()?;
        let mut file = non_blocking_options().write(true).open(&fifo.path)?;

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

    /// Like fds from another process where opening them again fails
    #[cfg(all(test, feature = "tokio"))]
    pub fn new_shared(limit: usize, fifo: bool) -> io::Result<Self> {
        let (read, mut write) = if fifo {
            let fifo = FifoPath::create()?;
            let write = File::options().read(true).write(true).open(&fifo.path)?;
            (File::open(&fifo.path)?, write)
        } else {
            let (read, write) = io::pipe()?;
            (OwnedFd::from(read).into(), OwnedFd::from(write).into())
        };
        write.write_all(&vec![b'+'; limit])?;

        let source = Source::Inherited {
            read: read.as_raw_fd(),
            write: write.as_raw_fd(),
        };
        Ok(Self {
            read,
            write,
            non_blocking_read: None,
            source,
        })
    }

    fn open_fifo(fifo: FifoPath) -> io::Result<Self> {
        let open = |options: &mut OpenOptions| {
            let file = options.open(&fifo.path)?;
            // It may have been replaced after `from_fifo` checked it.
            if is_pipe(&file)? {
                Ok(file)
            } else {
                Err(io::Error::from(io::ErrorKind::InvalidInput))
            }
        };

        // With `O_NONBLOCK` this doesn't wait for somebody to open the other
        // end, and then the others don't, either.
        let non_blocking_read = open(&mut non_blocking_options())?;
        let write = open(File::options().write(true))?;
        let read = open(File::options().read(true))?;

        Ok(Self {
            read,
            write,
            non_blocking_read: Some(non_blocking_read),
            source: Source::Fifo(fifo),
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

        Self::open_fifo(FifoPath {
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

        let source = Source::Inherited { read, write };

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

        if !is_pipe(&read).ok()?
            || !is_pipe(&write).ok()?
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
        let non_blocking_read = if cfg!(any(target_os = "linux", target_os = "android")) {
            let path = format!("/dev/fd/{}", read.as_raw_fd());
            non_blocking_options().open(path).ok()
        } else {
            None
        };

        Some(Self {
            read,
            write,
            non_blocking_read,
            source,
        })
    }

    pub fn acquire(&self) -> io::Result<Acquired> {
        loop {
            match Self::acquire_allow_interrupts(&self.read) {
                Ok(Some(token)) => return Ok(token),
                // Somebody else set `O_NONBLOCK`.
                Ok(None) => {
                    poll_readable(&self.read, -1)?;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => (),
                Err(err) => return Err(err),
            }
        }
    }

    /// Like `acquire`, but fails if a signal interrupts it, and returns `None`
    /// if somebody else set `O_NONBLOCK` and there is no token.
    fn acquire_allow_interrupts(mut read: &File) -> io::Result<Option<Acquired>> {
        read_token(|buf| read.read(buf))
    }

    /// Fails with `Unsupported` if it would block. This has no message, since
    /// `AsyncClient` handles it, and a message needs an allocation.
    pub fn try_acquire(&self) -> io::Result<Option<Acquired>> {
        loop {
            let result = read_token(|buf| match &self.non_blocking_read {
                Some(file) => (&*file).read(buf),
                None => read_nowait(&self.read, buf),
            });
            match result {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => (),
                result => return result,
            }
        }
    }

    /// To wait for until `try_acquire` may get a token
    pub fn read_file(&self) -> &File {
        self.non_blocking_read.as_ref().unwrap_or(&self.read)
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
        // Unlike `write`, it retries if a signal interrupts it.
        (&self.write).write_all(&[byte])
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
        let (read, write) = match &self.source {
            Source::Fifo(fifo) if !fifo_as_fds => {
                let mut value = OsString::from("-j --jobserver-auth=fifo:");
                value.push(fifo.path.as_os_str());
                return value;
            }
            Source::Fifo(_) => {
                let client = self.clone();
                let f = move || {
                    clear_cloexec(client.read.as_raw_fd())?;
                    clear_cloexec(client.write.as_raw_fd())
                };
                unsafe { cmd.pre_exec(f) };
                (self.read.as_raw_fd(), self.write.as_raw_fd())
            }
            Source::Inherited { read, write } => (*read, *write),
        };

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

fn non_blocking_options() -> OpenOptions {
    let mut options = File::options();
    options.read(true).custom_flags(libc::O_NONBLOCK);
    options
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

fn is_pipe(file: &File) -> io::Result<bool> {
    Ok(file.metadata()?.file_type().is_fifo())
}

/// Like `read`, but never blocks, even without `O_NONBLOCK`.
///
/// It is unsupported before Linux 6.4, and for a fifo.
#[cfg(target_os = "linux")]
fn read_nowait(file: &File, buf: &mut [u8]) -> io::Result<usize> {
    let iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    // The offset is -1, since a pipe has none. It takes two arguments.
    let offset: libc::c_long = -1;
    // `libc::preadv2` would need glibc 2.26.
    let n = unsafe {
        libc::syscall(
            libc::SYS_preadv2,
            file.as_raw_fd(),
            &raw const iov,
            1 as libc::c_ulong,
            offset,
            offset,
            libc::RWF_NOWAIT,
        )
    };
    n.try_into().map_err(|_| io::Error::last_os_error())
}

/// Like `read`, but never blocks, even without `O_NONBLOCK`.
#[cfg(target_os = "dragonfly")]
fn read_nowait(file: &File, buf: &mut [u8]) -> io::Result<usize> {
    const O_FNONBLOCKING: c_int = 0x80000;
    extern "C" {
        fn extpread(
            fd: c_int,
            buf: *mut libc::c_void,
            nbytes: libc::size_t,
            flags: c_int,
            offset: libc::off_t,
        ) -> libc::ssize_t;
    }

    // The offset is -1, since a pipe has none.
    let n = unsafe {
        extpread(
            file.as_raw_fd(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            O_FNONBLOCKING,
            -1,
        )
    };
    n.try_into().map_err(|_| io::Error::last_os_error())
}

#[cfg(not(any(target_os = "linux", target_os = "dragonfly")))]
fn read_nowait(_: &File, _: &mut [u8]) -> io::Result<usize> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Returns `None` if `read` would block.
fn read_token(read: impl FnOnce(&mut [u8]) -> io::Result<usize>) -> io::Result<Option<Acquired>> {
    let mut buf = [0];
    match read(&mut buf) {
        Ok(1) => Ok(Some(Acquired { byte: buf[0] })),
        Ok(_) => Err(io::ErrorKind::UnexpectedEof.into()),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(err) => Err(err),
    }
}

/// Waits until reading from `file` returns something, which may also be an
/// error. Returns whether it does.
///
/// `timeout` is in ms, a negative one means forever.
fn poll_readable(file: &File, timeout: c_int) -> io::Result<bool> {
    let mut fd = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        match cvt(unsafe { libc::poll(&raw mut fd, 1, timeout) }) {
            Ok(n) => break Ok(n != 0),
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
        let created = Client::new(1).unwrap();

        for file in [&read, &inherited.read, &created.read, &created.write] {
            assert!(!is_nonblocking(file));
        }
        if cfg!(target_os = "linux") {
            assert!(is_nonblocking(
                inherited.non_blocking_read.as_ref().unwrap()
            ));
        }
        assert!(is_nonblocking(created.non_blocking_read.as_ref().unwrap()));
    }

    /// `extpread` works for a pipe and a fifo.
    #[cfg(all(target_os = "dragonfly", feature = "tokio"))]
    #[test]
    fn try_acquire_from_shared_fds() {
        for fifo in [false, true] {
            let client = Client::new_shared(1, fifo).unwrap();
            assert!(client.try_acquire().unwrap().is_some());
            assert!(client.try_acquire().unwrap().is_none());
        }
    }

    #[test]
    fn only_a_fifo_is_a_fifo() {
        let fifo = FifoPath::create().unwrap();
        assert!(Client::from_fifo(&fifo.path).is_some());

        // As if it was replaced after the check
        fs::remove_file(&fifo.path).unwrap();
        File::create_new(&fifo.path).unwrap();
        assert!(Client::from_fifo(&fifo.path).is_none());
        Client::open_fifo(fifo).unwrap_err();
    }
}
