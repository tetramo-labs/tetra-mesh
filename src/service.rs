use crate::state::{Store, atomic};
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use std::{env, fs, path::PathBuf, process::Command};

#[derive(Subcommand, Clone, Copy)]
pub enum Action {
    Install,
    Start,
    Stop,
    Restart,
    Uninstall,
}

fn execute(cmd: &str, args: &[&str]) -> Result<()> {
    let result = Command::new(cmd).args(args).status()?;
    ensure!(
        result.success(),
        "{cmd} failed, try t3-mesh run in the foreground"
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

#[cfg(target_os = "macos")]
pub fn manage(store: &Store, action: Action) -> Result<()> {
    let label = "dev.t3-mesh.agent";
    let domain = format!("gui/{}", nix::unistd::geteuid());
    let service = format!("{domain}/{label}");
    let dir = home()?.join("Library/LaunchAgents");
    let path = dir.join(format!("{label}.plist"));
    let file = text(&path)?;
    let loaded = || {
        Command::new("launchctl")
            .args(["print", &service])
            .output()
            .is_ok_and(|out| out.status.success())
    };
    let stop = || {
        if loaded() {
            execute("launchctl", &["bootout", &service])
        } else {
            Ok(())
        }
    };
    let start = || {
        if loaded() {
            execute("launchctl", &["kickstart", "-k", &service])
        } else {
            execute("launchctl", &["bootstrap", &domain, file])
        }
    };
    match action {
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
            stop()?;
            atomic(&path, plist.as_bytes())?;
            execute("launchctl", &["bootstrap", &domain, file])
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
pub fn manage(store: &Store, action: Action) -> Result<()> {
    let service = "t3-mesh.service";
    let dir = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or(home()?.join(".config"))
        .join("systemd/user");
    let path = dir.join(service);
    let ctl = |args: &[&str]| execute("systemctl", &[&["--user"][..], args].concat());
    match action {
        Action::Install => {
            store.state()?;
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
Description=T3 Mesh

[Service]
ExecStart="{exe}" --home "{data}" run
Restart=on-failure
RestartSec=5
UMask=0077

[Install]
WantedBy=default.target
"#
            );
            fs::create_dir_all(dir)?;
            atomic(&path, unit.as_bytes())?;
            ctl(&["daemon-reload"])?;
            ctl(&["enable", service])?;
            ctl(&["restart", service])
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
