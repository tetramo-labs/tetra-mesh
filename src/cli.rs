use crate::state::{AccessMode, Invite, Member, State, Store};
use crate::{Client, Kind, bridge, daemon, desktop, gateway, net, service, sharing, t3};
use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use iroh::SecretKey;
use nix::sys::termios::{self, LocalFlags, SetArg};
use serde_json::json;
use std::{
    env,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    process::Command,
};

#[derive(Parser)]
#[command(version, about = "Share named services with trusted devices over Iroh")]
struct Cli {
    #[arg(
        long,
        global = true,
        env = "TETRA_MESH_HOME",
        help = "Private mesh state directory (default ~/.tetra-mesh, reuses ~/.t3-mesh)"
    )]
    home: Option<PathBuf>,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    #[command(about = "Create a mesh and print its reusable join key")]
    Init(Setup),
    #[command(about = "Enroll with a mesh key, read privately from stdin by default")]
    Join {
        #[command(flatten)]
        setup: Setup,
        #[arg(
            long,
            value_name = "MEMBER",
            help = "Grant standard T3 desktop access to this enrolled member (repeatable)"
        )]
        allow_desktop: Vec<String>,
        key: Option<String>,
    },
    #[command(about = "Show the current join key on the owner")]
    Key,
    #[command(about = "Replace the join key without disturbing enrolled devices")]
    Rotate,
    #[command(about = "Remove a member on the owner and rotate the join key")]
    Revoke { member: String },
    #[command(about = "Set the incoming T3 access level on this machine")]
    Access { mode: AccessMode },
    #[command(about = "List peers, routes and T3 link state")]
    Status {
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Manage T3 Code desktop pairing for the Run on menu")]
    Desktop {
        #[command(subcommand)]
        action: desktop::Action,
    },
    #[command(about = "Register a local service, optionally granting selected peers")]
    Enable {
        name: String,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long, value_enum)]
        kind: Option<Kind>,
        #[arg(long, value_name = "MEMBER")]
        allow: Vec<String>,
        #[arg(long)]
        t3: Option<PathBuf>,
        #[arg(long)]
        base_dir: Option<PathBuf>,
    },
    #[command(about = "Withdraw a local service and its grants")]
    Disable { name: String },
    #[command(about = "Let a member use a local service")]
    Allow { name: String, member: String },
    #[command(about = "Remove a member's service access")]
    Deny { name: String, member: String },
    #[command(about = "Show local services and their grants")]
    Services {
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Forward a remote service to a loopback port until interrupted")]
    Forward {
        member: String,
        service: String,
        #[arg(long, default_value_t = 0)]
        port: u16,
    },
    #[command(about = "Open a remote web service or Tetramote guest session")]
    Open { member: String, service: String },
    #[command(about = "Pipe a remote service over stdin and stdout for SSH ProxyCommand")]
    Connect { member: String, service: String },
    #[command(about = "Send one file to a member's private inbox")]
    Send { member: String, file: PathBuf },
    #[command(about = "Offer selected Mesh services through a dedicated Glassly Link profile")]
    Glassly(bridge::Glassly),
    #[command(about = "Check for and install a signed Tetra Mesh release")]
    Update(crate::update::Options),
    #[command(about = "Run the daemon in the foreground")]
    Run,
    #[command(about = "Start the mesh and set up automatic startup for this machine")]
    Up,
    #[command(about = "Manage the per-user launchd or systemd service")]
    Service {
        #[command(subcommand)]
        action: service::Action,
    },
    #[command(about = "Remove mesh-created T3 links and revoke incoming sessions while stopped")]
    Cleanup,
}

#[derive(Args)]
struct Setup {
    #[arg(
        long,
        help = "Set up T3 Code with incoming agent access disabled until granted"
    )]
    with_t3: bool,
    #[arg(
        long,
        conflicts_with = "access",
        help = "Enable T3 and grant all current and future members full agent access to this machine"
    )]
    full_access: bool,
    #[arg(long, help = "Unique machine name (defaults to hostname)")]
    name: Option<String>,
    #[arg(
        long,
        default_value = "approval-required",
        help = "T3 access level for authorized members"
    )]
    access: AccessMode,
    #[arg(long, env = "T3CODE_HOME", help = "T3 Code data root (default ~/.t3)")]
    base_dir: Option<PathBuf>,
    #[arg(long, default_value = "t3", help = "T3 CLI executable")]
    t3: PathBuf,
    #[arg(long, help = "Custom Iroh relay URL")]
    relay: Option<String>,
    #[arg(
        long,
        help = "Disable direct IP connections and use Iroh relays only",
        conflicts_with = "local_port"
    )]
    relay_only: bool,
    #[arg(long, help = "Skip background installation and use tetra-mesh run")]
    no_service: bool,
    #[arg(
        long,
        help = "Open pairing prompts here for hosts that authorize this desktop"
    )]
    desktop: bool,
    #[arg(
        long,
        help = "Loopback-only mesh for testing, using this fixed UDP port",
        conflicts_with = "relay"
    )]
    local_port: Option<u16>,
}

