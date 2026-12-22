use crate::state::{Store, atomic};
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use std::{env, fs, path::PathBuf, process::Command};

#[derive(Subcommand, Clone, Copy)]
pub enum Action {
    /// Register this installation and start it automatically.
    Install,
    /// Show the service state and automatic startup settings.
    Status,
    Start,
    Stop,
    Restart,
    Uninstall,
}

pub fn up(store: &Store) -> Result<()> {
    manage(store, Action::Install)?;
    // Enrollment writes only the reusable key to stdout.
    let startup = if cfg!(target_os = "macos") {
        "login"
    } else {
        "boot"
    };
    eprintln!("Tetra Mesh service started · automatic start at {startup}");
    Ok(())
}

fn execute(cmd: &str, args: &[&str]) -> Result<()> {
    let result = Command::new(cmd)
        .args(args)
        .status()
        .with_context(|| format!("could not run {cmd}"))?;
    ensure!(
        result.success(),
        "{cmd} {} failed ({result})",
        args.join(" ")
    );
    Ok(())
}

fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(env::var_os("HOME").context("missing HOME")?))
}

fn text(path: &std::path::Path) -> Result<&str> {
    let value = path.to_str().context("service paths must be UTF-8")?;
    ensure!(!value.chars().any(char::is_control), "invalid service path");
    Ok(value)
}

fn legacy_service(store: &Store, old: &std::path::Path, new: &std::path::Path) -> Result<bool> {
    if new.try_exists()? {
        return Ok(false);
    }
    Ok(old.try_exists()? || store.0.file_name().is_some_and(|n| n == ".t3-mesh"))
}

#[cfg(target_os = "macos")]
fn unit(store: &Store) -> Result<(PathBuf, &'static str)> {
    let dir = home()?.join("Library/LaunchAgents");
    let label = if legacy_service(
        store,
        &dir.join("dev.t3-mesh.agent.plist"),
        &dir.join("dev.tetra-mesh.agent.plist"),
    )? {
        "dev.t3-mesh.agent"
    } else {
        "dev.tetra-mesh.agent"
    };
    Ok((dir, label))
}

#[cfg(target_os = "macos")]
pub fn managed_pid(store: &Store) -> Result<Option<u32>> {
    let (_, label) = unit(store)?;
    let job = format!("gui/{}/{label}", nix::unistd::geteuid());
    let output = Command::new("launchctl").args(["print", &job]).output()?;
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|l| l.trim().strip_prefix("pid = ")?.parse().ok()))
}

