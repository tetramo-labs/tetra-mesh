mod daemon;
mod gateway;
mod net;
mod service;
mod state;
mod t3;

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use iroh::SecretKey;
use nix::sys::termios::{self, LocalFlags, SetArg};
use serde_json::json;
use state::{AccessMode, Invite, Member, State, Store};
use std::{
    env,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    process::Command,
};

#[derive(Parser)]
#[command(version, about = "Link T3 Code environments over Iroh")]
struct Cli {
    #[arg(
        long,
        global = true,
        env = "T3_MESH_HOME",
        help = "Private mesh state directory (default ~/.t3-mesh)"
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
    #[arg(long, help = "Unique machine name (defaults to hostname)")]
    name: Option<String>,
    #[arg(
        long,
        default_value = "approval-required",
        help = "Access other members receive here"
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
    #[arg(long, help = "Skip background installation and use t3-mesh run")]
    no_service: bool,
    #[arg(
        long,
        help = "Loopback-only mesh for testing, using this fixed UDP port",
        conflicts_with = "relay"
    )]
    local_port: Option<u16>,
}

fn read_key() -> Result<String> {
    let stdin = io::stdin();
    let mut input = String::new();
    if stdin.is_terminal() {
        eprint!("Paste mesh key: ");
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

async fn setup(store: &Store, setup: Setup, invite: Option<Invite>) -> Result<()> {
    let lock = store.lock("state.lock")?;
    lock.try_lock().context("another setup is active")?;
    ensure!(
        !store.0.join("state.json").try_exists()?,
        "already enrolled, use status, key or service install"
    );
    let base = setup
        .base_dir
        .unwrap_or(home()?.join(".t3"))
        .canonicalize()
        .context("T3 data directory missing, start T3 Code first")?;
    let name = match setup.name {
        Some(name) => name,
        None => String::from_utf8(Command::new("hostname").arg("-s").output()?.stdout)?
            .trim()
            .to_owned(),
    };
    let t3 = if setup.t3.components().count() > 1 {
        env::current_dir()?.join(setup.t3)
    } else {
        env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .map(|p| p.join(&setup.t3))
            .find(|p| p.is_file())
            .context("install t3 or pass --t3")?
    };
    ensure!(t3.is_file(), "t3 executable not found");
    if let Some(relay) = &setup.relay {
        relay.parse::<iroh::RelayUrl>()?;
    }
    let member = Member {
        name,
        environment: t3::environment(&base)?,
        local_port: setup.local_port,
    };
    let pending = "pending-identity.json";
    let key = if invite.is_some() && store.0.join(pending).try_exists()? {
        SecretKey::from_bytes(&store.read(pending)?)
    } else {
        SecretKey::generate()
    };
    let mut state = State::new(key, member, setup.access, t3, base, setup.relay)?;
    state.relay_only = setup.relay_only;
    t3::port(&state)?;
    t3::check_labs(&state)?;
    if let Some(key) = invite {
        store.write(pending, &state.key)?;
        net::join(&mut state, key).await?;
    }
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
    if setup.no_service {
        eprintln!("Start with t3-mesh run")
    } else {
        service::up(store).context("enrollment saved, retry with t3-mesh up")?
    }
    Ok(())
}

fn status(store: &Store, as_json: bool) -> Result<()> {
    let state = store.state()?;
    let running = store.lock("daemon.lock")?.try_lock().is_err();
    let report: daemon::Report = store.optional("status.json")?;
    let mut peers = vec![];
    if !as_json {
        println!(
            "{} · incoming {} · revision {}",
            if running { "running" } else { "stopped" },
            state.access.flag(),
            state.roster.revision
        )
    }
    for (&id, m) in &state.roster.members {
        let me = id == state.id();
        let mut status = report.get(&id).cloned().unwrap_or_default();
        if !running {
            status.path = "stopped".into();
            status.link.clear()
        }
        if me {
            status.path = "this machine".into()
        }
        let url = if status.port == 0 {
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
            )
        }
        peers.push(json!({
            "id":id, "name":m.name, "environment":m.environment, "owner":id==state.root, "local":me,
            "path":status.path, "url":url, "link":status.link, "access":status.access
        }));
    }
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"running":running,"revision":state.roster.revision,"access":state.access,"peers":peers})
            )?
        )
    }
    Ok(())
}

#[tokio::main(worker_threads = 3)]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let store = Store::open(cli.home.unwrap_or(home()?.join(".t3-mesh")))?;
    match cli.command {
        Commands::Init(options) => setup(&store, options, None).await?,
        Commands::Join {
            setup: options,
            key,
        } => {
            let text = match key {
                Some(k) => k,
                None => read_key()?,
            };
            setup(&store, options, Some(Invite::parse(&text)?)).await?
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
        Commands::Run => daemon::run(store).await?,
        Commands::Up => service::up(&store)?,
        Commands::Status { json } => status(&store, json)?,
        Commands::Service { action } => service::manage(&store, action)?,
        Commands::Cleanup => {
            let lock = store.lock("daemon.lock")?;
            lock.try_lock().context("stop the daemon before cleanup")?;
            gateway::Gateway::new(store.clone())?.cleanup(true).await?;
            t3::cleanup(&store).await?;
        }
    }
    Ok(())
}
