use crate::{
    client::{Device, Reply, Request, read, write},
    daemon::Report,
    net::{self, Opened, Peer},
    sharing::Kind,
    state::{Id, Store},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeMap,
    os::unix::fs::FileTypeExt,
    sync::{Arc, RwLock},
};
use tokio::{
    io::AsyncReadExt,
    net::{UnixListener, UnixStream},
    task::JoinSet,
};

pub type Peers = Arc<RwLock<BTreeMap<Id, Peer>>>;

pub fn bind(store: &Store) -> Result<UnixListener> {
    let path = store.0.join("mesh.sock");
    if path.try_exists()? {
        ensure!(
            path.symlink_metadata()?.file_type().is_socket(),
            "mesh.sock is not a socket"
        );
        std::fs::remove_file(&path)?;
    }
    Ok(UnixListener::bind(path)?)
}

pub async fn serve(
    listener: UnixListener,
    store: Store,
    peers: Peers,
    listeners: crate::remote::Listeners,
) -> Result<()> {
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            accepted=listener.accept(), if tasks.len()<512=>{
                let (mut sock,_)=accepted?;
                let store=store.clone();
                let peers=peers.clone();
                let listeners=listeners.clone();
                tasks.spawn(async move {
                    let _=handle(&mut sock,&store,&peers,&listeners).await;
                });
            }
            Some(_)=tasks.join_next()=>{}
        }
    }
}

async fn handle(
    socket: &mut UnixStream,
    store: &Store,
    peers: &Peers,
    listeners: &crate::remote::Listeners,
) -> Result<()> {
    let req = read::<Request>(socket).await?;
    if matches!(req, Request::Info) {
        return write(
            socket,
            &Reply::Info(crate::client::Info {
                tetramote: true,
                pid: std::process::id(),
                version: env!("CARGO_PKG_VERSION").into(),
                executable: std::env::current_exe()?,
            }),
        )
        .await;
    }
    let s = store.state()?;
    if let Request::AcceptDesktop { peer } | Request::ConnectDesktop { peer } = &req {
        let id: Id = peer.parse()?;
        ensure!(
            id != s.id() && s.roster.members.contains_key(&id),
            "unknown device"
        );
        if matches!(req, Request::AcceptDesktop { .. }) {
            return listeners.accept(id, socket).await;
        }
        let target = peers
            .read()
            .unwrap()
            .get(&id)
            .cloned()
            .context("device offline")?;
        let (mut tx, mut rx) = target.remote_desktop().await?;
        write(socket, &Reply::Ready(Kind::Tcp)).await?;
        return crate::remote::bridge(socket, &mut tx, &mut rx).await;
    }
    let Request::Open {
        peer,
        service,
        upload,
    } = req
    else {
        let report: Report = store.optional("status.json")?;
        let devices = s
            .roster
            .members
            .iter()
            .filter(|(id, _)| **id != s.id())
            .map(|(id, m)| {
                let st = report.get(id).cloned().unwrap_or_default();
                Device {
                    id: id.to_string(),
                    name: m.name.clone(),
                    path: st.path,
                    services: st.services,
                    tetramote: st.tetramote,
                }
            })
            .collect();
        return write(socket, &Reply::List(devices)).await;
    };
    let result: Result<_> = async {
        let id = s.resolve(&peer)?;
        let target = peers
            .read()
            .unwrap()
            .get(&id)
            .cloned()
            .context("device still connecting")?;
        if let Some(file) = &upload {
            file.check()?;
        }
        target.open(service.clone(), upload.clone()).await
    }
    .await;
    match result {
        Err(e) => write(socket, &Reply::Error(e.to_string())).await?,
        Ok(Opened::Guest(link)) => {
            ensure!(service == "tetramote", "unexpected guest link");
            crate::bridge::guest_url(&link)?;
            write(socket, &Reply::Guest(link)).await?;
        }
        Ok(Opened::Stream(kind, mut tx, mut rx)) => match (kind, upload) {
            (Kind::Files, Some(file)) => {
                write(socket, &Reply::Ready(kind)).await?;
                ensure!(
                    tokio::io::copy(&mut socket.take(file.size), &mut tx).await? == file.size,
                    "truncated file"
                );
                tx.finish()?;
                net::saved(&mut rx).await?;
                write(socket, &Reply::Saved).await?;
            }
            (Kind::Tcp | Kind::Ws | Kind::Http, None) => {
                write(socket, &Reply::Ready(kind)).await?;
                tokio::io::copy_bidirectional(socket, &mut tokio::io::join(rx, tx)).await?;
            }
            _ => bail!("unexpected service type"),
        },
    }
    Ok(())
}