#[cfg(target_os = "macos")]
pub fn manage(store: &Store, action: Action) -> Result<()> {
    let (dir, label) = unit(store)?;
    let domain = format!("gui/{}", nix::unistd::geteuid());
    let service = format!("{domain}/{label}");
    let path = dir.join(format!("{label}.plist"));
    let file = text(&path)?;
    let loaded = || {
        Command::new("launchctl")
            .args(["print", &service])
            .output()
            .is_ok_and(|out| out.status.success())
    };
    let running = |out: &std::process::Output| {
        out.status.success()
            && String::from_utf8_lossy(&out.stdout)
                .lines()
                .any(|line| line.trim() == "state = running")
    };
    let stop = || {
        if loaded() {
            execute("launchctl", &["bootout", &service])?;
            let start = std::time::Instant::now();
            while loaded() {
                ensure!(
                    start.elapsed() < std::time::Duration::from_secs(20),
                    "timed out waiting for launchd to unload {service}"
                );
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        Ok(())
    };
    let start = || {
        if loaded() {
            execute("launchctl", &["kickstart", "-k", &service])
        } else {
            execute("launchctl", &["bootstrap", &domain, file])
        }
    };
    match action {
        Action::Status => {
            let output = Command::new("launchctl")
                .args(["print-disabled", &domain])
                .output()?;
            ensure!(
                output.status.success(),
                "could not read launchd overrides for {domain}"
            );
            let disabled = String::from_utf8_lossy(&output.stdout)
                .lines()
                .any(|line| line.contains(&format!("\"{label}\"")) && line.contains("disabled"));
            let job = Command::new("launchctl")
                .args(["print", &service])
                .output()?;
            println!(
                "Service: {}",
                if running(&job) {
                    "running"
                } else if job.status.success() {
                    "loaded"
                } else {
                    "stopped"
                }
            );
            println!(
                "Start at login: {}",
                if !path.try_exists()? {
                    "not installed"
                } else if disabled {
                    "disabled"
                } else {
                    "enabled"
                }
            );
            println!("LaunchAgent: {file}");
            Ok(())
        }
        Action::Install => {
            store.state()?;
            let xml = |s: &str| {
                s.replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
            };
            let exe = xml(text(&env::current_exe()?)?);
            let data = xml(text(&store.0)?);
            let plist = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>{label}</string>
<key>ProgramArguments</key><array><string>{exe}</string><string>--home</string><string>{data}</string><string>run</string></array>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><true/>
<key>ThrottleInterval</key><integer>10</integer>
<key>StandardErrorPath</key><string>{data}/daemon.log</string>
</dict></plist>"#
            );
            fs::create_dir_all(&dir)?;
            let changed = fs::read(&path).as_deref().ok() != Some(plist.as_bytes());
            if changed {
                atomic(&path, plist.as_bytes())?;
                stop()?;
            }
            execute("launchctl", &["enable", &service])?;
            if loaded() {
                execute("launchctl", &["kickstart", &service])?;
            } else {
                execute("launchctl", &["bootstrap", &domain, file])?;
            }
            for _ in 0..50 {
                if running(
                    &Command::new("launchctl")
                        .args(["print", &service])
                        .output()?,
                ) {
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            anyhow::bail!(
                "service did not start, check {}/daemon.log",
                store.0.display()
            )
        }
        Action::Start | Action::Restart => start(),
        Action::Stop => stop(),
        Action::Uninstall => {
            stop()?;
            if path.exists() {
                fs::remove_file(path)?
            }
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
fn linger(uid: &str) -> Result<bool> {
    let result = Command::new("loginctl")
        .args(["show-user", uid, "--property=Linger", "--value"])
        .output()
        .context("cannot run loginctl, check systemd-logind")?;
    match (result.status.success(), result.stdout.trim_ascii()) {
        (true, b"yes") => Ok(true),
        (true, b"no") => Ok(false),
        _ => anyhow::bail!("cannot read Linger for UID {uid}, check systemd-logind"),
    }
}

#[cfg(target_os = "linux")]
fn prepare_user_manager(uid: &str) -> Result<()> {
    if !matches!(linger(uid), Ok(true)) {
        execute("loginctl", &["enable-linger", "--no-ask-password", uid])
            .with_context(|| format!("automatic startup requires lingering. Run `sudo loginctl enable-linger {uid}` and retry `tetra-mesh service install` as your normal user"))?;
    }
    // Starting the user manager on a headless machine can take a few seconds.
    for _ in 0..20 {
        if matches!(linger(uid), Ok(true))
            && Command::new("systemctl")
                .args(["--user", "show-environment"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()?
                .success()
        {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    ensure!(linger(uid)?, "lingering is still disabled for UID {uid}");
    anyhow::bail!(
        "systemd user manager unavailable, check `systemctl --user status` and XDG_RUNTIME_DIR"
    )
}

#[cfg(target_os = "linux")]
fn unit(store: &Store) -> Result<(PathBuf, &'static str)> {
    let dir = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or(home()?.join(".config"))
        .join("systemd/user");
    let service = if legacy_service(
        store,
        &dir.join("t3-mesh.service"),
        &dir.join("tetra-mesh.service"),
    )? {
        "t3-mesh.service"
    } else {
        "tetra-mesh.service"
    };
    Ok((dir, service))
}

#[cfg(target_os = "linux")]
pub fn managed_pid(store: &Store) -> Result<Option<u32>> {
    let (_, service) = unit(store)?;
    let output = Command::new("systemctl")
        .args(["--user", "show", service, "--property=MainPID", "--value"])
        .output()?;
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .ok()
        .filter(|p| *p != 0))
}

#[cfg(target_os = "linux")]
pub fn manage(store: &Store, action: Action) -> Result<()> {
    let uid = nix::unistd::geteuid().to_string();
    let (dir, service) = unit(store)?;
    let path = dir.join(service);
    let ctl = |args: &[&str]| execute("systemctl", &[&["--user"][..], args].concat());
    match action {
        Action::Status => {
            let query = |action: &str| -> Result<String> {
                let output = Command::new("systemctl")
                    .args(["--user", action, service])
                    .output()?;
                let value = String::from_utf8(output.stdout)?;
                ensure!(
                    !value.trim().is_empty(),
                    "systemctl {action}: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
                Ok(value.trim().to_string())
            };
            println!("Unit: {}", path.display());
            println!(
                "Lingering: {}",
                if linger(&uid)? { "enabled" } else { "disabled" }
            );
            println!("Service: {}", query("is-active")?);
            println!("Automatic startup: {}", query("is-enabled")?);
            Ok(())
        }
        Action::Install => {
            store.state()?;
            prepare_user_manager(&uid)?;
            let escape = |s: &str| {
                s.replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('%', "%%")
                    .replace('$', "$$")
            };
            let exe = escape(text(&env::current_exe()?)?);
            let data = escape(text(&store.0)?);
            let unit = format!(
                r#"[Unit]
Description=Tetra Mesh

[Service]
ExecStart="{exe}" --home "{data}" run
Restart=always
RestartSec=5
UMask=0077

[Install]
WantedBy=default.target
"#
            );
            fs::create_dir_all(dir)?;
            let changed = fs::read(&path).as_deref().ok() != Some(unit.as_bytes());
            if changed {
                atomic(&path, unit.as_bytes())?;
            }
            ctl(&["daemon-reload"])?;
            ctl(&["enable", service])?;
            ctl(&[if changed { "restart" } else { "start" }, service])?;
            ctl(&["is-enabled", "--quiet", service])?;
            ctl(&["is-active", "--quiet", service])
        }
        Action::Start => ctl(&["start", service]),
        Action::Stop => ctl(&["stop", service]),
        Action::Restart => ctl(&["restart", service]),
        Action::Uninstall => {
            if path.exists() {
                ctl(&["disable", "--now", service])?;
                fs::remove_file(path)?
            }
            ctl(&["daemon-reload"])
        }
    }
}
