use crate::{
    daemon::{Report, bind_port},
    net::Peer,
    state::{Id, State, Store},
    t3,
};
use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    process::Command,
    task::{JoinHandle, JoinSet},
    time::timeout,
};

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Config {
    pub enabled: bool,
    pub grants: BTreeMap<Id, u64>,
    opened: BTreeMap<Id, u64>,
    retiring: BTreeSet<u64>,
}

#[derive(Subcommand)]
pub enum Action {
    #[command(about = "Show desktop grants, routes and prompt delivery")]
    Status,
    #[command(about = "Automatically open T3 pairing prompts here for authorized hosts")]
    Enable,
    #[command(about = "Stop this computer's desktop listeners and automatic prompts")]
    Disable,
    #[command(about = "Give one trusted member standard T3 desktop access to this host")]
    Allow { member: String },
    #[command(
        about = "Print a one-time code on this host for an authorized desktop's Add route dialog"
    )]
    Code { member: String },
    #[command(about = "Withdraw this host's desktop grant and revoke its T3 sessions")]
    Deny { member: String },
    #[command(about = "Request another pairing prompt on this desktop")]
    Retry { member: String },
}

pub fn allow(s: &mut State, member: &str) -> Result<()> {
    ensure!(s.t3_enabled, "enable t3 first");
    let id = s.resolve(member)?;
    s.desktop.grants.entry(id).or_insert_with(rand::random);
    Ok(())
}

pub async fn manage(store: &Store, action: Action) -> Result<()> {
    match action {
        Action::Status => return crate::status(store, false),
        Action::Code { member } => {
            let s = store.state()?;
            let id = s.resolve(&member)?;
            let grant = s
                .desktop
                .grants
                .get(&id)
                .context("run desktop allow for this member first")?;
            println!("{}", issue(store, id, *grant).await?);
            return Ok(());
        }
        Action::Enable | Action::Disable => store.update(|s| {
            s.desktop.enabled = matches!(action, Action::Enable);
            Ok(())
        })?,
        Action::Allow { member } => store.update(|s| allow(s, &member))?,
        Action::Deny { member } => store.update(|s| {
            let id = s.resolve(&member)?;
            if let Some(grant) = s.desktop.grants.remove(&id) {
                s.desktop.retiring.insert(grant);
            }
            Ok(())
        })?,
        Action::Retry { member } => store.update(|s| {
            let id = s.resolve(&member)?;
            ensure!(
                s.desktop.enabled,
                "run tetra-mesh desktop enable on this machine first"
            );
            s.desktop.opened.remove(&id);
            Ok(())
        })?,
    }
    if store.lock("daemon.lock")?.try_lock().is_ok() {
        eprintln!("Settings saved. Start the mesh with tetra-mesh up to apply them.");
    }
    Ok(())
}

fn label(grant: u64) -> String {
    format!("t3-mesh desktop {grant:016x}")
}

pub async fn issue(store: &Store, id: Id, grant: u64) -> Result<String> {
    let s = store.state()?;
    ensure!(
        s.desktop.grants.get(&id) == Some(&grant) && s.roster.members.contains_key(&id),
        "desktop grant withdrawn"
    );
    t3::port(&s)?;
    let json = t3::cli(
        &s,
        &[
            "auth",
            "pairing",
            "create",
            "--label",
            &label(grant),
            "--ttl",
            "5m",
            "--json",
        ],
        None,
    )
    .await?;
    let value: Value = serde_json::from_slice(&json)?;
    let code = value["credential"]
        .as_str()
        .context("missing desktop credential")?;
    ensure!(
        store.state()?.desktop.grants.get(&id) == Some(&grant),
        "desktop grant withdrawn"
    );
    Ok(code.to_owned())
}

pub async fn cleanup(store: &Store, all: bool) -> Result<()> {
    let s = store.state()?;
    let mut retired = s.desktop.retiring.clone();
    for (id, grant) in &s.desktop.grants {
        if all || !s.roster.members.contains_key(id) {
            retired.insert(*grant);
        }
    }
    if retired.is_empty() {
        return Ok(());
    }
    let labels: BTreeSet<_> = retired.iter().map(|&g| label(g)).collect();
    for kind in ["pairing", "session"] {
        let items: Vec<Value> =
            serde_json::from_slice(&t3::cli(&s, &["auth", kind, "list", "--json"], None).await?)?;
        for item in items {
            let (name, id) = if kind == "pairing" {
                (&item["label"], &item["id"])
            } else {
                (&item["client"]["label"], &item["sessionId"])
            };
            if name.as_str().is_some_and(|l| labels.contains(l)) {
                let id = id.as_str().context("missing T3 credential ID")?;
                t3::cli(&s, &["auth", kind, "revoke", id], None).await?;
            }
        }
    }
    store.update(|s| {
        s.desktop.grants.retain(|_, g| !retired.contains(g));
        s.desktop.retiring.retain(|g| !retired.contains(g));
        Ok(())
    })
}

