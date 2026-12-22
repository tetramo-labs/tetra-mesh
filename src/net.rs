use crate::{
    gateway::Gateway,
    sharing::{self, Catalog, Kind, Upload},
    state::{AccessMode, Id, Invite, Member, Roster, State, Store},
};
use anyhow::{Context, Result, bail, ensure};
use iroh::{
    Endpoint, EndpointAddr, RelayMode,
    dns::{DnsResolver, FallbackMode},
    endpoint::{Connection, RecvStream, SendStream, presets},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{Mutex, Semaphore, watch},
    task::JoinSet,
    time::timeout,
};

const ALPN: &[u8] = b"t3-mesh/1";
const LIMIT: usize = 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(15);

#[derive(Serialize, Deserialize)]
enum Request {
    Join {
        secret: [u8; 16],
        member: Member,
    },
    Sync {
        revision: u64,
        update: Option<Roster>,
    },
    Pair,
    RemoteDesktop,
    Http,
    DesktopPair(u64),
    DesktopStream(u64),
    Register(String),
    Open {
        name: String,
        upload: Option<Upload>,
    },
}

#[derive(Serialize, Deserialize)]
enum Response {
    Member {
        roster: Option<Roster>,
        access: AccessMode,
        paired: bool,
        #[serde(default)]
        desktop: Option<u64>,
        #[serde(default)]
        services: Catalog,
        #[serde(default)]
        tetramote: bool,
        #[serde(default = "crate::state::legacy_t3")]
        t3: bool,
    },
    Pair(String),
    Rejected(String),
    Ready(Kind),
    Saved,
    Guest(String),
}

async fn send(tx: &mut SendStream, msg: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(msg)?;
    ensure!(bytes.len() <= LIMIT, "message too big");
    tx.write_u32(bytes.len() as u32).await?;
    tx.write_all(&bytes).await?;
    Ok(())
}
async fn receive<T: DeserializeOwned>(rx: &mut RecvStream) -> Result<T> {
    let len = rx.read_u32().await? as usize;
    ensure!(len <= LIMIT, "message too big");
    let mut bytes = vec![0; len];
    rx.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}
pub async fn bind(s: &State) -> Result<Endpoint> {
    let member = s.roster.members.get(&s.id()).context("device revoked")?;
    let builder = if let Some(port) = member.local_port {
        Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, port))?
    } else {
        let mut builder = Endpoint::builder(presets::N0);
        if s.relay_only {
            builder = builder.clear_ip_transports()
        }
        if let Some(relay) = &s.relay {
            builder = builder.relay_mode(RelayMode::custom([relay.parse()?]))
        } else {
            let resolver = DnsResolver::builder()
                .with_fallback_mode(FallbackMode::Eager)
                .build();
            builder = builder.dns_resolver(resolver);
        }
        builder
    };
    Ok(builder
        .secret_key(s.identity())
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await?)
}

fn address(id: Id, port: Option<u16>) -> EndpointAddr {
    let addr = EndpointAddr::from(id);
    match port {
        Some(p) => addr.with_ip_addr(SocketAddr::from(([127, 0, 0, 1], p))),
        None => addr,
    }
}

async fn call(conn: &Connection, req: Request) -> Result<Response> {
    timeout(DEADLINE, async {
        let (mut tx, mut rx) = conn.open_bi().await?;
        send(&mut tx, &req).await?;
        tx.finish()?;
        match receive(&mut rx).await? {
            Response::Rejected(reason) => bail!("{reason}"),
            response => Ok(response),
        }
    })
    .await?
}

pub async fn join(s: &mut State, invite: Invite) -> Result<()> {
    let me = s.id();
    let member = s.roster.members[&me].clone();
    ensure!(
        member.local_port.is_some() == invite.port.is_some(),
        "use --local-port on every loopback test node"
    );
    let endpoint = bind(s).await?;
    let target = address(invite.root, invite.port);
    let conn = timeout(Duration::from_secs(35), endpoint.connect(target, ALPN))
        .await
        .context("mesh owner didn't answer, check its service")??;
    let response = call(
        &conn,
        Request::Join {
            secret: invite.secret,
            member: member.clone(),
        },
    )
    .await?;
    let Response::Member {
        roster: Some(roster),
        ..
    } = response
    else {
        bail!("invalid enrollment reply")
    };
    roster.verify(invite.root)?;
    ensure!(
        roster.members.get(&me) == Some(&member),
        "registration missing"
    );
    s.root = invite.root;
    s.invite = None;
    s.roster = roster;
    endpoint.close().await;
    Ok(())
}

