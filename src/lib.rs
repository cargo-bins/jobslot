//! An implementation of the GNU make jobserver.
//!
//! This crate is an implementation, in Rust, of the GNU `make` jobserver for
//! CLI tools that are interoperating with make or otherwise require some form
//! of parallelism limiting across process boundaries. This was originally
//! written for usage in Cargo to both (a) work when `cargo` is invoked from
//! `make` (using `make`'s jobserver) and (b) work when `cargo` invokes build
//! scripts, exporting a jobserver implementation for `make` processes to
//! transitively use.
//!
//! The jobserver implementation can be found in [detail online][docs] but
//! basically boils down to a cross-process semaphore. On Unix this is
//! implemented with the `pipe` syscall and read/write ends of a pipe and on
//! Windows this is implemented literally with IPC semaphores.
//!
//! Starting from GNU `make` version 4.4, named pipe becomes the default way
//! in communication on Unix, which is supported by this crate.
//!
//! However, [`Client::new`] still creates an anonymous pipe passed by fds to
//! keep backwards compatibility with existing programs, e.g. make < 4.4.
//! On unixes other than Linux it is a fifo in [`env::temp_dir`] that is removed
//! as soon as it is open, since a pipe can't be opened again there to get file
//! descriptors that don't share `O_NONBLOCK` with children.
//!
//! To create a new fifo on unix, use [`Client::new_with_fifo`].
//! [`Client::configure`] passes a fifo by its path, unless
//! [`JobserverConfig::fifo_as_fds`] is set.
//!
//! The jobserver protocol in `make` also dictates when tokens are acquired to
//! run child work, and clients using this crate should take care to implement
//! such details to ensure correct interoperation with `make` itself.
//!
//! ## Differences from `jobserver`
//!
//!  - [`Client::new_with_fifo`] creates a named pipe, and [`JobserverConfig`]
//!    says which environment variables to set and how to pass a named pipe
//!  - Works with `tokio::process::Command` or any other type that implements
//!    [`Command`]
//!  - `AsyncAcquireClient` waits for a token without blocking the thread
//!  - [`TryAcquireClient`] and `AsyncAcquireClient` replace the helper thread,
//!    and never need a signal handler
//!
//! ## Examples
//!
//! Connect to a jobserver that was set up by `make` or a different process:
//!
//! ```no_run
//! use jobslot::Client;
//!
//! // See API documentation for why this is `unsafe`
//! let client = match unsafe { Client::from_env() } {
//!     Some(client) => client,
//!     None => panic!("client not configured"),
//! };
//! ```
//!
//! Acquire and release token from a jobserver:
//!
//! ```no_run
//! use jobslot::Client;
//!
//! let client = unsafe { Client::from_env().unwrap() };
//! let token = client.acquire().unwrap(); // blocks until it is available
//! drop(token); // releases the token when the work is done
//! ```
//!
//! Create a new jobserver and configure a child process to have access:
//!
//! ```
//! use std::process::Command;
//! use jobslot::{Client, CommandExt, JobserverConfig};
//!
//! let client = Client::new(4).expect("failed to create jobserver");
//! let config = JobserverConfig::new().make(true);
//! let child = Command::new("make")
//!     .configure_jobserver(&client, &config)
//!     .spawn()
//!     .unwrap();
//! ```
//!
//! ## Features
//!
//!  - tokio: This would enable `AsyncAcquireClient` on unix (it needs no
//!    feature elsewhere) and support of `tokio::process::Command`.
//!    You would be able to write:
//!
//!    ```
//!    use tokio::process::Command;
//!    use jobslot::{Client, CommandExt, JobserverConfig};
//!
//!    # #[tokio::main]
//!    # async fn main() {
//!    let client = Client::new(4).expect("failed to create jobserver");
//!    let config = JobserverConfig::new().make(true);
//!    let child = Command::new("make")
//!        .configure_jobserver(&client, &config)
//!        .spawn()
//!        .unwrap();
//!    # }
//!    ```
//!
//! ## Caveats
//!
//! This crate makes no attempt to release tokens back to a jobserver on
//! abnormal exit of a process. If a process which acquires a token is killed
//! with ctrl-c or some similar signal then tokens will not be released and the
//! jobserver may be in a corrupt state.
//!
//! Note that this is typically ok as ctrl-c means that an entire build process
//! is being torn down, but it's worth being aware of at least!
//!
//! ## Windows caveats
//!
//! There appear to be two implementations of `make` on Windows. On MSYS2 one
//! typically comes as `mingw32-make` and the other as `make` itself. I'm not
//! personally too familiar with what's going on here, but for jobserver-related
//! information the `mingw32-make` implementation uses Windows semaphores
//! whereas the `make` program does not. The `make` program appears to use file
//! descriptors and I'm not really sure how it works, so this crate is not
//! compatible with `make` on Windows. It is, however, compatible with
//! `mingw32-make`.
//!
//! [docs]: http://make.mad-scientist.net/papers/jobserver-implementation/

