use std::io;

use crate::{imp, Acquired, Client};

#[derive(Debug)]
pub struct AsyncClient {
    pub client: Client,
}

impl AsyncClient {
    pub fn new(client: Client) -> io::Result<Self> {
        Ok(Self { client })
    }

    pub async fn acquire(&self) -> io::Result<Acquired> {
        let semaphore = &self.client.0 .0;
        semaphore.acquire().await.expect("never closed").forget();
        Ok(Acquired::new(&self.client, imp::Acquired))
    }
}