pub async fn ready(tx: &mut SendStream) -> Result<()> {
    send(tx, &Response::Ready(Kind::Tcp)).await
}

pub async fn listen(
    endpoint: Endpoint,
    store: Store,
    gateway: Gateway,
    listeners: crate::remote::Listeners,
) {
    let slots = Arc::new(Semaphore::new(256));
    while let Some(incoming) = endpoint.accept().await {
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let store = store.clone();
        let gateway = gateway.clone();
        let listeners = listeners.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Ok(Ok(conn)) = timeout(DEADLINE, async { incoming.await }).await {
                let _ = serve_connection(conn, store, gateway, listeners).await;
            }
        });
    }
}

async fn serve_connection(
    conn: Connection,
    store: Store,
    gateway: Gateway,
    listeners: crate::remote::Listeners,
) -> Result<()> {
    let peer = conn.remote_id();
    let mut streams = JoinSet::new();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let started = tokio::time::Instant::now();
    let initial = store.state()?;
    let access = initial.access;
    let desktop = initial.desktop.grants.get(&peer).copied();
    let (changes, _) = watch::channel(initial.clone());
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let s = store.state()?;
                let expired = !s.roster.members.contains_key(&peer) && started.elapsed() > DEADLINE;
                let changed=s.t3_allowed(peer)!=initial.t3_allowed(peer) || s.desktop.grants.get(&peer).copied() != desktop || s.access != access;
                if changed || !s.roster.members.contains_key(&s.id()) || s.roster.banned.contains(&peer) || expired {
                    conn.close(1u32.into(), b"access changed");
                    break;
                }
                changes.send_replace(s);
            }
            stream = conn.accept_bi(), if streams.len() < 64 => {
                let (tx, rx) = stream?;
                streams.spawn(handle(store.clone(), gateway.clone(), peer, tx, rx,changes.subscribe(), listeners.clone()));
            }
            Some(_) = streams.join_next() => {}
        }
    }
    Ok(())
}

fn authorize(s: &State, id: Id) -> Result<()> {
    ensure!(
        s.roster.members.contains_key(&id) && s.roster.members.contains_key(&s.id()),
        "untrusted device"
    );
    Ok(())
}

