use crate::{
    gateway::Gateway,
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
    sync::{Mutex, Semaphore},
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
    Http,
}

#[derive(Serialize, Deserialize)]
enum Response {
    Member {
        roster: Option<Roster>,
        access: AccessMode,
        paired: bool,
    },
    Pair(String),
    Rejected(String),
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

pub async fn listen(endpoint: Endpoint, store: Store, gateway: Gateway) {
    let slots = Arc::new(Semaphore::new(256));
    while let Some(incoming) = endpoint.accept().await {
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let store = store.clone();
        let gateway = gateway.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Ok(Ok(conn)) = timeout(DEADLINE, async { incoming.await }).await {
                let _ = serve_connection(conn, store, gateway).await;
            }
        });
    }
}

async fn serve_connection(conn: Connection, store: Store, gateway: Gateway) -> Result<()> {
    let peer = conn.remote_id();
    let mut streams = JoinSet::new();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let started = tokio::time::Instant::now();
    let access = store.state()?.access;
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let s = store.state()?;
                let expired = !s.roster.members.contains_key(&peer) && started.elapsed() > DEADLINE;
                if s.access != access || !s.roster.members.contains_key(&s.id()) || s.roster.banned.contains(&peer) || expired {
                    conn.close(1u32.into(), b"access changed");
                    break;
                }
            }
            stream = conn.accept_bi(), if streams.len() < 64 => {
                let (tx, rx) = stream?;
                streams.spawn(handle(store.clone(), gateway.clone(), peer, tx, rx));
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
        Request::Http | Request::Pair => {
            authorize(&store.state()?, id)?;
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
            roster: (s.roster.revision > revision).then_some(s.roster),
            access: s.access,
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
    pub async fn sync(&self, store: &Store, sent: &mut u64) -> Result<(AccessMode, bool, String)> {
        let conn = self.connect().await?;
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
        Ok((access, paired, path.to_owned()))
    }
    pub async fn pair(&self) -> Result<String> {
        match call(&self.connect().await?, Request::Pair).await? {
            Response::Pair(code) => Ok(code),
            _ => bail!("unexpected pairing reply"),
        }
    }
    pub async fn forward(&self, mut tcp: TcpStream) -> Result<()> {
        let conn = self.connect().await?;
        let (mut tx, rx) = conn.open_bi().await?;
        send(&mut tx, &Request::Http).await?;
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