#![deny(missing_docs, missing_debug_implementations)]
// only enables the nightly `doc_cfg` feature when
// the `docsrs` configuration attribute is defined
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::{env, error::Error as StdError, ffi, fmt, io, mem::DropGuard, ops, process, sync::Arc};

cfg_select! {
    unix => {
        #[path = "unix.rs"]
        mod imp;
    }
    windows => {
        #[path = "windows.rs"]
        mod imp;
    }
    _ => {
        #[path = "wasm.rs"]
        mod imp;
    }
}

#[cfg(any(feature = "tokio", not(unix)))]
mod async_client;
#[cfg(any(feature = "tokio", not(unix)))]
pub use async_client::AsyncAcquireClient;
#[cfg(any(all(unix, feature = "tokio"), windows))]
mod waiters;

/// Command that can be accepted by this crate.
pub trait Command {
    /// Inserts or updates an environment variable mapping.
    fn env<K, V>(&mut self, key: K, val: V) -> &mut Self
    where
        K: AsRef<ffi::OsStr>,
        V: AsRef<ffi::OsStr>;

    /// Removes an environment variable mapping.
    fn env_remove<K: AsRef<ffi::OsStr>>(&mut self, key: K) -> &mut Self;

    /// Schedules a closure to be run just before the exec function is invoked.
    ///
    /// Check [`std::os::unix::process::CommandExt::pre_exec`]
    /// for more information.
    ///
    /// # Safety
    ///
    /// Same as [`std::os::unix::process::CommandExt::pre_exec`].
    #[cfg(unix)]
    unsafe fn pre_exec<F>(&mut self, f: F) -> &mut Self
    where
        F: FnMut() -> io::Result<()> + Send + Sync + 'static;
}
impl Command for process::Command {
    fn env<K, V>(&mut self, key: K, val: V) -> &mut Self
    where
        K: AsRef<ffi::OsStr>,
        V: AsRef<ffi::OsStr>,
    {
        process::Command::env(self, key.as_ref(), val.as_ref())
    }

    fn env_remove<K: AsRef<ffi::OsStr>>(&mut self, key: K) -> &mut Self {
        process::Command::env_remove(self, key.as_ref())
    }

    #[cfg(unix)]
    unsafe fn pre_exec<F>(&mut self, f: F) -> &mut Self
    where
        F: FnMut() -> io::Result<()> + Send + Sync + 'static,
    {
        use std::os::unix::process::CommandExt;
        CommandExt::pre_exec(self, f)
    }
}
#[cfg(feature = "tokio")]
impl Command for tokio::process::Command {
    fn env<K, V>(&mut self, key: K, val: V) -> &mut Self
    where
        K: AsRef<ffi::OsStr>,
        V: AsRef<ffi::OsStr>,
    {
        tokio::process::Command::env(self, key.as_ref(), val.as_ref())
    }

    fn env_remove<K: AsRef<ffi::OsStr>>(&mut self, key: K) -> &mut Self {
        tokio::process::Command::env_remove(self, key.as_ref())
    }

    #[cfg(unix)]
    unsafe fn pre_exec<F>(&mut self, f: F) -> &mut Self
    where
        F: FnMut() -> io::Result<()> + Send + Sync + 'static,
    {
        tokio::process::Command::pre_exec(self, f)
    }
}
impl<T: Command> Command for &mut T {
    fn env<K, V>(&mut self, key: K, val: V) -> &mut Self
    where
        K: AsRef<ffi::OsStr>,
        V: AsRef<ffi::OsStr>,
    {
        (*self).env(key.as_ref(), val.as_ref());
        self
    }

    fn env_remove<K: AsRef<ffi::OsStr>>(&mut self, key: K) -> &mut Self {
        (*self).env_remove(key.as_ref());
        self
    }

    #[cfg(unix)]
    unsafe fn pre_exec<F>(&mut self, f: F) -> &mut Self
    where
        F: FnMut() -> io::Result<()> + Send + Sync + 'static,
    {
        (*self).pre_exec(f);
        self
    }
}