async fn open(port: u16, code: &str) -> Result<()> {
    let mut pairing = url::Url::parse(&format!("http://127.0.0.1:{port}/pair"))?;
    let fragment = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("token", code)
        .finish();
    pairing.set_fragment(Some(&fragment));
    let mut link = url::Url::parse("t3code://pair")?;
    link.query_pairs_mut()
        .append_pair("pairingUrl", pairing.as_str());

    open_url(&link).await
}

pub async fn open_url(link: &url::Url) -> Result<()> {
    #[cfg(target_os = "macos")]
    let mut child = {
        use tokio::io::AsyncWriteExt;
        let mut child = Command::new("osascript")
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let script = format!("open location \"{link}\"\n");
        child
            .stdin
            .take()
            .context("missing opener stdin")?
            .write_all(script.as_bytes())
            .await?;
        child
    };
    #[cfg(target_os = "linux")]
    let mut child = Command::new("xdg-open")
        .arg(link.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    ensure!(child.wait().await?.success(), "could not open the app link");
    Ok(())
}

async fn serve(listener: TcpListener, peer: Peer, grant: u64) -> Result<()> {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            result = listener.accept(), if clients.len() < 64 => {
                let (tcp, _) = result?;
                let peer = peer.clone();
                clients.spawn(async move { peer.desktop(tcp, grant).await });
            }
            Some(_) = clients.join_next() => {}
        }
    }
}

struct Route {
    grant: u64,
    port: u16,
    listener: JoinHandle<Result<()>>,
    retry: Option<Instant>,
}
impl Drop for Route {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

#[derive(Default)]
pub struct Manager {
    routes: BTreeMap<Id, Route>,
    prompts: JoinSet<()>,
    cleanup: JoinSet<()>,
}

impl Manager {
    pub async fn sync(
        &mut self,
        store: &Store,
        s: &State,
        report: &mut Report,
        peer: impl Fn(Id) -> Option<Peer>,
    ) {
        while self.cleanup.try_join_next().is_some() {}
        if self.cleanup.is_empty()
            && (!s.desktop.retiring.is_empty()
                || s.desktop
                    .grants
                    .keys()
                    .any(|id| !s.roster.members.contains_key(id)))
        {
            let store = store.clone();
            self.cleanup.spawn(async move {
                if cleanup(&store, false).await.is_err() {
                    eprintln!("Desktop session revocation pending, check the local T3 server");
                    tokio::time::sleep(Duration::from_secs(15)).await;
                }
            });
        }
        self.routes.retain(|id, r| {
            s.desktop.enabled
                && !r.listener.is_finished()
                && report
                    .get(id)
                    .is_some_and(|st| st.desktop_grant == Some(r.grant))
        });
        if !s.desktop.enabled {
            self.prompts.abort_all();
            return;
        }
        while self.prompts.try_join_next().is_some() {}
        for (&id, st) in report {
            let Some(grant) = st.desktop_grant else {
                continue;
            };
            let Some(peer) = peer(id) else { continue };
            if let std::collections::btree_map::Entry::Vacant(entry) = self.routes.entry(id) {
                let Ok(listener) = bind_port(store, id, "desktop-ports.json", 44001).await else {
                    st.desktop = "desktop port unavailable".into();
                    continue;
                };
                let Ok(addr) = listener.local_addr() else {
                    continue;
                };
                entry.insert(Route {
                    grant,
                    port: addr.port(),
                    listener: tokio::spawn(serve(listener, peer.clone(), grant)),
                    retry: None,
                });
            }
            let route = self.routes.get_mut(&id).unwrap();
            let port = route.port;
            st.desktop_port = Some(port);
            let status = if s.desktop.opened.get(&id) == Some(&grant) {
                route.retry = None;
                "pairing prompt sent"
            } else if matches!(st.path.as_str(), "offline" | "connecting") {
                "offline"
            } else if !self.prompts.is_empty() {
                "waiting for pairing"
            } else if route.retry.is_some_and(|at| at > Instant::now()) {
                "check T3 Code, retrying"
            } else {
                route.retry = Some(Instant::now() + Duration::from_secs(45));
                let store = store.clone();
                self.prompts.spawn(async move {
                    let result = async {
                        let code = peer.desktop_pair(grant).await?;
                        if !store.state()?.desktop.enabled {
                            bail!("disabled")
                        }
                        open(port, &code).await?;
                        store.update(|s| {
                            s.desktop.opened.insert(id, grant);
                            Ok(())
                        })
                    };
                    if !matches!(timeout(Duration::from_secs(25), result).await, Ok(Ok(()))) {
                        eprintln!("Could not open desktop pairing on port {port}, check T3 Code");
                    }
                });
                "opening pairing prompt"
            };
            st.desktop = format!("http://127.0.0.1:{port}  {status}");
        }
    }
}

impl Config {
    pub fn retire_all(&mut self) {
        self.retiring
            .extend(std::mem::take(&mut self.grants).into_values());
    }
}