fn read_secret(prompt: &str) -> Result<String> {
    let stdin = io::stdin();
    let mut input = String::new();
    if stdin.is_terminal() {
        eprint!("{prompt}");
        io::stderr().flush()?;
        let original = termios::tcgetattr(&stdin)?;
        let mut hidden = original.clone();
        hidden.local_flags.remove(LocalFlags::ECHO);
        termios::tcsetattr(&stdin, SetArg::TCSANOW, &hidden)?;
        let result = stdin.read_line(&mut input);
        termios::tcsetattr(&stdin, SetArg::TCSANOW, &original)?;
        eprintln!();
        result?;
    } else {
        stdin.read_line(&mut input)?;
    }
    Ok(input)
}

fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(env::var_os("HOME").context("missing HOME")?))
}

fn executable(path: PathBuf) -> Result<PathBuf> {
    let p = if path.components().count() > 1 {
        env::current_dir()?.join(path)
    } else {
        env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .map(|p| p.join(&path))
            .find(|p| p.is_file())
            .context("install t3 or pass --t3")?
    };
    ensure!(p.is_file(), "t3 executable not found");
    Ok(env::current_dir()?.join(p))
}

fn enable_t3(
    store: &Store,
    bin: Option<PathBuf>,
    base: Option<PathBuf>,
    peers: Vec<String>,
) -> Result<()> {
    store.update(|s| {
        let id = s.id();
        s.t3 = executable(bin.unwrap_or_else(|| s.t3.clone()))?;
        if let Some(base) = base {
            s.base = base.canonicalize()?
        }
        let environment = t3::environment(&s.base)?;
        ensure!(!environment.is_empty(), "invalid T3 environment");
        let mut check = s.clone();
        let local = check
            .roster
            .members
            .get_mut(&id)
            .context("device revoked")?;
        ensure!(
            local.environment.is_empty() || local.environment == environment,
            "T3 environment changed"
        );
        local.environment = environment.clone();
        local.validate()?;
        t3::port(&check)?;
        t3::check_labs(&check)?;
        if id == s.root {
            s.register_t3(id, environment)?
        } else if s.roster.members[&id].environment.is_empty() {
            eprintln!("T3 registration will sync when the upgraded owner is online");
        }
        s.t3_enabled = true;
        for peer in peers {
            sharing::grant(s, "t3", &peer, true)?;
        }
        Ok(())
    })
}

fn services(store: &Store, json: bool) -> Result<()> {
    let s = store.state()?;
    let mut rows = vec![];
    let names = |ids: &std::collections::BTreeSet<crate::state::Id>| {
        ids.iter()
            .filter_map(|id| {
                s.roster
                    .members
                    .get(id)
                    .filter(|_| *id != s.id())
                    .map(|m| m.name.clone())
            })
            .collect::<Vec<_>>()
    };
    if s.t3_enabled {
        let allowed = s
            .t3_grants
            .as_ref()
            .map(names)
            .unwrap_or_else(|| vec!["all members".to_owned()]);
        rows.push(json!({"name":"t3","kind":"t3","allowed":allowed}));
    }
    for (name, svc) in &s.services {
        rows.push(
            json!({"name":name,"kind":svc.kind,"port":svc.port,"allowed":names(&svc.allowed.keys().copied().collect())}),
        );
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        for row in rows {
            println!(
                "{}  {}  {}",
                row["name"].as_str().unwrap(),
                row["port"]
                    .as_u64()
                    .map(|p| format!("127.0.0.1:{p}"))
                    .unwrap_or_default(),
                row["allowed"]
            );
        }
        println!("Inbox: {}", store.0.join("inbox").display());
    }
    Ok(())
}