/// Says which environment variables [`Client::configure`] sets and how it
/// passes the jobserver.
///
/// By default it sets only `CARGO_MAKEFLAGS`, which is what `cargo` reads,
/// and passes a fifo by its path.
#[derive(Clone, Debug)]
#[must_use = "it does nothing until it is passed to `Client::configure`"]
pub struct JobserverConfig {
    cargo: bool,
    make: bool,
    envs: Vec<ffi::OsString>,
    fifo_as_fds: bool,
}

impl Default for JobserverConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl JobserverConfig {
    /// Sets only `CARGO_MAKEFLAGS` and passes a fifo by its path.
    pub const fn new() -> Self {
        Self {
            cargo: true,
            make: false,
            envs: Vec::new(),
            fifo_as_fds: false,
        }
    }

    /// Whether to set `CARGO_MAKEFLAGS`, which `cargo` reads. On by default.
    ///
    /// If this is off, `CARGO_MAKEFLAGS` is removed from the child's
    /// environment: programs that use this crate or `jobserver` read it before
    /// `MAKEFLAGS`, so they would use the jobserver it names instead.
    pub fn cargo(mut self, cargo: bool) -> Self {
        self.cargo = cargo;
        self
    }

    /// Whether to set `MAKEFLAGS` and `MFLAGS`, which `make` reads. Off by
    /// default.
    pub fn make(mut self, make: bool) -> Self {
        self.make = make;
        self
    }

    /// Also sets the environment variable `name`.
    pub fn extra_env(mut self, name: impl Into<ffi::OsString>) -> Self {
        self.envs.push(name.into());
        self
    }

    /// Whether to pass a fifo jobserver as the client's file descriptors
    /// instead of its path, for programs that don't understand
    /// `--jobserver-auth=fifo:PATH`, e.g. make < 4.4. Off by default.
    ///
    /// Passing fds needs a `pre_exec` hook, so `Command` can't use
    /// `posix_spawn`. It does nothing for a jobserver that isn't a fifo.
    ///
    /// The child then shares the open fifo with this process, including
    /// `O_NONBLOCK`. [`Client::into_try_acquire_client`] doesn't refuse a
    /// fifo client, so don't hold a [`TryAcquireClient`] or an
    /// `AsyncAcquireClient` while children that may run make < 4.4 are running:
    /// it breaks if it gets nonblocking fds.
    pub fn fifo_as_fds(mut self, fifo_as_fds: bool) -> Self {
        self.fifo_as_fds = fifo_as_fds;
        self
    }

    fn envs(&self) -> impl Iterator<Item = &ffi::OsStr> {
        let cargo: &[&str] = if self.cargo {
            &["CARGO_MAKEFLAGS"]
        } else {
            &[]
        };
        let make: &[&str] = if self.make {
            &["MAKEFLAGS", "MFLAGS"]
        } else {
            &[]
        };
        cargo
            .iter()
            .chain(make)
            .map(ffi::OsStr::new)
            .chain(self.envs.iter().map(ffi::OsString::as_os_str))
    }
}

/// Configures a [`Command`] to give the processes it spawns access to a
/// jobserver, like [`Client::configure`].
///
/// To use it next to `std::os::unix::process::CommandExt`, import it
/// as `use jobslot::CommandExt as _;`.
pub trait CommandExt: Command + Sized {
    /// Same as [`Client::configure`].
    fn configure_jobserver(&mut self, client: &Client, config: &JobserverConfig) -> &mut Self {
        client.configure(self, config);
        self
    }
}

impl<T: Command> CommandExt for T {}

/// A client of a jobserver
///
/// This structure is the main type exposed by this library, and is where
/// interaction to a jobserver is configured through. Clients are either created
/// from scratch in which case the internal semaphore is initialized on the spot,
/// or a client is created from the environment to connect to a jobserver
/// already created.
///
/// Some usage examples can be found in the crate documentation for using a
/// client.
///
/// Note that a `Client` implements the `Clone` trait, and all instances of a
/// `Client` refer to the same jobserver instance.
#[derive(Clone, Debug)]
pub struct Client(Arc<imp::Client>);

