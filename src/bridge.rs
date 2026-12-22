use crate::{Client, Kind, desktop, sharing, state::Store};
use anyhow::{Context, Result, ensure};
use clap::Args;
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use std::{collections::BTreeMap, net::Ipv4Addr, path::PathBuf};
use tokio::{io::AsyncWriteExt, net::TcpListener, task::JoinSet};
use url::Url;

pub fn guest_url(value: &str) -> Result<Url> {
    let fragment = value
        .strip_prefix("https://remote.tetramote.com/#")
        .context("use a Tetramote guest link")?;
    ensure!(fragment.len() <= 2048, "link too long");
    let mut parts = BTreeMap::new();
    for (key, value) in url::form_urlencoded::parse(fragment.as_bytes()) {
        ensure!(
            matches!(key.as_ref(), "id" | "secret" | "name") && parts.insert(key, value).is_none(),
            "unexpected guest link field"
        );
    }
    let hex = |value: &str, n| value.len() == n && value.bytes().all(|b| b.is_ascii_hexdigit());
    ensure!(
        parts.get("id").is_some_and(|id| hex(id, 64))
            && parts
                .get("secret")
                .and_then(|s| s.strip_prefix("guest-"))
                .is_some_and(|s| hex(s, 32)),
        "use a guest link, never a permanent pairing key"
    );
    let fragment = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(parts)
        .finish();
    Ok(Url::parse(&format!(
        "tetramote://remote.tetramote.com/#{fragment}"
    ))?)
}

pub async fn pipe(client: Client, member: &str, service: &str) -> Result<()> {
    let (_, socket) = client.connect(member, service).await?;
    let (mut rx, mut tx) = socket.into_split();
    let upload = async {
        let (sender, mut input) = tokio::net::UnixStream::pair()?;
        let mut blocking = sender.into_std()?;
        blocking.set_nonblocking(false)?;
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut std::io::stdin(), &mut blocking);
        });
        tokio::io::copy(&mut input, &mut tx).await?;
        tx.shutdown().await
    };
    let download = async {
        let mut out = tokio::io::stdout();
        tokio::io::copy(&mut rx, &mut out).await?;
        out.flush().await
    };
    tokio::pin!(download);
    tokio::select! {
        result=upload=>{result?;download.await?;}
        result=&mut download=>result?,
    }
    Ok(())
}

struct Route {
    listener: TcpListener,
    id: String,
    name: String,
    kind: Kind,
}

impl Route {
    async fn bind(
        store: &Store,
        client: &Client,
        member: &str,
        name: &str,
        port: u16,
    ) -> Result<Self> {
        let id = store.state()?.resolve(member)?.to_string();
        let devices = client.devices().await?;
        let services = &devices
            .iter()
            .find(|d| d.id == id)
            .context("member not found")?
            .services;
        let (name, &kind) = services
            .get_key_value(&sharing::canonical(name))
            .context("service unavailable, check status and grants on the host")?;
        ensure!(
            matches!(kind, Kind::Http | Kind::Ws | Kind::Tcp),
            "use send for files or open for Tetramote"
        );
        Ok(Self {
            listener: TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?,
            id,
            name: name.clone(),
            kind,
        })
    }
    fn url(&self) -> Result<String> {
        let scheme = match self.kind {
            Kind::Http => "http",
            Kind::Ws => "ws",
            _ => "tcp",
        };
        Ok(format!("{scheme}://{}", self.listener.local_addr()?))
    }
    async fn serve(self, client: Client) -> Result<()> {
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                accepted=self.listener.accept(), if tasks.len()<64=>{
                    let (mut tcp,_)=accepted?;
                    let (client,id,name,kind)=(client.clone(),self.id.clone(),self.name.clone(),self.kind);
                    tasks.spawn(async move {
                        let (actual,mut socket)=client.connect(&id,&name).await?;
                        ensure!(kind==actual,"service changed");
                        tokio::io::copy_bidirectional(&mut tcp,&mut socket).await?;
                        Ok::<_,anyhow::Error>(())
                    });
                }
                Some(Ok(Err(e)))=tasks.join_next()=>eprintln!("{}: {e}",self.name),
            }
        }
    }
}

pub async fn forward(
    store: &Store,
    client: Client,
    member: &str,
    name: &str,
    port: u16,
    open: bool,
) -> Result<()> {
    if name == "tetramote" && open {
        return desktop::open_url(&client.tetramote(member).await?).await;
    }
    let route = Route::bind(store, &client, member, name, port).await?;
    let url = route.url()?;
    if open {
        ensure!(route.kind == Kind::Http, "open requires HTTP or Tetramote");
        desktop::open_url(&Url::parse(&url)?).await?;
    }
    println!("{url}");
    route.serve(client).await
}

