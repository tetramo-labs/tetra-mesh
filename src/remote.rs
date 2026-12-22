use crate::{
    client::{self, Reply},
    sharing::Kind,
    state::Id,
};
use anyhow::{Result, ensure};
use iroh::endpoint::{RecvStream, SendStream};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio::{io::AsyncReadExt, net::UnixStream, sync::oneshot};

type Offer = oneshot::Sender<(SendStream, RecvStream)>;

#[derive(Clone, Default)]
pub struct Listeners(Arc<Mutex<BTreeMap<Id, Offer>>>);

impl Listeners {
    pub fn ready(&self, id: Id) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(&id)
            .is_some_and(|tx| !tx.is_closed())
    }

    pub fn take(&self, id: Id) -> Option<Offer> {
        self.0.lock().unwrap().remove(&id)
    }

    pub async fn accept(&self, id: Id, socket: &mut UnixStream) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        {
            let mut waiting = self.0.lock().unwrap();
            waiting.retain(|_, tx| !tx.is_closed());
            ensure!(
                !waiting.contains_key(&id),
                "already listening for this device"
            );
            waiting.insert(id, tx);
        }
        let (mut tx, mut rx) = tokio::select! {
            result = rx => result?,
            _ = socket.read_u8() => return Ok(()),
        };
        client::write(socket, &Reply::Ready(Kind::Tcp)).await?;
        crate::net::ready(&mut tx).await?;
        bridge(socket, &mut tx, &mut rx).await
    }
}

pub async fn bridge(
    socket: &mut UnixStream,
    tx: &mut SendStream,
    rx: &mut RecvStream,
) -> Result<()> {
    let (mut read, mut write) = socket.split();
    tokio::select! {
        result = tokio::io::copy(&mut read, tx) => result?,
        result = tokio::io::copy(rx, &mut write) => result?,
    };
    Ok(())
}