impl Client {
    /// Creates a new jobserver initialized with the given parallelism limit.
    ///
    /// A client to the jobserver created will be returned. This client will
    /// allow at most `limit` tokens to be acquired from it in parallel. More
    /// calls to `acquire` will cause the calling thread to block.
    ///
    /// In the jobserver protocol, every process has one token implicitly, which
    /// it neither acquires nor releases. So a child process that is given a
    /// jobserver with `limit` tokens runs up to `limit + 1` jobs. To run only
    /// `limit` jobs in total, acquire a token for each child process and hold
    /// it for as long as the child runs.
    ///
    /// Note that the created `Client` is not automatically inherited into
    /// spawned child processes from this program. Manual usage of the
    /// `configure` function is required for a child process to have access to a
    /// job server.
    ///
    /// # Examples
    ///
    /// ```
    /// use jobslot::Client;
    ///
    /// let client = Client::new(4).expect("failed to create jobserver");
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error if any I/O error happens when attempting to create the
    /// jobserver client.
    pub fn new(limit: usize) -> io::Result<Self> {
        imp::Client::new(limit).map(Self::new_inner)
    }

    /// Same as [`Client::new`] except that it will create a named fifo on
    /// unix, which [`Client::configure`] passes by its path instead of fds.
    ///
    /// The fifo is created in [`env::temp_dir`], or in `/tmp` if that path is
    /// relative or has characters that are special in `MAKEFLAGS`.
    pub fn new_with_fifo(limit: usize) -> io::Result<Self> {
        #[cfg(unix)]
        {
            imp::Client::new_fifo(limit).map(Self::new_inner)
        }
        #[cfg(not(unix))]
        {
            Self::new(limit)
        }
    }

    fn new_inner(inner: imp::Client) -> Self {
        Self(Arc::new(inner))
    }

    /// Attempts to connect to the jobserver specified in this process's
    /// environment.
    ///
    /// When a `make` executable calls a child process it will configure the
    /// environment of the child to ensure that it has handles to the jobserver
    /// it's passing down. This function will attempt to look for these details
    /// and connect to the jobserver.
    ///
    /// Note that the created `Client` is not automatically inherited into
    /// spawned child processes from this program. Manual usage of the
    /// [`Client::configure`]
    /// function is required for a child process to have access to a job server.
    ///
    /// # Return value
    ///
    /// If a jobserver was found in the environment and it looks correct then
    /// `Some` of the connected client will be returned. If no jobserver was
    /// found then `None` will be returned.
    ///
    /// Note that on Unix, a jobserver can be passed as `pipe` file descriptors
    /// that are inherited from the parent process. This function leaves them as
    /// they are, so all children of this process inherit them, configured or
    /// not.
    ///
    /// # Safety
    ///
    /// This function is `unsafe` to call on Unix specifically as it
    /// transitively requires usage of the `from_raw_fd` function, which is
    /// itself unsafe in some circumstances.
    ///
    /// It's recommended to call this function very early in the lifetime of a
    /// program before any other file descriptors are opened. That way you can
    /// make sure to take ownership properly of the file descriptors passed
    /// down, if any.
    ///
    /// Note, though, that on Windows and Unix it should be safe to
    /// call this function any number of times.
    pub unsafe fn from_env() -> Option<Self> {
        let var = env::var_os("CARGO_MAKEFLAGS")
            .or_else(|| env::var_os("MAKEFLAGS"))
            .or_else(|| env::var_os("MFLAGS"))?;

        let var = cfg_select! {
            unix => { std::os::unix::ffi::OsStrExt::as_bytes(var.as_os_str()) }
            _ => { var.to_str()?.as_bytes() }
        };
        let makeflags = var.split(u8::is_ascii_whitespace);

        // `--jobserver-auth=` is the only documented makeflags.
        // `--jobserver-fds=` is actually an internal only makeflags, so we should
        // always prefer `--jobserver-auth=`.
        //
        // Also, according to doc of makeflags, if there are multiple `--jobserver-auth=`
        // the last one is used
        if let Some(flag) = makeflags
            .clone()
            .filter_map(|s| s.strip_prefix(b"--jobserver-auth="))
            .next_back()
        {
            imp::Client::open(flag)
        } else {
            imp::Client::open(
                makeflags
                    .filter_map(|s| s.strip_prefix(b"--jobserver-fds="))
                    .next_back()?,
            )
        }
        .map(Self::new_inner)
    }

