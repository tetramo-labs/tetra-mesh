use crate::{
    gateway::Gateway,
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
    pub port: u16,
    pub path: String,
    pub access: Option<AccessMode>,
    pub paired: bool,
    pub link: String,
}
pub type Report = BTreeMap<Id, Status>;
type Ports = BTreeMap<Id, u16>;

struct Route {
    peer: Peer,
    task: JoinHandle<()>,
    status: watch::Receiver<Status>,
}

async fn relay(listener: TcpListener, peer: Peer, store: Store, tx: watch::Sender<Status>) {
    let mut clients = JoinSet::new();
    let heartbeat = async {
        let mut sent = 0;
        loop {
            match peer.sync(&store, &mut sent).await {
                Ok((access, paired, path)) => tx.send_modify(|s| {
                    s.access = Some(access);
                    s.paired = paired;
                    s.path = path
                }),
                Err(_) => tx.send_modify(|s| {
                    s.access = None;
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
            client = listener.accept(), if clients.len() < 64 => {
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
    let mut ports: Ports = store.optional("ports.json")?;
    let listener = if let Some(port) = ports.get(&id) {
        TcpListener::bind((Ipv4Addr::LOCALHOST, *port))
            .await
            .with_context(|| format!("port {port} is in use"))?
    } else {
        let mut selected = None;
        let offset = rand::random_range(0..999);
        for port in (0..999).map(|i| 43001 + (i + offset) % 999) {
            if ports.values().any(|p| *p == port) {
                continue;
            }
            if let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
                selected = Some(listener);
                ports.insert(id, port);
                store.write("ports.json", &ports)?;
                break;
            }
        }
        selected.context("no available loopback ports")?
    };
    let peer = Peer::new(endpoint.clone(), id, member);
    let (tx, status) = watch::channel(Status {
        port: ports[&id],
        path: "connecting".into(),
        ..Default::default()
    });
    let task = tokio::spawn(relay(listener, peer.clone(), store.clone(), tx));
    Ok(Route { peer, task, status })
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
        if !s.roster.members.contains_key(&id) {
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
                store.state()?.roster.members.contains_key(&id),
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

async fn run_loop(store: Store, endpoint: Endpoint, gateway: Gateway) -> Result<()> {
    let mut routes = BTreeMap::<Id, Route>::new();
    let mut last = Report::new();
    let mut checked = None;
    let mut attempts = JoinSet::new();
    let mut links = BTreeMap::new();
    let mut previous = Report::new();
    store.write("status.json", &previous)?;
    loop {
        let s = store.state()?;
        let me = s.id();
        if !s.roster.members.contains_key(&me) {
            gateway.cleanup(true).await?;
            t3::cleanup(&store).await?;
            anyhow::bail!("this device was revoked")
        }
        for id in routes.keys().copied().collect::<Vec<_>>() {
            if !s.roster.members.contains_key(&id) {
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
        if attempts.is_empty()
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
            status.link = links.get(id).cloned().unwrap_or_else(|| "pending".into())
        }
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
    let s = store.state()?;
    s.roster.verify(s.root)?;
    let endpoint = net::bind(&s).await?;
    let gateway = Gateway::new(store.clone())?;
    let listener = tokio::spawn(net::listen(
        endpoint.clone(),
        store.clone(),
        gateway.clone(),
    ));
    let mut term = signal(SignalKind::terminate())?;
    eprintln!("Mesh running as {}", s.roster.members[&s.id()].name);
    let result = tokio::select! {
        _=term.recv()=>Ok(()),
        _=tokio::signal::ctrl_c()=>Ok(()),
        result=run_loop(store,endpoint.clone(),gateway)=>result,
    };
    listener.abort();
    endpoint.close().await;
    result
}