#[derive(Args)]
pub struct Glassly {
    #[arg(
        long,
        value_name = "ALIAS=MEMBER/SERVICE",
        help = "Publish a granted HTTP or WebSocket service to Glassly (repeatable)"
    )]
    share: Vec<String>,
    #[arg(
        long,
        value_name = "MEMBER/SERVICE",
        help = "Use an OpenAI-compatible server for the phone"
    )]
    ai: Option<String>,
    #[arg(long, help = "Pair another phone")]
    pair: bool,
    #[arg(long, default_value = "glassly")]
    executable: PathBuf,
    #[arg(long,value_name="PHONE",conflicts_with_all=["share","ai","pair"])]
    unpair: Option<String>,
}

pub async fn glassly(store: &Store, client: Client, opts: Glassly) -> Result<()> {
    let profile = Store::open(store.0.join("glassly"))?;
    let mut cmd = tokio::process::Command::new(opts.executable);
    cmd.env("HOME", &profile.0)
        .env_remove("GTERM_TOKEN")
        .env("GLASSLY_NO_UPDATE_CHECK", "1")
        .arg("link")
        .kill_on_drop(true);
    if let Some(phone) = opts.unpair {
        ensure!(
            cmd.arg("unpair").arg(phone).status().await?.success(),
            "Glassly unpair failed"
        );
        return Ok(());
    }
    let lock = profile.lock("bridge.lock")?;
    lock.try_lock().context("Glassly bridge already running")?;
    ensure!(
        !opts.share.is_empty() || opts.ai.is_some(),
        "specify --share or --ai"
    );
    let mut saved: BTreeMap<String, (String, String)> = profile.optional("bindings.json")?;
    let mut routes = JoinSet::new();
    let mut bindings = BTreeMap::new();
    let mut targets = Vec::new();
    for value in &opts.share {
        let (alias, target) = value
            .split_once('=')
            .context("use --share alias=member/service")?;
        ensure!(
            sharing::valid(alias) && alias.len() <= 32 && alias != "t3",
            "use a Glassly service name other than the local t3 integration"
        );
        targets.push((alias, target));
    }
    if let Some(ai) = &opts.ai {
        targets.push(("@ai", ai));
    }
    for (alias, target) in targets {
        let (member, service) = target.split_once('/').context("expected member/service")?;
        let route = Route::bind(store, &client, member, service, 0).await?;
        let binding = (route.id.clone(), route.name.clone());
        ensure!(
            saved.get(alias).is_none_or(|old| old == &binding),
            "alias already used for another service, choose a new name"
        );
        ensure!(
            bindings.insert(alias.to_owned(), binding).is_none(),
            "duplicate alias"
        );
        let url = route.url()?;
        if alias == "@ai" {
            ensure!(route.kind == Kind::Http, "AI requires HTTP");
            cmd.arg("--ai-url").arg(format!("{url}/v1"));
        } else {
            ensure!(
                matches!(route.kind, Kind::Http | Kind::Ws),
                "Glassly requires HTTP or WebSocket"
            );
            cmd.arg("--service").arg(format!("{alias}={url}"));
        }
        routes.spawn(route.serve(client.clone()));
    }
    if opts.ai.is_none() {
        cmd.args(["--ai-url", "http://127.0.0.1:0/v1"]);
    }
    for old in saved.keys().map(String::as_str).chain(["gterm"]) {
        if old != "@ai" && !bindings.contains_key(old) {
            cmd.arg("--service").arg(format!("{old}="));
        }
    }
    saved.extend(bindings);
    profile.write("bindings.json", &saved)?;
    if opts.pair {
        cmd.arg("--pair");
    }
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut child = cmd
        .process_group(0)
        .stdin(std::process::Stdio::null())
        .args(["--name", "Tetra Mesh", "--no-messages"])
        .spawn()
        .context("install the Glassly CLI or use --executable")?;
    let group = Pid::from_raw(child.id().context("missing Glassly pid")? as i32);
    let outcome = tokio::select! {
        result=child.wait()=>match result {
            Ok(status) if status.success()=>Ok(()),
            _=>Err(anyhow::anyhow!("Glassly Link exited with an error"))
        },
        Some(_)=routes.join_next()=>Err(anyhow::anyhow!("Glassly route closed")),
        _=tokio::signal::ctrl_c()=>Ok(()),
        _=term.recv()=>Ok(()),
    };
    let _ = killpg(group, Signal::SIGTERM);
    for _ in 0..40 {
        let _ = child.try_wait();
        if killpg(group, None).is_err() {
            return outcome;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let _ = killpg(group, Signal::SIGKILL);
    let _ = child.wait().await;
    outcome
}
