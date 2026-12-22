use crate::{
    desktop,
    gateway::Gateway,
    local,
    net::{self, Peer},
    state::{AccessMode, Id, Member, Store},
    t3,
};
use anyhow::{Context, Result, ensure};
use iroh::Endpoint;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    net::Ipv4Addr,
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    sync::watch,
    task::{JoinHandle, JoinSet},
    time::sleep,
};

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Status {
    #[serde(default)]
    pub services: crate::sharing::Catalog,
    #[serde(default)]
    pub tetramote: bool,
    pub port: u16,
    pub path: String,
    pub access: Option<AccessMode>,
    pub paired: bool,
    pub link: String,
    #[serde(default)]
    pub desktop_grant: Option<u64>,
    #[serde(default)]
    pub desktop_port: Option<u16>,
    #[serde(default)]
    pub desktop: String,
}
pub type Report = BTreeMap<Id, Status>;
type Ports = BTreeMap<Id, u16>;

struct Route {
    peer: Peer,
    task: JoinHandle<()>,
    status: watch::Receiver<Status>,
}

async fn relay(listener: Option<TcpListener>, peer: Peer, store: Store, tx: watch::Sender<Status>) {
    let mut clients = JoinSet::new();
    let heartbeat = async {
        let mut sent = 0;
        loop {
            match peer.sync(&store, &mut sent).await {
                Ok(mut status) => tx.send_modify(|s| {
                    status.port = s.port;
                    *s = status;
                }),
                Err(_) => tx.send_modify(|s| {
                    s.access = None;
                    s.services.clear();
                    s.tetramote = false;
                    s.path = "offline".into()
                }),
            }
            sleep(Duration::from_secs(5)).await;
        }
    };
    tokio::pin!(heartbeat);
    loop {
        tokio::select! {
            _ = &mut heartbeat => break,
            client = async { listener.as_ref().unwrap().accept().await }, if listener.is_some() && clients.len() < 64 => {
                let Ok((tcp, _)) = client else {
                    sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let peer = peer.clone();
                clients.spawn(async move { peer.forward(tcp).await });
            }
            Some(_) = clients.join_next() => {}
        }
    }
}

async fn start(store: &Store, endpoint: &Endpoint, id: Id, member: &Member) -> Result<Route> {
    let listener = if store.state()?.t3_enabled {
        Some(bind_port(store, id, "ports.json", 43001).await?)
    } else {
        None
    };
    let peer = Peer::new(endpoint.clone(), id, member);
    let (tx, status) = watch::channel(Status {
        port: listener
            .as_ref()
            .map(|l| l.local_addr().map(|a| a.port()))
            .transpose()?
            .unwrap_or_default(),
        path: "connecting".into(),
        ..Default::default()
    });
    let task = tokio::spawn(relay(listener, peer.clone(), store.clone(), tx));
    Ok(Route { peer, task, status })
}

pub async fn bind_port(store: &Store, id: Id, file: &str, first: u16) -> Result<TcpListener> {
    let mut ports: Ports = store.optional(file)?;
    let listener = if let Some(port) = ports.get(&id) {
        TcpListener::bind((Ipv4Addr::LOCALHOST, *port))
            .await
            .with_context(|| format!("port {port} is in use"))?
    } else {
        let mut selected = None;
        let offset = rand::random_range(0..999);
        for port in (0..999).map(|i| first + (i + offset) % 999) {
            if ports.values().any(|p| *p == port) {
                continue;
            }
            if let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
                selected = Some(listener);
                ports.insert(id, port);
                store.write(file, &ports)?;
                break;
            }
        }
        selected.context("no available loopback ports")?
    };
    Ok(listener)
}

async fn reconcile(store: Store, targets: Vec<(Id, Peer, Status)>) -> Result<BTreeMap<Id, String>> {
    let s = store.state()?;
    let mut owned: t3::Links = store.optional("links.json")?;
    let mut messages = BTreeMap::new();
    if targets.is_empty() && owned.is_empty() {
        return Ok(messages);
    }
    t3::check_labs(&s)?;
    t3::port(&s)?;
    let actual = t3::list(&s).await?;
    for (id, link) in owned.clone() {
        if !s.roster.members.contains_key(&id)
            || targets.iter().any(|(target, _, st)| {
                *target == id
                    && st.access.is_none()
                    && st.path != "offline"
                    && st.path != "connecting"
            })
        {
            if actual.iter().any(|l| l.same(&link)) {
                t3::unlink(&s, &link.environment_id).await?
            }
            owned.remove(&id);
            store.write("links.json", &owned)?;
        }
    }
    for (id, peer, status) in targets {
        let Some(access) = status.access else {
            continue;
        };
        let Some(member) = s.roster.members.get(&id) else {
            continue;
        };
        if member.environment.is_empty() || status.port == 0 {
            continue;
        }
        let url = format!("http://127.0.0.1:{}", status.port);
        let result: Result<&str> = async {
            if let Some(link) = actual
                .iter()
                .find(|l| l.environment_id == member.environment)
            {
                if !owned.get(&id).is_some_and(|l| l.same(link)) {
                    return Ok("existing link preserved");
                }
                if link.access == access && status.paired && link.status != "expired" {
                    return Ok(if link.status == "reachable" {
                        "linked"
                    } else {
                        "T3 unavailable"
                    });
                }
                t3::unlink(&s, &member.environment).await?;
                owned.remove(&id);
                store.write("links.json", &owned)?;
            }
            ensure!(
                store.state()?.t3_enabled && store.state()?.roster.members.contains_key(&id),
                "removed during pairing"
            );
            let code = peer.pair().await?;
            t3::link(&s, &url, &code, access).await?;
            let link = t3::list(&s)
                .await?
                .into_iter()
                .find(|l| {
                    l.environment_id == member.environment
                        && l.urls == [url.as_str()]
                        && l.access == access
                })
                .context("T3 link didn't match the enrolled machine")?;
            owned.insert(id, link);
            store.write("links.json", &owned)?;
            Ok("linked")
        }
        .await;
        messages.insert(
            id,
            match result {
                Ok(m) => m.to_owned(),
                Err(e) => format!("{e:#}"),
            },
        );
    }
    Ok(messages)
}

