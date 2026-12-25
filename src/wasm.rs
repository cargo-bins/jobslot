use std::{ffi::OsString, io};

use tokio::sync::Semaphore;

use crate::Command;

mod async_client;
pub use async_client::AsyncClient;

#[derive(Debug)]
pub struct Client(Semaphore);

#[derive(Debug)]
pub struct Acquired;

impl Client {
    pub fn new(limit: usize) -> io::Result<Client> {
        if limit > Semaphore::MAX_PERMITS {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(Client(Semaphore::new(limit)))
    }

    pub unsafe fn open(_s: &[u8]) -> Option<Client> {
        None
    }

    pub fn acquire(&self) -> io::Result<Acquired> {
        // `blocking_acquire` always panics in a runtime.
        if let Some(acquired) = self.try_acquire()? {
            return Ok(acquired);
        }
        self.0.blocking_acquire().expect("never closed").forget();
        Ok(Acquired)
    }

    pub fn try_acquire(&self) -> io::Result<Option<Acquired>> {
        Ok(self.0.try_acquire().ok().map(|permit| {
            permit.forget();
            Acquired
        }))
    }

    pub fn release(&self, _data: Option<&Acquired>) -> io::Result<()> {
        self.0.add_permits(1);
        Ok(())
    }

    pub fn configure<Cmd: Command>(&self, _cmd: &mut Cmd, _fifo_as_fds: bool) -> OsString {
        panic!(
            "On this platform there is no cross process jobserver support, \
             so Client::configure is not supported."
        );
    }

    pub fn available(&self) -> io::Result<usize> {
        Ok(self.0.available_permits())
    }
}
