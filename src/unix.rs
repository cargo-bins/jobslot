use std::{
    convert::TryInto,
    ffi::{OsStr, OsString},
    fmt::Write as _,
    fs::{self, File},
    io::{self, Read, Write},
    mem::{ManuallyDrop, MaybeUninit},
    os::unix::{ffi::OsStrExt, prelude::*},
    path::{Path, PathBuf},
    sync::Arc,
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

    pub fn get_fifo(&self) -> Option<&Path> {
        if let ClientCreationArg::Fifo(path) = &self.creation_arg {
            Some(path)
        } else {
            None
        }
    }

    /// Makes the children `cmd` spawns able to reach this jobserver, and
    /// returns the `MAKEFLAGS` value that tells them how.
    ///
    /// A fifo is passed by its path, unless `fifo_as_fds`. Fds this client
    /// holds itself are close-on-exec, so a `pre_exec` hook clears that in
    /// the child. `cmd` may be spawned again later, even after every `Client`
    /// is dropped, so the hook keeps `owner` (the client holding the fds)
    /// alive for as long as `cmd` lives: otherwise the fd numbers could name
    /// unrelated files by then, or nothing at all.
    pub fn configure<Cmd, T>(&self, cmd: &mut Cmd, owner: &Arc<T>, fifo_as_fds: bool) -> OsString
    where
        Cmd: Command,
        T: Send + Sync + 'static,
    {
        let (read, write, ours) = match &self.creation_arg {
            ClientCreationArg::Fifo(path) if !fifo_as_fds => {
                let mut value = OsString::from("-j --jobserver-auth=fifo:");
                value.push(path.as_os_str());
                return value;
            }
            ClientCreationArg::Fifo(_) => (self.read.as_raw_fd(), self.write.as_raw_fd(), true),
            // Inherited fds are expected to stay open across exec.
            ClientCreationArg::Fds { read, write } => (*read, *write, self.owns),
        };

        if ours {
            let owner = owner.clone();
            let f = move || {
                let _ = &owner;
                set_cloexec(read, false)?;
                set_cloexec(write, false)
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

    // Atomically-create-with-cloexec on Linux, which has had pipe2 since
    // 2.6.27, older than any kernel Rust supports.
    #[cfg(target_os = "linux")]
    cvt(unsafe { libc::pipe2(pipes.as_mut_ptr(), libc::O_CLOEXEC) })?;

    #[cfg(not(target_os = "linux"))]
    {
        cvt(unsafe { libc::pipe(pipes.as_mut_ptr()) })?;

        set_cloexec(pipes[0], true)?;
        set_cloexec(pipes[1], true)?;
    }

    Ok(pipes)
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