    /// Acquires a token from this jobserver client.
    ///
    /// This function will block the calling thread until a new token can be
    /// acquired from the jobserver.
    ///
    /// # Return value
    ///
    /// On successful acquisition of a token an instance of `Acquired` is
    /// returned. This structure, when dropped, will release the token back to
    /// the jobserver. It's recommended to avoid leaking this value.
    ///
    /// # Errors
    ///
    /// If an I/O error happens while acquiring a token then this function will
    /// return immediately with the error. If an error is returned then a token
    /// was not acquired.
    pub fn acquire(&self) -> io::Result<Acquired> {
        let data = self.0.acquire()?;
        Ok(Acquired::new(self, data))
    }

    /// Returns amount of tokens in the read-side pipe.
    ///
    /// # Return value
    ///
    /// Number of bytes available to be read from the jobserver pipe
    ///
    /// # Errors
    ///
    /// Underlying errors from the ioctl will be passed up.
    pub fn available(&self) -> io::Result<usize> {
        self.0.available()
    }

    /// Configures `cmd` so that the processes it spawns have access to this
    /// client's jobserver, as `config` says.
    ///
    /// This is required for a child process to inherit the jobserver. If
    /// `cmd` is not configured, then `Client::from_env` will return `None` in
    /// the child process (or the equivalent of `Child::from_env` that `make`
    /// uses).
    ///
    /// The configuration stays on `cmd`, so every process it spawns is told
    /// about the jobserver, however often it is spawned.
    ///
    /// ## Platform-specific behavior
    ///
    /// On Unix, for a pipe this client created (with [`Client::new`], or a
    /// fifo passed as fds), this also lets the two file descriptors be
    /// inherited by the child, and `cmd` keeps them open for as long as it
    /// lives, even after every `Client` is dropped. That needs a `pre_exec`
    /// hook, so `Command` can't use `posix_spawn`.
    ///
    /// `cmd` does not keep a fifo passed by its path (the default for
    /// [`Client::new_with_fifo`], whose fifo is removed when the last `Client`
    /// is dropped) or a Windows semaphore alive: keep a `Client` until the
    /// children no longer need the jobserver.
    ///
    /// If `config` sets no environment variable, this does nothing. Otherwise
    /// it removes `CARGO_MAKEFLAGS` if `config` doesn't set it, see
    /// [`JobserverConfig::cargo`].
    ///
    /// On platforms other than Unix and Windows this panics, unless `config`
    /// sets no environment variable.
    pub fn configure<Cmd: Command>(&self, cmd: &mut Cmd, config: &JobserverConfig) {
        if config.envs().next().is_none() {
            return;
        }
        let value = self.0.configure(cmd, config.fifo_as_fds);
        if !config.cargo {
            cmd.env_remove("CARGO_MAKEFLAGS");
        }
        for env in config.envs() {
            cmd.env(env, &value);
        }
    }

    /// Blocks the current thread until a token is acquired.
    ///
    /// This is the same as `acquire`, except that it doesn't return an RAII
    /// helper. If successful the process will need to guarantee that
    /// `release_raw` is called in the future.
    pub fn acquire_raw(&self) -> io::Result<()> {
        self.0.acquire()?;
        Ok(())
    }

    /// Releases a jobserver token back to the original jobserver.
    ///
    /// This is intended to be paired with `acquire_raw` if it was called, but
    /// in some situations it could also be called to relinquish a process's
    /// implicit token temporarily which is then re-acquired later.
    pub fn release_raw(&self) -> io::Result<()> {
        self.0.release(None)?;
        Ok(())
    }

    /// Get [`TryAcquireClient`], which supports non-blocking acquire.
    ///
    /// Once this function is called, on unix, `O_NONBLOCK` will be set on the
    /// jobserver until the last instance of [`TryAcquireClient`] is dropped.
    ///
    /// # Errors
    ///
    /// It returns [`IntoTryAcquireClientError::IncompatibleWithOlderMake`] on
    /// unix, if other processes that use the jobserver would see `O_NONBLOCK`,
    /// too. That is the case for an anonymous pipe from another process, except
    /// on Linux, where this crate can open it again to get file descriptors of
    /// its own. [`Client::new`] falls back to such a pipe if it can't create a
    /// fifo or if `limit` is beyond a fifo's capacity.
    ///
    /// A fifo client isn't refused, but a fifo passed to children as fds
    /// ([`JobserverConfig::fifo_as_fds`]) shares `O_NONBLOCK` with them, which
    /// breaks make < 4.4.
    pub fn into_try_acquire_client(self) -> Result<TryAcquireClient, IntoTryAcquireClientError> {
        let shares_flags = self.0.shares_flags();
        let client = self.set_nonblocking()?;

        if shares_flags {
            Err(IntoTryAcquireClientError::IncompatibleWithOlderMake(client))
        } else {
            Ok(client)
        }
    }