async fn setup(
    store: &Store,
    setup: Setup,
    invite: Option<Invite>,
    allow_desktop: Vec<String>,
) -> Result<()> {
    let lock = store.lock("state.lock")?;
    lock.try_lock().context("another setup is active")?;
    ensure!(
        !store.0.join("state.json").try_exists()?,
        "already enrolled, use status, key or service install"
    );
    let enabled = setup.full_access || setup.with_t3 || setup.desktop || !allow_desktop.is_empty();
    let base = env::current_dir()?.join(setup.base_dir.unwrap_or(home()?.join(".t3")));
    let name = match setup.name {
        Some(name) => name,
        None => String::from_utf8(Command::new("hostname").arg("-s").output()?.stdout)?
            .trim()
            .to_owned(),
    };
    let t3 = if enabled {
        executable(setup.t3)?
    } else {
        setup.t3
    };
    if let Some(relay) = &setup.relay {
        relay.parse::<iroh::RelayUrl>()?;
    }
    let member = Member {
        name,
        environment: if enabled {
            t3::environment(&base)?
        } else {
            String::new()
        },
        local_port: setup.local_port,
    };
    let pending = "pending-identity.json";
    let key = if invite.is_some() && store.0.join(pending).try_exists()? {
        SecretKey::from_bytes(&store.read(pending)?)
    } else {
        SecretKey::generate()
    };
    let access = if setup.full_access {
        AccessMode::FullAccess
    } else {
        setup.access
    };
    let mut state = State::new(key, member, access, t3, base, setup.relay)?;
    state.relay_only = setup.relay_only;
    state.t3_enabled = enabled;
    if !setup.full_access {
        state.t3_grants = Some(Default::default());
    }
    if enabled {
        t3::port(&state)?;
        t3::check_labs(&state)?;
    }
    if let Some(key) = invite {
        store.write(pending, &state.key)?;
        net::join(&mut state, key).await?;
    }
    state.desktop.enabled = setup.desktop;
    store.write("state.json", &state)?;
    if store.0.join(pending).try_exists()? {
        std::fs::remove_file(store.0.join(pending))?
    }
    drop(lock);
    if state.root == state.id() {
        println!("{}", state.invitation()?.encode())
    } else {
        eprintln!(
            "Joined as {} with {} other machine(s)",
            state.roster.members[&state.id()].name,
            state.roster.members.len() - 1
        )
    }
    if !allow_desktop.is_empty() {
        store.update(|s| {
            for name in &allow_desktop {
                desktop::allow(s, name)?;
            }
            Ok(())
        }).context("enrollment saved, check member names and run tetra-mesh desktop allow, then tetra-mesh up")?;
    }
    if setup.no_service {
        eprintln!("Start with tetra-mesh run")
    } else {
        service::up(store).context("enrollment saved, retry with tetra-mesh up")?
    }
    Ok(())
}

pub(crate) fn status(store: &Store, as_json: bool) -> Result<()> {
    let state = store.state()?;
    let running = store.lock("daemon.lock")?.try_lock().is_err();
    let report: daemon::Report = store.optional("status.json")?;
    let mut peers = vec![];
    if !as_json {
        println!(
            "{} · {} · revision {}",
            if running { "running" } else { "stopped" },
            if state.t3_enabled {
                format!("T3 incoming {}", state.access.flag())
            } else {
                "T3 off".into()
            },
            state.roster.revision
        )
    }
    for (&id, m) in &state.roster.members {
        let me = id == state.id();
        let mut status = report.get(&id).cloned().unwrap_or_default();
        if !running {
            status.path = "stopped".into();
            status.services.clear();
            status.tetramote = false;
            status.link.clear()
        }
        if me {
            status.path = "this machine".into()
        }
        let url = if status.port == 0 || !state.t3_enabled {
            String::new()
        } else {
            format!("http://127.0.0.1:{}", status.port)
        };
        if !as_json {
            println!(
                "{:<20} {:<12} {:<24} {} {}",
                m.name,
                status.path,
                url,
                status.link,
                if id == state.root { "(owner)" } else { "" }
            );
            if !status.services.is_empty() {
                println!(
                    "  services  {}",
                    status
                        .services
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            if status.tetramote {
                println!("  Tetramote remote control available");
            }
            if me && state.desktop.enabled {
                println!("  desktop pairing enabled");
            }
            if state.desktop.grants.contains_key(&id) {
                println!("  authorized to pair with this host");
            }
            if running && !status.desktop.is_empty() {
                println!("  desktop  {}", status.desktop);
            }
        }
        peers.push(json!({
            "id":id, "name":m.name, "environment":m.environment, "owner":id==state.root, "local":me,
            "tetramote": status.tetramote,
            "desktopAllowed": state.desktop.grants.contains_key(&id),
            "desktopUrl": status.desktop_port.filter(|_| running).map(|port| format!("http://127.0.0.1:{port}")),
            "desktop": if running { status.desktop.as_str() } else { "stopped" },
            "services":status.services,"path":status.path, "url":url, "link":status.link, "access":status.access
        }));
    }
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"running":running,"t3Enabled":state.t3_enabled,"desktopEnabled":state.desktop.enabled,"revision":state.roster.revision,"access":state.access,"peers":peers})
            )?
        )
    }
    Ok(())
}