async fn run_loop(
    store: Store,
    endpoint: Endpoint,
    gateway: Gateway,
    peers: local::Peers,
) -> Result<()> {
    let mut routes = BTreeMap::<Id, Route>::new();
    let mut desktops = desktop::Manager::default();
    let mut last = Report::new();
    let mut checked = None;
    let mut attempts = JoinSet::new();
    let mut links = BTreeMap::new();
    let mut previous = Report::new();
    loop {
        let s = store.state()?;
        let me = s.id();
        if !s.roster.members.contains_key(&me) {
            desktop::cleanup(&store, true).await?;
            gateway.cleanup(true).await?;
            t3::cleanup(&store).await?;
            anyhow::bail!("this device was revoked")
        }
        for id in routes.keys().copied().collect::<Vec<_>>() {
            if !s.roster.members.contains_key(&id)
                || (routes[&id].status.borrow().port != 0) != s.t3_enabled
            {
                peers.write().unwrap().remove(&id);
                let route = routes.remove(&id).unwrap();
                route.task.abort();
                route.peer.disconnect().await;
            }
        }
        let mut report = Report::new();
        for (&id, member) in &s.roster.members {
            if id == me {
                continue;
            }
            if let std::collections::btree_map::Entry::Vacant(entry) = routes.entry(id) {
                match start(&store, &endpoint, id, member).await {
                    Ok(route) => {
                        peers.write().unwrap().insert(id, route.peer.clone());
                        entry.insert(route);
                    }
                    Err(e) => {
                        report.insert(
                            id,
                            Status {
                                path: format!("{e}"),
                                ..Default::default()
                            },
                        );
                        continue;
                    }
                }
            }
            report.insert(id, routes[&id].status.borrow().clone());
        }
        if !s.t3_enabled
            && attempts.is_empty()
            && !store.optional::<t3::Links>("links.json")?.is_empty()
        {
            let store = store.clone();
            attempts.spawn(async move {
                t3::cleanup(&store).await?;
                Ok(BTreeMap::new())
            });
        }
        if let Err(e) = gateway.cleanup(false).await {
            eprintln!("T3 session cleanup pending: {e}")
        }
        if let Some(result) = attempts.try_join_next() {
            match result? {
                Ok(messages) => links = messages,
                Err(e) => {
                    eprintln!("link check: {e:#}");
                    links = report.keys().map(|id| (*id, format!("{e:#}"))).collect()
                }
            }
        }
        if s.t3_enabled
            && !s.roster.members[&me].environment.is_empty()
            && attempts.is_empty()
            && (report != last
                || checked.is_none_or(|at: Instant| at.elapsed() >= Duration::from_secs(60)))
        {
            last = report.clone();
            checked = Some(Instant::now());
            let targets = routes
                .iter()
                .map(|(id, r)| (*id, r.peer.clone(), report[id].clone()))
                .collect();
            attempts.spawn(reconcile(store.clone(), targets));
        }
        for (id, status) in &mut report {
            status.link = if !s.t3_enabled
                || status.access.is_none()
                    && !matches!(status.path.as_str(), "offline" | "connecting")
            {
                String::new()
            } else {
                links.get(id).cloned().unwrap_or_else(|| "pending".into())
            }
        }
        desktops
            .sync(&store, &s, &mut report, |id| {
                routes.get(&id).map(|r| r.peer.clone())
            })
            .await;
        if report != previous {
            store.write("status.json", &report)?;
            previous = report;
        }
        sleep(Duration::from_secs(1)).await;
    }
}

pub async fn run(store: Store) -> Result<()> {
    let lock = store.lock("daemon.lock")?;
    lock.try_lock()
        .context("a mesh daemon is already running")?;
    store.write("status.json", &Report::new())?;
    let s = store.state()?;
    s.roster.verify(s.root)?;
    let endpoint = net::bind(&s).await?;
    let gateway = Gateway::new(store.clone())?;
    let socket = local::bind(&store)?;
    let peers = local::Peers::default();
    let listeners = crate::remote::Listeners::default();
    let listener = tokio::spawn(net::listen(
        endpoint.clone(),
        store.clone(),
        gateway.clone(),
        listeners.clone(),
    ));
    let mut term = signal(SignalKind::terminate())?;
    eprintln!("Mesh running as {}", s.roster.members[&s.id()].name);
    let result = tokio::select! {
        _=term.recv()=>Ok(()),
        _=tokio::signal::ctrl_c()=>Ok(()),
        result=local::serve(socket,store.clone(),peers.clone(),listeners)=>result,
        result=run_loop(store.clone(),endpoint.clone(),gateway,peers.clone())=>result,
    };
    listener.abort();
    endpoint.close().await;
    result
}