async fn handle(
    store: Store,
    gateway: Gateway,
    id: Id,
    mut tx: SendStream,
    mut rx: RecvStream,
    mut changes: watch::Receiver<State>,
    listeners: crate::remote::Listeners,
) -> Result<()> {
    let request = timeout(DEADLINE, receive::<Request>(&mut rx)).await??;
    let revision = match request {
        Request::Join { secret, member } => {
            if let Err(err) = store.update(|s| s.admit(id, member, secret)) {
                send(&mut tx, &Response::Rejected(err.to_string())).await?;
                tx.finish()?;
                return Ok(());
            }
            0
        }
        Request::Sync { revision, update } => {
            if let Some(roster) = update {
                ensure!(
                    roster.members.contains_key(&id),
                    "sender is missing from roster"
                );
                store.merge(roster)?;
            }
            revision
        }
        Request::Register(env) => {
            if store
                .update(|s| {
                    authorize(s, id)?;
                    s.register_t3(id, env)
                })
                .is_err()
            {
                send(
                    &mut tx,
                    &Response::Rejected("owner rejected T3 registration".into()),
                )
                .await?;
                tx.finish()?;
                return Ok(());
            }
            0
        }
        Request::RemoteDesktop => {
            authorize(&store.state()?, id)?;
            if let Some(waiting) = listeners.take(id) {
                return waiting
                    .send((tx, rx))
                    .map_err(|_| anyhow::anyhow!("desktop closed"));
            }
            send(&mut tx, &Response::Rejected("desktop unavailable".into())).await?;
            tx.finish()?;
            return Ok(());
        }
        Request::Open { name, upload } => {
            let s = store.state()?;
            authorize(&s, id)?;
            let Some(svc) = s
                .services
                .get(&name)
                .filter(|v| v.allowed.contains_key(&id))
            else {
                send(
                    &mut tx,
                    &Response::Rejected("service unavailable or permission denied".into()),
                )
                .await?;
                tx.finish()?;
                return Ok(());
            };
            let grant = svc.allowed[&id];
            let transfer = async {
                match (svc.kind, upload) {
                    (Kind::Files, Some(file)) => match file.prepare(&store, id) {
                        Ok(temp) => {
                            send(&mut tx, &Response::Ready(Kind::Files)).await?;
                            let result = file.receive(temp, &mut rx).await;
                            let response = if result.is_ok() {
                                Response::Saved
                            } else {
                                Response::Rejected("upload failed".into())
                            };
                            send(&mut tx, &response).await?;
                        }
                        Err(_) => {
                            send(
                                &mut tx,
                                &Response::Rejected("invalid file or name already taken".into()),
                            )
                            .await?
                        }
                    },
                    (Kind::Tetramote, None) => {
                        send(
                            &mut tx,
                            &Response::Guest(svc.guest.clone().context("missing guest link")?),
                        )
                        .await?
                    }
                    (Kind::Http | Kind::Ws | Kind::Tcp, None) => {
                        let port = svc.port.context("missing port")?;
                        let Ok(Ok(mut local)) = timeout(
                            Duration::from_secs(5),
                            TcpStream::connect((Ipv4Addr::LOCALHOST, port)),
                        )
                        .await
                        else {
                            send(&mut tx, &Response::Rejected("service is offline".into())).await?;
                            tx.finish()?;
                            return Ok(());
                        };
                        send(&mut tx, &Response::Ready(svc.kind)).await?;
                        tokio::io::copy_bidirectional(&mut local, &mut tokio::io::join(rx, tx))
                            .await?;
                        return Ok(());
                    }
                    _ => send(&mut tx, &Response::Rejected("wrong service type".into())).await?,
                }
                tx.finish()?;
                Ok(())
            };
            let revoked = async {
                while changes.changed().await.is_ok() {
                    if changes
                        .borrow_and_update()
                        .services
                        .get(&name)
                        .and_then(|s| s.allowed.get(&id))
                        != Some(&grant)
                    {
                        break;
                    }
                }
            };
            return tokio::select! { result=transfer=>result, _=revoked=>Ok(()) };
        }
        Request::DesktopPair(grant) | Request::DesktopStream(grant) => {
            let s = store.state()?;
            authorize(&s, id)?;
            ensure!(
                s.t3_enabled && s.desktop.grants.get(&id) == Some(&grant),
                "desktop access not granted"
            );
            if matches!(request, Request::DesktopStream(_)) {
                let port = crate::t3::port(&s)?;
                let mut local = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
                let mut stream = tokio::io::join(rx, tx);
                tokio::io::copy_bidirectional(&mut local, &mut stream).await?;
            } else {
                let code = crate::desktop::issue(&store, id, grant).await?;
                send(&mut tx, &Response::Pair(code)).await?;
                tx.finish()?;
            }
            return Ok(());
        }
        Request::Http | Request::Pair => {
            let state = store.state()?;
            authorize(&state, id)?;
            ensure!(state.t3_allowed(id), "T3 access denied");
            if matches!(request, Request::Http) {
                return gateway.serve(id, tokio::io::join(rx, tx)).await;
            }
            send(&mut tx, &Response::Pair(gateway.issue(id).await)).await?;
            tx.finish()?;
            return Ok(());
        }
    };
    let s = store.state()?;
    authorize(&s, id)?;
    let paired = gateway.paired(id, s.access).await;
    send(
        &mut tx,
        &Response::Member {
            t3: s.t3_allowed(id) && !s.roster.members[&s.id()].environment.is_empty(),
            services: sharing::catalog(&s, id),
            tetramote: listeners.ready(id),
            roster: (s.roster.revision > revision).then_some(s.roster),
            access: s.access,
            desktop: s.desktop.grants.get(&id).copied(),
            paired,
        },
    )
    .await?;
    tx.finish()?;
    Ok(())
}

#[derive(Clone)]
pub struct Peer {
    endpoint: Endpoint,
    target: EndpointAddr,
    connection: Arc<Mutex<Option<Connection>>>,
}

