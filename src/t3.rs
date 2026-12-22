use crate::state::{AccessMode, Id, State, Store};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

pub fn environment(base: &Path) -> Result<String> {
    Ok(
        std::fs::read_to_string(base.join("userdata/environment-id"))
            .context("start T3 Code first or specify --base-dir")?
            .trim()
            .to_owned(),
    )
}

pub fn port(s: &State) -> Result<u16> {
    let runtime: Value = serde_json::from_slice(
        &std::fs::read(s.base.join("userdata/server-runtime.json"))
            .context("T3 is offline, start T3 Code")?,
    )?;
    let member = s
        .roster
        .members
        .get(&s.id())
        .context("this machine was removed")?;
    ensure!(
        environment(&s.base)? == member.environment,
        "T3 environment changed"
    );
    let port = runtime["port"]
        .as_u64()
        .context("invalid T3 runtime port")?;
    Ok(port.try_into()?)
}

pub fn check_labs(s: &State) -> Result<()> {
    let path = s.base.join("userdata/settings.json");
    if path.try_exists()? {
        let settings: Value = serde_json::from_slice(&std::fs::read(path)?)?;
        ensure!(
            settings["linkedEnvironmentsEnabled"] != false,
            "enable Linked environments in T3 Settings → Labs"
        );
    }
    Ok(())
}

pub(crate) async fn cli(s: &State, args: &[&str], input: Option<String>) -> Result<Vec<u8>> {
    let mut cmd = Command::new(&s.t3);
    cmd.args(args)
        .arg("--base-dir")
        .arg(&s.base)
        .env("T3CODE_HOME", &s.base)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().context("could not run t3")?;
    if let Some(data) = input {
        child
            .stdin
            .take()
            .context("missing t3 stdin")?
            .write_all(data.as_bytes())
            .await?;
    }
    let output = timeout(Duration::from_secs(45), child.wait_with_output())
        .await
        .context("T3 CLI timed out")??;
    if !output.status.success() {
        let combined = [output.stdout, output.stderr].concat();
        let message = String::from_utf8_lossy(&combined);
        if message.contains("Linked environments is off") {
            bail!("enable Linked environments under T3 Settings → Labs on both hosts")
        }
        if message.contains("cannot grant") {
            bail!("T3 refused the requested access level")
        }
        bail!(
            "t3 {} {} failed ({}), check the running T3 server and its version",
            args[0],
            args[1],
            output.status
        )
    }
    Ok(output.stdout)
}

pub async fn pairing(s: &State) -> Result<String> {
    let mut args = vec![
        "auth", "pairing", "create", "--label", "t3-mesh", "--ttl", "1m", "--json",
    ];
    match s.access {
        AccessMode::FullAccess => {}
        AccessMode::ReadOnly => args.extend(["--scope", "orchestration:read"]),
        _ => args.extend([
            "--scope",
            "orchestration:read",
            "--scope",
            "orchestration:operate",
        ]),
    }
    let v: Value = serde_json::from_slice(&cli(s, &args, None).await?)?;
    Ok(v["credential"]
        .as_str()
        .context("missing T3 pairing credential")?
        .to_owned())
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Link {
    pub environment_id: String,
    pub urls: Vec<String>,
    pub linked_at: String,
    pub access: AccessMode,
    pub status: String,
}
impl Link {
    pub fn same(&self, other: &Link) -> bool {
        self.environment_id == other.environment_id
            && self.linked_at == other.linked_at
            && self.urls == other.urls
            && self.access == other.access
    }
}

pub type Links = BTreeMap<Id, Link>;
pub async fn list(s: &State) -> Result<Vec<Link>> {
    Ok(serde_json::from_slice(
        &cli(s, &["environment", "list", "--json"], None).await?,
    )?)
}
pub async fn unlink(s: &State, env: &str) -> Result<()> {
    cli(s, &["environment", "unlink", env], None).await?;
    Ok(())
}
pub async fn link(s: &State, addr: &str, nonce: &str, access: AccessMode) -> Result<()> {
    cli(
        s,
        &[
            "environment",
            "link",
            "--from",
            "-",
            "--access",
            access.flag(),
        ],
        Some(format!("{addr} {nonce}\n")),
    )
    .await?;
    Ok(())
}
pub async fn cleanup(store: &Store) -> Result<()> {
    let s = store.state()?;
    let mut links: Links = store.optional("links.json")?;
    if links.is_empty() {
        return Ok(());
    }
    let actual = list(&s).await?;
    for (id, owned) in links.clone() {
        if actual.iter().any(|l| l.same(&owned)) {
            unlink(&s, &owned.environment_id).await?
        }
        links.remove(&id);
        store.write("links.json", &links)?;
    }
    Ok(())
}