    fn set_nonblocking(self) -> io::Result<TryAcquireClient> {
        self.0.start_try_acquire()?;
        Ok(TryAcquireClient(DropGuard::new(self, |client| {
            let _ = client.0.stop_try_acquire();
        })))
    }
}

/// An acquired token from a jobserver.
///
/// This token will be released back to the jobserver when it is dropped and
/// otherwise represents the ability to spawn off another thread of work.
#[derive(Debug)]
#[must_use = "the token is released as soon as this is dropped"]
pub struct Acquired {
    client: Option<Client>,
    data: imp::Acquired,
}

impl Acquired {
    fn new(client: &Client, data: imp::Acquired) -> Self {
        Self {
            client: Some(client.clone()),
            data,
        }
    }

    /// This drops the `Acquired` token without releasing the associated token.
    ///
    /// This is not generally useful, but can be helpful if you do not have the
    /// ability to store an Acquired token but need to not yet release it.
    ///
    /// You'll typically want to follow this up with a call to `release_raw` or
    /// similar to actually release the token later on.
    pub fn drop_without_releasing(mut self) {
        self.client = None;
    }
}

impl Drop for Acquired {
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            drop(client.0.release(Some(&self.data)));
        }
    }
}

/// Possible errors for [`Client::into_try_acquire_client`]
#[derive(Debug)]
pub enum IntoTryAcquireClientError {
    /// [`TryAcquireClient::try_acquire`] requires setting `O_NONBLOCK`, and
    /// other processes share the file descriptors of this jobserver's anonymous
    /// pipe, so it affects them, too, which will break make < `4.4`.
    ///
    /// If you know that no make < `4.4` uses the jobserver while the
    /// [`TryAcquireClient`] exists, then you can simply take it out of this
    /// error and continue. If several clients share the pipe, the one that made
    /// it nonblocking makes it blocking again when it is done. After that,
    /// `try_acquire` can block on the others.
    ///
    /// This only happens on unix.
    IncompatibleWithOlderMake(TryAcquireClient),

    /// Setting `O_NONBLOCK` failed.
    IoError(io::Error),
}

impl fmt::Display for IntoTryAcquireClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IncompatibleWithOlderMake(_) => f.write_str(
                "`TryAcquireClient` sets `O_NONBLOCK` on the jobserver's anonymous pipe, \
                 which other processes share, and this breaks make < 4.4",
            ),
            Self::IoError(io_error) => write!(f, "io error: {}", io_error),
        }
    }
}

impl From<io::Error> for IntoTryAcquireClientError {
    fn from(io_error: io::Error) -> Self {
        Self::IoError(io_error)
    }
}

impl StdError for IntoTryAcquireClientError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::IoError(io_error) => Some(io_error),
            Self::IncompatibleWithOlderMake(_) => None,
        }
    }
}

/// Extension of [`Client`] that supports non-blocking acquire.
#[derive(Debug)]
pub struct TryAcquireClient(DropGuard<Client, fn(Client)>);

impl ops::Deref for TryAcquireClient {
    type Target = Client;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl TryAcquireClient {
    /// Similar to [`Client::acquire`], but returns `Ok(None)`
    /// instead of blocking, if there is no token available.
    pub fn try_acquire(&self) -> io::Result<Option<Acquired>> {
        let data = self.0 .0.try_acquire()?;
        Ok(data.map(|data| Acquired::new(self, data)))
    }

    /// Similar to [`Client::acquire_raw`], but returns `Ok(false)`
    /// instead of blocking, if there is no token available.
    pub fn try_acquire_raw(&self) -> io::Result<bool> {
        Ok(self.0 .0.try_acquire()?.is_some())
    }

    /// Get back to [`Client`], return `Err` if restoring the flags of the
    /// jobserver's file descriptors fails.
    pub fn into_inner(self) -> io::Result<Client> {
        let client = DropGuard::dismiss(self.0);
        client.0.stop_try_acquire()?;
        Ok(client)
    }
}

#[cfg(unix)]
impl std::os::unix::prelude::AsRawFd for TryAcquireClient {
    fn as_raw_fd(&self) -> std::os::unix::prelude::RawFd {
        self.0 .0.read_file().as_raw_fd()
    }
}

#[cfg(any(unix, windows))]
fn random_u128() -> io::Result<u128> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)?;
    Ok(u128::from_ne_bytes(bytes))
}