impl Peer {
    pub fn new(endpoint: Endpoint, id: Id, member: &Member) -> Self {
        Self {
            endpoint,
            target: address(id, member.local_port),
            connection: Default::default(),
        }
    }
    async fn connect(&self) -> Result<Connection> {
        let mut slot = self.connection.lock().await;
        if let Some(conn) = slot.as_ref().filter(|c| c.close_reason().is_none()) {
            return Ok(conn.clone());
        }
        let conn = timeout(DEADLINE, self.endpoint.connect(self.target.clone(), ALPN)).await??;
        *slot = Some(conn.clone());
        Ok(conn)
    }
    pub async fn sync(&self, store: &Store, sent: &mut u64) -> Result<crate::daemon::Status> {
        let conn = self.connect().await?;
        let state = store.state()?;
        if state.t3_enabled
            && self.target.id == state.root
            && state.roster.members[&state.id()].environment.is_empty()
        {
            let env = crate::t3::environment(&state.base)?;
            if let Ok(Response::Member {
                roster: Some(roster),
                ..
            }) = call(&conn, Request::Register(env)).await
            {
                store.merge(roster)?;
            }
        }
        let current = store.state()?.roster;
        let revision = current.revision;
        let update = (revision > *sent).then_some(current);
        let response = call(&conn, Request::Sync { revision, update }).await;
        if response.is_err() {
            conn.close(1u32.into(), b"retry")
        }
        let Response::Member {
            roster,
            access,
            paired,
            desktop,
            services,
            tetramote,
            t3,
        } = response?
        else {
            bail!("invalid sync reply")
        };
        *sent = revision;
        if let Some(roster) = roster {
            store.merge(roster)?;
        }
        let paths = conn.paths();
        let path = paths
            .iter()
            .find(|p| p.is_selected())
            .map(|p| if p.is_relay() { "relay" } else { "direct" })
            .unwrap_or("online");
        ensure!(
            services.len() <= 1024 && services.keys().all(|s| sharing::valid(s)),
            "invalid service list"
        );
        Ok(crate::daemon::Status {
            access: t3.then_some(access),
            paired,
            path: path.into(),
            desktop_grant: desktop,
            tetramote,
            services,
            ..Default::default()
        })
    }
    pub async fn open(&self, name: String, upload: Option<Upload>) -> Result<Opened> {
        let conn = self.connect().await?;
        timeout(DEADLINE, async {
            let (mut tx, mut rx) = conn.open_bi().await?;
            send(&mut tx, &Request::Open { name, upload }).await?;
            match receive::<Response>(&mut rx).await? {
                Response::Ready(kind) => Ok(Opened::Stream(kind, tx, rx)),
                Response::Guest(link) => Ok(Opened::Guest(link)),
                Response::Rejected(_) => {
                    bail!("service unavailable, access denied or filename already taken")
                }
                _ => bail!("invalid open reply"),
            }
        })
        .await?
    }
    pub async fn remote_desktop(&self) -> Result<(SendStream, RecvStream)> {
        let conn = self.connect().await?;
        timeout(DEADLINE, async {
            let (mut tx, mut rx) = conn.open_bi().await?;
            send(&mut tx, &Request::RemoteDesktop).await?;
            ensure!(
                matches!(receive(&mut rx).await?, Response::Ready(Kind::Tcp)),
                "desktop unavailable"
            );
            Ok((tx, rx))
        })
        .await?
    }
    pub async fn pair(&self) -> Result<String> {
        match call(&self.connect().await?, Request::Pair).await? {
            Response::Pair(code) => Ok(code),
            _ => bail!("unexpected pairing reply"),
        }
    }
    pub async fn desktop_pair(&self, grant: u64) -> Result<String> {
        match call(&self.connect().await?, Request::DesktopPair(grant)).await? {
            Response::Pair(code) => Ok(code),
            _ => bail!("unexpected desktop pairing reply"),
        }
    }
    pub async fn forward(&self, tcp: TcpStream) -> Result<()> {
        self.tunnel(tcp, Request::Http).await
    }
    pub async fn desktop(&self, tcp: TcpStream, grant: u64) -> Result<()> {
        self.tunnel(tcp, Request::DesktopStream(grant)).await
    }
    async fn tunnel(&self, mut tcp: TcpStream, request: Request) -> Result<()> {
        let conn = self.connect().await?;
        let (mut tx, rx) = conn.open_bi().await?;
        send(&mut tx, &request).await?;
        let mut stream = tokio::io::join(rx, tx);
        tokio::io::copy_bidirectional(&mut tcp, &mut stream).await?;
        Ok(())
    }
    pub async fn disconnect(&self) {
        if let Some(conn) = self.connection.lock().await.take() {
            conn.close(1u32.into(), b"removed")
        }
    }
}

pub enum Opened {
    Stream(Kind, SendStream, RecvStream),
    Guest(String),
}

pub async fn saved(rx: &mut RecvStream) -> Result<()> {
    ensure!(
        matches!(
            timeout(Duration::from_secs(45), receive::<Response>(rx)).await??,
            Response::Saved
        ),
        "transfer failed"
    );
    Ok(())
}