pub async fn run() -> Result<()> {
    let cli = Cli::parse();
    let old = home()?.join(".t3-mesh");
    let new = home()?.join(".tetra-mesh");
    let default = if new.join("state.json").exists() {
        new
    } else if old.join("state.json").exists() {
        old
    } else {
        new
    };
    let store = Store::open(cli.home.unwrap_or(default))?;
    let client = Client::new(&store.0);
    match cli.command {
        Commands::Init(options) => setup(&store, options, None, vec![]).await?,
        Commands::Join {
            setup: options,
            allow_desktop,
            key,
        } => {
            let text = match key {
                Some(k) => k,
                None => read_secret("Paste mesh key: ")?,
            };
            setup(&store, options, Some(Invite::parse(&text)?), allow_desktop).await?
        }
        Commands::Key => println!("{}", store.state()?.invitation()?.encode()),
        Commands::Rotate => println!(
            "{}",
            store.update(|s| {
                s.invitation()?;
                s.invite = Some(rand::random());
                Ok(s.invitation()?.encode())
            })?
        ),
        Commands::Revoke { member } => {
            store.update(|s| s.revoke(&member))?;
            println!("Revoked {member} and rotated the join key")
        }
        Commands::Access { mode } => {
            store.update(|s| {
                s.access = mode;
                Ok(())
            })?;
            println!("Incoming access set to {}", mode.flag())
        }
        Commands::Desktop { action } => desktop::manage(&store, action).await?,
        Commands::Enable {
            name,
            port,
            kind,
            allow,
            t3,
            base_dir,
        } => {
            if name == "t3" {
                ensure!(
                    port.is_none() && kind.is_none(),
                    "T3 uses its server runtime"
                );
                enable_t3(&store, t3, base_dir, allow)?;
            } else {
                ensure!(
                    t3.is_none() && base_dir.is_none(),
                    "--t3 and --base-dir apply to T3 only"
                );
                let guest = if name == "tetramote" {
                    Some(
                        read_secret("Paste Tetramote guest link: ")?
                            .trim()
                            .to_owned(),
                    )
                } else {
                    None
                };
                store.update(|s| {
                    sharing::enable(s, &sharing::canonical(&name), port, kind, guest, &allow)
                })?;
            }
            services(&store, false)?;
        }
        Commands::Disable { name } => {
            if name == "t3" {
                store.update(|s| {
                    s.t3_enabled = false;
                    s.t3_grants = Some(Default::default());
                    s.desktop.enabled = false;
                    s.desktop.retire_all();
                    Ok(())
                })?;
                let lock = store.lock("daemon.lock")?;
                if lock.try_lock().is_ok() {
                    gateway::Gateway::new(store.clone())?.cleanup(true).await?;
                    desktop::cleanup(&store, true).await?;
                    t3::cleanup(&store).await?;
                }
            } else {
                store.update(|s| {
                    s.services
                        .remove(&sharing::canonical(&name))
                        .context("unknown service")?;
                    Ok(())
                })?;
            }
        }
        Commands::Allow { name, member } => {
            store.update(|s| sharing::grant(s, &sharing::canonical(&name), &member, true))?
        }
        Commands::Deny { name, member } => {
            store.update(|s| sharing::grant(s, &sharing::canonical(&name), &member, false))?
        }
        Commands::Services { json } => services(&store, json)?,
        Commands::Forward {
            member,
            service,
            port,
        } => bridge::forward(&store, client, &member, &service, port, false).await?,
        Commands::Open { member, service } => {
            bridge::forward(&store, client, &member, &service, 0, true).await?
        }
        Commands::Connect { member, service } => bridge::pipe(client, &member, &service).await?,
        Commands::Glassly(opts) => bridge::glassly(&store, client, opts).await?,
        Commands::Send { member, file } => {
            client.send(&member, &file).await?;
            println!("Delivered to {member}");
        }
        Commands::Update(options) => crate::update::run(&store, options).await?,
        Commands::Run => daemon::run(store).await?,
        Commands::Up => service::up(&store)?,
        Commands::Status { json } => status(&store, json)?,
        Commands::Service { action } => {
            service::manage(&store, action)?;
            if matches!(action, service::Action::Status)
                && let Ok(info) = client.info().await
            {
                println!("Daemon: {} (PID {})", info.version, info.pid);
            }
        }
        Commands::Cleanup => {
            let lock = store.lock("daemon.lock")?;
            lock.try_lock().context("stop the daemon before cleanup")?;
            gateway::Gateway::new(store.clone())?.cleanup(true).await?;
            desktop::cleanup(&store, true).await?;
            t3::cleanup(&store).await?;
        }
    }
    Ok(())
}
